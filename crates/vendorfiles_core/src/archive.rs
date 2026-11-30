//! Archive extraction with magic-byte sniffing.
//!
//! Mirrors the `unarchive` package the reference depends on: the *content* decides the format,
//! not the file name, and Chrome/Firefox extension containers are unwrapped as ZIPs.

use compress::{Compression, compressed_names, uncompress};
use select::{S_IFLNK, S_IFMT, Selection, enclosed, member_out, write_link, write_member};
use sevenz::{seven_zip_names, un7z};
pub use sniff::sniff;
use sniff::{is_tar, open_sniffed, read_head, read_up_to};
use std::io::{BufReader, Read};
use std::path::Path;
use tar::{link_stays_inside, tar_names, untar};
pub use zip::extract_zip_members;
use zip::{crx_zip, open_zip, unzip, zip_names};

use crate::error::Result;

mod compress;
mod deb;
mod rpm;
mod select;
mod sevenz;
mod sniff;
mod tar;
mod zip;

/// Archive containers this tool understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    /// A Chrome extension: a signed header followed by a ZIP.
    Crx,
    /// A compressed stream: a tarball if it decompresses to a tar, otherwise a single file.
    Compressed(Compression),
    Tar,
    /// 7z: files packed into blocks, where a solid archive packs many files into one.
    SevenZip,
    /// RAR, version 4 or 5.
    Rar,
    /// A Debian package. Its members are the files its `data.tar` installs.
    Deb,
    /// An RPM package. Its members are the files its payload installs.
    Rpm,
}

/// Extracts `archive` into `dest`, creating it if needed.
///
/// Blocking; call from [`tokio::task::spawn_blocking`].
///
/// # Errors
///
/// Returns an error if the container cannot be read or is not a supported archive; callers
/// map that to [`VendorError::CannotExtract`].
pub fn extract(archive: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;

    let (file, kind) = open_sniffed(archive)?;
    match kind {
        Some(ArchiveKind::Zip) | None => unzip(open_zip(BufReader::new(file), kind)?, dest, None),
        Some(ArchiveKind::Crx) => unzip(open_zip(crx_zip(archive)?, kind)?, dest, None),
        Some(ArchiveKind::Tar) => untar(BufReader::new(file), dest, None),
        Some(ArchiveKind::Compressed(compression)) => {
            uncompress(archive, compression, file, dest, None)
        }
        Some(ArchiveKind::SevenZip) => un7z(file, dest, None),
        Some(ArchiveKind::Rar) => rar::extract(archive, dest, None),
        Some(ArchiveKind::Deb) => untar(deb::data_tar(archive)?, dest, None),
        Some(ArchiveKind::Rpm) => rpm::extract(archive, dest, None),
    }
}

/// Extracts only the members `wanted` names into `dest`, leaving the rest of the archive alone.
///
/// A release asset routinely holds far more than the files a dependency declares - other
/// platforms' binaries, whole man pages, completions for shells nobody asked about. Unpacking all
/// of it and then moving two files out of the pile costs the disk space of everything discarded,
/// and for a `.tar.gz` the CPU to decompress it as well. This walks the same containers
/// [`extract`] does and writes out only the names asked for, stopping the moment the last one is
/// found - which for a tar stream means the tail is never decompressed at all.
///
/// Only regular files are pulled out selectively. A wanted name the archive holds as something
/// else - a directory, a link, a name that would escape `dest` - is left to [`extract`], which
/// then runs over the whole archive. A wanted name the archive does not hold at all runs nothing
/// more, and the caller's own "member missing" error is the verdict.
///
/// `wanted` names members as they appear inside the archive, already version-substituted. An
/// empty `wanted` means the caller has nothing to select by, and the whole archive comes out.
///
/// Blocking; call from [`tokio::task::spawn_blocking`].
///
/// # Errors
///
/// Returns an error if the container cannot be read or is not a supported archive; callers map
/// that to [`VendorError::CannotExtract`].
pub fn extract_members(archive: &Path, dest: &Path, wanted: &[String]) -> Result<()> {
    if wanted.is_empty() {
        return extract(archive, dest);
    }
    std::fs::create_dir_all(dest)?;

    let mut selection = Selection::new(dest, wanted);
    let (file, kind) = open_sniffed(archive)?;
    match kind {
        Some(ArchiveKind::Zip) | None => {
            unzip(
                open_zip(BufReader::new(file), kind)?,
                dest,
                Some(&mut selection),
            )?;
        }
        Some(ArchiveKind::Crx) => unzip(
            open_zip(crx_zip(archive)?, kind)?,
            dest,
            Some(&mut selection),
        )?,
        Some(ArchiveKind::Tar) => untar(BufReader::new(file), dest, Some(&mut selection))?,
        Some(ArchiveKind::Compressed(compression)) => {
            uncompress(archive, compression, file, dest, Some(&mut selection))?;
        }
        Some(ArchiveKind::SevenZip) => un7z(file, dest, Some(&mut selection))?,
        Some(ArchiveKind::Rar) => rar::extract(archive, dest, Some(&mut selection))?,
        Some(ArchiveKind::Deb) => untar(deb::data_tar(archive)?, dest, Some(&mut selection))?,
        Some(ArchiveKind::Rpm) => rpm::extract(archive, dest, Some(&mut selection))?,
    }

    if selection.skipped_any() {
        extract(archive, dest)
    } else {
        Ok(())
    }
}

/// A package's path relative to the root it installs to. Packages write `./usr/bin/tool`, and
/// nfpm writes `/usr/bin/tool`.
fn package_path(name: &str) -> &str {
    let mut name = name;
    loop {
        let rest = name.trim_start_matches('/');
        let rest = rest.strip_prefix("./").unwrap_or(rest);
        if rest == name {
            return name;
        }
        name = rest;
    }
}

/// The name a Debian package installs as, from its control file.
///
/// # Errors
///
/// An error when the package can't be read or names no package.
pub fn deb_package_name(archive: &Path) -> Result<String> {
    deb::package_name(archive)
}

/// The name an RPM package installs as, from its header.
///
/// # Errors
///
/// An error when the package can't be read or names no package.
pub fn rpm_package_name(archive: &Path) -> Result<String> {
    rpm::package_name(archive)
}

/// The *file* paths an archive contains, without writing any of them out.
///
/// Listing rather than extracting: checking that an archive holds a named file never costs the
/// disk space of everything else in it, whatever the payload decompresses to.
///
/// Only regular files are listed, in every format: a link is what a selective extraction leaves
/// out, so listing one would call a member present that extraction then refuses.
///
/// Directory entries are left out. A member is something installation *moves into place*, and
/// [`crate::ops`] copies it when a rename cannot cross filesystems - which fails on a directory.
/// Listing `tool/bin/` would let a `member` of `tool/bin` look present when installing it could
/// not work.
///
/// # Errors
///
/// Returns an error if the container cannot be read or is not a supported archive.
pub fn members(archive: &Path) -> Result<Vec<String>> {
    let (file, kind) = open_sniffed(archive)?;
    match kind {
        Some(ArchiveKind::Zip) | None => zip_names(&open_zip(BufReader::new(file), kind)?),
        Some(ArchiveKind::Crx) => zip_names(&open_zip(crx_zip(archive)?, kind)?),
        Some(ArchiveKind::Tar) => tar_names(BufReader::new(file)),
        Some(ArchiveKind::Compressed(compression)) => compressed_names(archive, compression, file),
        Some(ArchiveKind::SevenZip) => seven_zip_names(file),
        Some(ArchiveKind::Rar) => rar::names(archive),
        Some(ArchiveKind::Deb) => deb::names(archive),
        Some(ArchiveKind::Rpm) => rpm::names(archive),
    }
}

fn names_in(archive: &mut ::tar::Archive<impl Read>) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in archive.entries()? {
        let entry = entry?;
        // Tar says so in the header's type flag rather than in the name.
        if entry.header().entry_type().is_file() {
            names.push(entry.path()?.to_string_lossy().into_owned());
        }
    }
    Ok(names)
}

#[cfg(feature = "rar")]
mod rar;

/// A build without the `rar` feature, which refuses RAR archives.
#[cfg(not(feature = "rar"))]
mod rar {
    use std::path::Path;

    use super::Selection;
    use crate::error::{Result, VendorError};

    pub(super) fn extract(_: &Path, _: &Path, _: Option<&mut Selection>) -> Result<()> {
        Err(unsupported())
    }

    pub(super) fn names(_: &Path) -> Result<Vec<String>> {
        Err(unsupported())
    }

    fn unsupported() -> VendorError {
        VendorError::Archive("this build of vendor cannot read RAR archives".to_owned())
    }
}

#[cfg(test)]
mod tests;
