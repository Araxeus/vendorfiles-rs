//! Archive extraction with magic-byte sniffing.
//!
//! Mirrors the `unarchive` package the reference depends on: the *content* decides the format,
//! not the file name, and Chrome/Firefox extension containers are unwrapped as ZIPs.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use sevenz_rust2::EntryDecision;

use crate::error::{Result, VendorError};
use crate::fsx::join_normalized;

mod deb;
mod rpm;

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

const TAR_MAGIC_OFFSET: usize = 257;
const TAR_HEADER_LEN: usize = 512;
const TAR_CHECKSUM_OFFSET: usize = 148;
const SEVEN_ZIP_MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";
const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];
/// RAR 4 follows this with `0x00`, and RAR 5 with `0x01 0x00`.
const RAR_MAGIC: &[u8] = b"Rar!\x1a\x07";

/// The most memory an xz stream may ask for. `xz -9` needs 65 MiB to decode, and a stream header
/// may otherwise declare a dictionary of up to 4 GiB.
const XZ_MEMORY_LIMIT_KIB: u32 = 256 * 1024;

/// The 7z attribute bit that says the high 16 bits hold a Unix mode.
const SEVEN_ZIP_UNIX_EXTENSION: u32 = 0x8000;

/// The Unix file-type bits of a mode, and the type among them that marks a symlink.
const S_IFMT: u32 = 0o170_000;
const S_IFLNK: u32 = 0o120_000;

/// Identifies an archive from its leading bytes.
#[must_use]
pub fn sniff(header: &[u8]) -> Option<ArchiveKind> {
    if header.starts_with(b"PK\x03\x04") || header.starts_with(b"PK\x05\x06") {
        return Some(ArchiveKind::Zip);
    }
    if header.starts_with(b"Cr24") {
        return Some(ArchiveKind::Crx);
    }
    if header.starts_with(&[0x1f, 0x8b]) {
        return Some(ArchiveKind::Compressed(Compression::Gzip));
    }
    if header.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) {
        return Some(ArchiveKind::Compressed(Compression::Xz));
    }
    if header.starts_with(SEVEN_ZIP_MAGIC) {
        return Some(ArchiveKind::SevenZip);
    }
    if header.starts_with(ZSTD_MAGIC) {
        return Some(ArchiveKind::Compressed(Compression::Zstd));
    }
    if header.starts_with(RAR_MAGIC) {
        return Some(ArchiveKind::Rar);
    }
    if deb::is_deb(header) {
        return Some(ArchiveKind::Deb);
    }
    if rpm::is_rpm(header) {
        return Some(ArchiveKind::Rpm);
    }
    // A tar opens with its first member's name, which could spell bzip2's printable magic.
    if is_tar(header) {
        return Some(ArchiveKind::Tar);
    }
    // `BZh` and a block size from 1 to 9.
    if let [b'B', b'Z', b'h', b'1'..=b'9', ..] = header {
        return Some(ArchiveKind::Compressed(Compression::Bzip2));
    }
    None
}

/// Whether `header` opens a tar.
///
/// POSIX and GNU tars carry `ustar` at offset 257. An older v7 tar, like jq's source release, has
/// no magic, so its header checksum decides.
fn is_tar(header: &[u8]) -> bool {
    if header.get(TAR_MAGIC_OFFSET..TAR_MAGIC_OFFSET + 5) == Some(b"ustar") {
        return true;
    }
    let Some(block) = header.get(..TAR_HEADER_LEN) else {
        return false;
    };
    // The checksum field counts as eight spaces in its own sum.
    let field = TAR_CHECKSUM_OFFSET..TAR_CHECKSUM_OFFSET + 8;
    let sum: u32 = block
        .iter()
        .enumerate()
        .map(|(at, &byte)| u32::from(if field.contains(&at) { b' ' } else { byte }))
        .sum();
    let stored = std::str::from_utf8(&block[field])
        .ok()
        .map(|text| text.trim_matches(['\0', ' ']))
        .filter(|digits| !digits.is_empty())
        .and_then(|digits| u32::from_str_radix(digits, 8).ok());
    block[0] != 0 && stored == Some(sum)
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

/// [`extract_members`] for a ZIP that is not a local file: something that seeks is all it takes.
///
/// This is what lets [`crate::remote_zip`] read a release asset over HTTP range requests without
/// downloading it. The selection rules are the same ones [`extract_members`] applies - regular
/// files, names that stay inside `dest` - but the fallback is not available here, since there is
/// no local archive to fall back *to*. So the verdict is handed back instead: `false` means the
/// caller should download the asset and use [`extract_members`] on it.
///
/// Blocking; call from [`tokio::task::spawn_blocking`].
///
/// # Errors
///
/// Returns an error if the ZIP cannot be read or a member cannot be written out.
pub fn extract_zip_members(
    reader: impl Read + Seek,
    dest: &Path,
    wanted: &[String],
) -> Result<bool> {
    if wanted.is_empty() {
        return Ok(false);
    }
    std::fs::create_dir_all(dest)?;
    let mut selection = Selection::new(dest, wanted);
    unzip(
        open_zip(reader, Some(ArchiveKind::Zip))?,
        dest,
        Some(&mut selection),
    )?;
    Ok(selection.satisfied())
}

/// The members an extraction was asked for, tracked by where each one lands under `dest`.
///
/// Names are compared as *paths*, resolved the way installation resolves them, so `./bin/tool`
/// and `bin/tool` are the same member - a raw string comparison would miss one of them.
struct Selection {
    pending: HashSet<PathBuf>,
    /// The pending members the archive holds, as themselves or as a folder of entries.
    seen: HashSet<PathBuf>,
}

impl Selection {
    fn new(dest: &Path, wanted: &[String]) -> Self {
        Self {
            pending: wanted
                .iter()
                .map(|name| join_normalized(dest, &[name]))
                .collect(),
            seen: HashSet::new(),
        }
    }

    /// Records that the archive holds an entry called `name`.
    fn see(&mut self, dest: &Path, name: &str) {
        let path = join_normalized(dest, &[name]);
        for ancestor in path.ancestors() {
            if self.pending.contains(ancestor) {
                self.seen.insert(ancestor.to_path_buf());
            }
        }
    }

    /// Whether the archive holds a wanted member this pass did not write out.
    fn skipped_any(&self) -> bool {
        self.pending.iter().any(|path| self.seen.contains(path))
    }

    /// Where `name` would land, if it is a member still being looked for.
    fn target(&self, dest: &Path, name: &str) -> Option<PathBuf> {
        let path = join_normalized(dest, &[name]);
        self.pending.contains(&path).then_some(path)
    }

    /// Records that `path` has been written out.
    fn claim(&mut self, path: &Path) {
        self.pending.remove(path);
    }

    /// Whether every member asked for has been written out.
    fn satisfied(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Opens a ZIP. Content that matched no format is tried as one too, since a self-extracting ZIP
/// opens with an executable, so a failure there says the content was not recognised at all.
fn open_zip<R: Read + Seek>(reader: R, kind: Option<ArchiveKind>) -> Result<zip::ZipArchive<R>> {
    zip::ZipArchive::new(reader).map_err(|error| match kind {
        Some(_) => VendorError::Http(error.to_string()),
        None => VendorError::Http("not a recognised archive".to_owned()),
    })
}

/// Writes out a ZIP's members: all of them, or only the regular files `selection` still wants.
///
/// A selective pass opens no entry it was not asked for. Names are matched against the index
/// alone: opening an entry reads its local file header, which costs a round trip per member when
/// [`crate::remote_zip`] reads the ZIP over the network.
fn unzip(
    mut archive: zip::ZipArchive<impl Read + Seek>,
    dest: &Path,
    mut selection: Option<&mut Selection>,
) -> Result<()> {
    let mut chosen = Vec::new();
    for (index, name) in archive.file_names().enumerate() {
        // Some Windows tools write `\` between folders, which the ZIP format forbids.
        let name = name
            .map_err(|e| VendorError::Http(e.to_string()))?
            .replace('\\', "/");
        if let Some(out) = member_out(selection.as_deref_mut(), dest, &name) {
            chosen.push((index, name, out));
        }
    }

    let mut written = 0;
    for (index, name, out) in chosen {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| VendorError::Http(e.to_string()))?;
        if entry.is_dir() {
            if selection.is_none() {
                std::fs::create_dir_all(&out)?;
            }
            continue;
        }
        if entry.is_symlink() {
            if selection.is_none() {
                let mut target = String::new();
                entry.read_to_string(&mut target)?;
                if link_stays_inside(&name, Some(Path::new(&target))) {
                    write_link(dest, &out, Path::new(&target))?;
                }
            }
            continue;
        }
        let mode = entry.unix_mode();
        write_member(dest, &out, &mut entry, mode, &mut written)?;
        if let Some(wanted) = selection.as_deref_mut() {
            wanted.claim(&out);
        }
    }
    Ok(())
}

/// Writes out a tar's members: all of them, or only the regular files `selection` still wants.
///
/// A full pass writes regular files, folders and hard links. A symlink comes out only when its
/// target stays inside `dest`, and never on Windows, which refuses one without privileges.
///
/// A selective pass stops at the last wanted member. The early stop is what makes this worth doing for a `.tar.gz`: the entries after the last
/// wanted one are never pulled through the decompressor.
///
/// It does mean the stream's own trailer - a gzip CRC, an xz check - goes unverified, which is
/// the opposite of the choice [`members`] makes a few functions down. Deliberate, and the
/// difference is what each one is for: a listing exists to say what an archive holds, so a
/// stream that does not decode cleanly should say so there rather than at install time, and it
/// pays nothing to read on. Here the bytes wanted are already out and checked - tar carries a
/// checksum in every header - and reading to the end would give up the entire saving to
/// validate blocks nothing is taken from.
fn untar(reader: impl Read, dest: &Path, mut selection: Option<&mut Selection>) -> Result<()> {
    // A full pass writes under the canonical folder, as tar's own `unpack` does. On Windows its
    // `\\?\` prefix lifts the 260-character path limit.
    let canonical;
    let dest = if selection.is_none() {
        canonical = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
        canonical.as_path()
    } else {
        dest
    };
    let mut tarball = tar::Archive::new(reader);
    let mut written = 0;
    for entry in tarball.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let name = entry.path()?.to_string_lossy().into_owned();
        let Some(out) = member_out(selection.as_deref_mut(), dest, package_path(&name)) else {
            continue;
        };
        if kind.is_file() {
            let mode = entry.header().mode().ok();
            write_member(dest, &out, &mut entry, mode, &mut written)?;
            if let Some(wanted) = selection.as_deref_mut() {
                wanted.claim(&out);
                if wanted.satisfied() {
                    break;
                }
            }
        } else if selection.is_some() {
            // Only regular files come out selectively.
        } else if kind.is_dir() {
            std::fs::create_dir_all(out)?;
        } else if kind.is_hard_link()
            || (kind.is_symlink() && link_stays_inside(&name, entry.link_name()?.as_deref()))
        {
            // `unpack_in` checks that a hard link's source lies inside `dest`.
            entry.unpack_in(dest)?;
        }
    }
    Ok(())
}

/// Whether a symlink named `name` that points at `target` resolves inside the folder it is
/// extracted to. Always false on Windows, which refuses a symlink without privileges.
///
/// Lexical, so a chain of links can still lead out. Installation resolves every member before
/// moving it and refuses one that does.
fn link_stays_inside(name: &str, target: Option<&Path>) -> bool {
    if cfg!(windows) {
        return false;
    }
    let Some(target) = target.and_then(Path::to_str) else {
        return false;
    };
    if target.starts_with('/') {
        return false;
    }
    let folder = name.rsplit_once('/').map_or("", |(folder, _)| folder);
    let mut depth = 0usize;
    for part in folder.split('/').chain(target.split('/')) {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return false,
            },
            _ => depth += 1,
        }
    }
    true
}

/// A compressed stream is a tarball when it decompresses to a tar; otherwise it is a lone file,
/// named after the archive.
fn uncompress(
    archive: &Path,
    compression: Compression,
    file: File,
    dest: &Path,
    selection: Option<&mut Selection>,
) -> Result<()> {
    let mut decoder = compression.decoder(file)?;
    let head = read_head(&mut decoder)?;

    if is_tar(&head) {
        return untar(std::io::Cursor::new(head).chain(decoder), dest, selection);
    }

    let name = lone_file_name(archive, compression.suffix());
    let out = match selection {
        None => dest.join(&name),
        Some(wanted) => {
            wanted.see(dest, &name);
            // One member. If that is not what was asked for, nothing in here is, and not
            // decompressing it is the whole point.
            let Some(out) = wanted.target(dest, &name) else {
                return Ok(());
            };
            wanted.claim(&out);
            out
        }
    };
    let mut stream = std::io::Cursor::new(head).chain(decoder);
    write_member(dest, &out, &mut stream, None, &mut 0)?;
    Ok(())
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

/// Opens `archive` and identifies it, leaving the handle at the start.
///
/// The content decides, except for brotli, which has no magic bytes. A file the content does
/// not identify is brotli when its name ends in `.br`.
fn open_sniffed(archive: &Path) -> Result<(File, Option<ArchiveKind>)> {
    let mut file = File::open(archive)?;
    let header = read_head(&mut file)?;
    file.seek(SeekFrom::Start(0))?;
    let kind = sniff(&header).or_else(|| {
        archive
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("br"))
            .then_some(ArchiveKind::Compressed(Compression::Brotli))
    });
    Ok((file, kind))
}

/// Up to one tar header's worth of a stream's leading bytes, which is enough to identify it.
fn read_head(reader: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut head = vec![0u8; TAR_HEADER_LEN];
    let read = read_up_to(reader, &mut head)?;
    head.truncate(read);
    Ok(head)
}

fn read_up_to(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// The name a lone compressed file extracts to: its own, minus the compression suffix.
///
/// Shared by extraction and listing so the two cannot disagree about what a `.gz` or `.xz`
/// that is not a tar actually produces.
fn lone_file_name(archive: &Path, suffix: &str) -> String {
    let name = archive.file_name().map_or_else(
        || "archive".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    name.strip_suffix(suffix).unwrap_or(&name).to_owned()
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

/// The names inside a compressed stream, decoded on the fly and never stored.
///
/// The stream is always read to its end, past the tar's end-of-archive marker or through a lone
/// file whose name needs none of the payload. A gzip CRC or an xz check sits in the trailer, so
/// stopping early would let a damaged archive list cleanly here and fail at install time instead.
fn compressed_names(archive: &Path, compression: Compression, file: File) -> Result<Vec<String>> {
    let mut decoder = compression.decoder(file)?;
    let head = read_head(&mut decoder)?;

    if !is_tar(&head) {
        std::io::copy(&mut decoder, &mut std::io::sink())?;
        return Ok(vec![lone_file_name(archive, compression.suffix())]);
    }

    let mut tarball = tar::Archive::new(std::io::Cursor::new(head).chain(decoder));
    let names = names_in(&mut tarball)?;
    std::io::copy(&mut tarball.into_inner(), &mut std::io::sink())?;
    Ok(names)
}

/// The stream compressors a release wraps a tar, or a lone file, in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Gzip,
    Xz,
    Bzip2,
    Zstd,
    /// Brotli has no magic bytes, so only a `.br` name marks it.
    Brotli,
}

impl Compression {
    /// The suffix a lone compressed file loses when it is extracted.
    const fn suffix(self) -> &'static str {
        match self {
            Self::Gzip => ".gz",
            Self::Xz => ".xz",
            Self::Bzip2 => ".bz2",
            Self::Zstd => ".zst",
            Self::Brotli => ".br",
        }
    }

    /// A reader that decompresses `source`.
    ///
    /// Gzip, bzip2 and zstd read every concatenated stream, as their command-line tools do.
    fn decoder(self, source: impl Read + 'static) -> std::io::Result<Decoder> {
        let file = BufReader::new(source);
        let (inner, format): (Box<dyn Read>, _) = match self {
            Self::Gzip => (Box::new(flate2::read::MultiGzDecoder::new(file)), "gzip"),
            Self::Xz => (
                Box::new(lzma_rust2::XzReader::new_mem_limit(
                    file,
                    true,
                    XZ_MEMORY_LIMIT_KIB,
                )),
                "xz",
            ),
            Self::Bzip2 => (Box::new(bzip2::read::MultiBzDecoder::new(file)), "bzip2"),
            // zstd's default window limit, 128 MiB. A frame header may declare up to 2 GiB,
            // which the decoder would allocate before reading any data.
            Self::Zstd => (
                Box::new(zstd::stream::read::Decoder::with_buffer(file)?),
                "zstd",
            ),
            Self::Brotli => (
                Box::new(brotli_decompressor::Decompressor::new(file, 64 * 1024)),
                "brotli",
            ),
        };
        Ok(Decoder { inner, format })
    }
}

/// A decompressing reader whose errors say which format failed.
///
/// A tar reader passes its source's errors up unchanged, so without the label a damaged `.tar.xz`
/// reports only "invalid block checksum".
struct Decoder {
    inner: Box<dyn Read>,
    format: &'static str,
}

impl Read for Decoder {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("cannot decompress the {} data: {error}", self.format),
            )
        })
    }
}

fn zip_names(archive: &zip::ZipArchive<impl Read + Seek>) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for index in 0..archive.len() {
        // Read from the central directory, without parsing any local header.
        let entry = archive
            .by_index_data(index)
            .map_err(|e| VendorError::Http(e.to_string()))?;
        let name = entry.name().map_err(|e| VendorError::Http(e.to_string()))?;
        // A folder written with `\` ends in one.
        if entry.is_file() && !name.ends_with('\\') {
            // Some Windows tools write `\` between folders, which the ZIP format forbids.
            names.push(name.replace('\\', "/"));
        }
    }
    Ok(names)
}

fn tar_names(reader: impl Read) -> Result<Vec<String>> {
    names_in(&mut tar::Archive::new(reader))
}

fn names_in(archive: &mut tar::Archive<impl Read>) -> Result<Vec<String>> {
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

/// Writes out a 7z's regular files: all of them, or only those `selection` still wants.
///
/// A member is only reachable by decoding everything before it in its block, and a solid archive
/// keeps most of its files in one block. So a selective pass skips, undecoded, each block that
/// holds no wanted member, and stops once the last one is out.
fn un7z(file: File, dest: &Path, mut selection: Option<&mut Selection>) -> Result<()> {
    let mut reader =
        sevenz_rust2::ArchiveReader::new(BufReader::new(file), sevenz_rust2::Password::empty())
            .map_err(|error| seven_zip_error(&error))?;

    // Each entry's block, and the blocks that hold a wanted member. Names key the lookup
    // because the callback below is handed an entry, not its index.
    let archive = reader.archive();
    let block_of: HashMap<String, usize> = archive
        .files
        .iter()
        .zip(&archive.stream_map.file_block_index)
        .filter_map(|(entry, block)| Some((seven_zip_name(entry), (*block)?)))
        .collect();
    if let Some(wanted) = selection.as_deref_mut() {
        for entry in &archive.files {
            wanted.see(dest, &seven_zip_name(entry));
        }
    }
    let wanted_blocks: HashSet<usize> = selection.as_deref().map_or_else(HashSet::new, |wanted| {
        block_of
            .iter()
            .filter(|(name, _)| wanted.target(dest, name).is_some())
            .map(|(_, block)| *block)
            .collect()
    });

    let mut written = 0;
    reader
        .for_each_entries_with_decision(|entry, data| {
            let name = seven_zip_name(entry);
            let out = match selection.as_deref() {
                None => enclosed(&name).map(|relative| dest.join(relative)),
                Some(wanted) if wanted.satisfied() => return Ok(EntryDecision::Stop),
                Some(wanted) => {
                    let target = wanted.target(dest, &name);
                    if target.is_none()
                        && block_of
                            .get(&name)
                            .is_some_and(|block| !wanted_blocks.contains(block))
                    {
                        return Ok(EntryDecision::SkipBlock);
                    }
                    target.filter(|_| enclosed(&name).is_some())
                }
            };
            let Some(out) = out else {
                return Ok(EntryDecision::Continue);
            };
            if entry.is_directory {
                if selection.is_none() {
                    std::fs::create_dir_all(&out)?;
                }
                return Ok(EntryDecision::Continue);
            }
            // Only regular files: a symlink's data is its target, and an anti-item deletes.
            if entry.is_anti_item || unix_mode(entry).is_some_and(|mode| mode & S_IFMT == S_IFLNK) {
                return Ok(EntryDecision::Continue);
            }
            write_member(dest, &out, data, unix_mode(entry), &mut written)?;
            if let Some(wanted) = selection.as_deref_mut() {
                wanted.claim(&out);
            }
            // `Continue` verifies the entry's checksum. The next entry stops the pass once
            // nothing is left to find.
            Ok(EntryDecision::Continue)
        })
        .map_err(|error| seven_zip_error(&error))
}

/// The file paths a 7z holds, read from its index alone.
///
/// Like [`zip_names`], this decodes no member, so a damaged payload lists cleanly and fails at
/// extraction instead.
fn seven_zip_names(file: File) -> Result<Vec<String>> {
    let archive =
        sevenz_rust2::Archive::read(&mut BufReader::new(file), &sevenz_rust2::Password::empty())
            .map_err(|error| seven_zip_error(&error))?;
    Ok(archive
        .files
        .iter()
        .filter(|entry| {
            !entry.is_directory
                && !entry.is_anti_item
                && unix_mode(entry).is_none_or(|mode| mode & S_IFMT != S_IFLNK)
        })
        .map(seven_zip_name)
        .collect())
}

/// An entry's path with `/` separators. 7-Zip on Windows may store `\`.
fn seven_zip_name(entry: &sevenz_rust2::ArchiveEntry) -> String {
    entry.name.replace('\\', "/")
}

/// The Unix mode 7-Zip stores in an entry's attributes, when it stored one.
const fn unix_mode(entry: &sevenz_rust2::ArchiveEntry) -> Option<u32> {
    let attributes = entry.windows_attributes;
    if entry.has_windows_attributes && attributes & SEVEN_ZIP_UNIX_EXTENSION != 0 {
        Some(attributes >> 16)
    } else {
        None
    }
}

/// Where an entry called `name` is written, if anywhere: inside `dest` for a full pass, or where
/// a member `selection` still wants lands.
fn member_out(selection: Option<&mut Selection>, dest: &Path, name: &str) -> Option<PathBuf> {
    let relative = selection.map_or(Some(()), |wanted| {
        wanted.see(dest, name);
        wanted.target(dest, name).map(|_| ())
    });
    relative
        .and_then(|()| enclosed(name))
        .map(|relative| dest.join(relative))
}

/// The most an archive may unpack to, all its members together.
const OUTPUT_LIMIT: u64 = 8 << 30;

/// Writes one regular file to `out` and returns its length, counting it into `written` too.
///
/// The folder it lands in is created first and must resolve inside `dest`, so nothing is written
/// through a link that leads out. On Unix the file gets `mode`'s permission bits, never setuid,
/// setgid or sticky. Without a mode, a native binary or a script is made executable.
fn write_member(
    dest: &Path,
    out: &Path,
    reader: &mut (impl Read + ?Sized),
    mode: Option<u32>,
    written: &mut u64,
) -> std::io::Result<u64> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
        if !parent.canonicalize()?.starts_with(dest.canonicalize()?) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{} resolves outside the extraction", out.display()),
            ));
        }
    }
    let mut sink = File::create(out)?;
    let before = *written;
    copy_capped(reader, &mut sink, written, OUTPUT_LIMIT)?;
    sink.flush()?;
    drop(sink);
    set_mode(out, mode)?;
    Ok(*written - before)
}

/// Copies `reader` into `sink`, failing once `written` passes `limit`.
fn copy_capped(
    reader: &mut (impl Read + ?Sized),
    sink: &mut impl Write,
    written: &mut u64,
    limit: u64,
) -> std::io::Result<()> {
    let room = limit.saturating_sub(*written);
    let copied = std::io::copy(&mut (&mut *reader).take(room.saturating_add(1)), sink)?;
    count_output(written, copied, limit)
}

/// Adds `more` bytes to `written`, failing once the total passes `limit`.
fn count_output(written: &mut u64, more: u64, limit: u64) -> std::io::Result<()> {
    *written = written.saturating_add(more);
    if *written > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("it unpacks to more than {} GiB", limit >> 30),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(out: &Path, mode: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = match mode {
        Some(mode) => mode & 0o777,
        None => {
            let mut head = [0u8; 4];
            let read = read_up_to(&mut File::open(out)?, &mut head)?;
            if !crate::fsx::looks_executable(&head[..read]) {
                return Ok(());
            }
            std::fs::metadata(out)?.permissions().mode() & 0o777 | 0o111
        }
    };
    std::fs::set_permissions(out, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the unix signature, which can fail"
)]
const fn set_mode(_: &Path, _: Option<u32>) -> std::io::Result<()> {
    Ok(())
}

/// Makes a symlink at `out` pointing at `target`, in a folder inside `dest`.
#[cfg(unix)]
fn write_link(dest: &Path, out: &Path, target: &Path) -> std::io::Result<()> {
    write_member(dest, out, &mut std::io::empty(), None, &mut 0)?;
    std::fs::remove_file(out)?;
    std::os::unix::fs::symlink(target, out)
}

/// [`link_stays_inside`] refuses every link on Windows, so none is made.
#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the unix signature, which can fail"
)]
const fn write_link(_: &Path, _: &Path, _: &Path) -> std::io::Result<()> {
    Ok(())
}

/// `name` as a relative path that stays inside the folder it is joined to, or `None`.
///
/// `/` is the only separator. A `\` is refused on every platform, since Windows reads it as a
/// separator, and every part must be one plain path component there too.
///
/// On Windows a device name like `CON` or `aux.txt` is refused, and so is a part ending in a dot
/// or a space, which Windows strips, so that `a.` and `a` would collide.
fn enclosed(name: &str) -> Option<PathBuf> {
    if name.starts_with('/') || name.contains('\\') {
        return None;
    }
    let mut path = PathBuf::new();
    for part in name.split('/') {
        if matches!(part, "" | ".") {
            continue;
        }
        let mut components = Path::new(part).components();
        let plain =
            matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
        let windows_refuses = cfg!(windows)
            && (crate::fsx::is_reserved_on_windows(part) || part.ends_with(['.', ' ']));
        if !plain || part.contains(':') || windows_refuses {
            return None;
        }
        path.push(part);
    }
    path.components().next().is_some().then_some(path)
}

fn seven_zip_error(error: &sevenz_rust2::Error) -> VendorError {
    VendorError::Http(format!("cannot read the 7z archive: {error}"))
}

/// RAR archives, read through RARLAB's `UnRAR` library, which opens them by path.
#[cfg(feature = "rar")]
mod rar {
    use std::path::Path;

    use unrar::error::{Code, UnrarError};

    use super::{Selection, member_out};
    use crate::error::{Result, VendorError};

    /// Extracts the regular files and folders of a RAR into `dest`, or only the members
    /// `selection` asks for.
    ///
    /// Like 7z, symlinks and names that would escape `dest` are left out. A selective pass that
    /// cannot finish stops early, so the full extraction runs instead.
    pub(super) fn extract(
        archive: &Path,
        dest: &Path,
        mut selection: Option<&mut Selection>,
    ) -> Result<()> {
        let mut cursor = unrar::Archive::new(archive)
            .open_for_processing()
            .map_err(error)?;
        let mut written = 0;
        while let Some(entry) = cursor.read_header().map_err(error)? {
            let header = entry.entry();
            if header.is_split() {
                return Err(split());
            }
            let name = entry_name(&header.filename);
            let Some(out) = member_out(selection.as_deref_mut(), dest, &name) else {
                cursor = entry.skip().map_err(error)?;
                continue;
            };
            if header.is_directory() {
                if selection.is_none() {
                    std::fs::create_dir_all(&out)?;
                }
                cursor = entry.skip().map_err(error)?;
                continue;
            }
            if is_symlink(header.file_attr) {
                cursor = entry.skip().map_err(error)?;
                continue;
            }
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // `UnRAR` writes the file at `dest` and its name, which is `out`. It checks the CRC,
            // carries a Unix mode across, and finds a file reference's source the same way.
            cursor = match entry.extract_with_base(dest) {
                Ok(next) => next,
                // A RAR 5 file reference (`rar -oi`) copies an earlier entry, which a selective
                // pass may have skipped. On Linux the `unrar` crate names the output file
                // instead of a base folder, so `UnRAR` cannot find the source at all.
                Err(UnrarError {
                    code: Code::EReference,
                    ..
                }) => {
                    if selection.is_some() {
                        return Ok(());
                    }
                    return Err(error(
                        "it stores a file as a reference to another (`rar -oi`), whose source cannot be found",
                    ));
                }
                Err(other) => return Err(error(other)),
            };
            // Where the attributes do not mark a symlink, the entry still becomes a link, or
            // nothing where links need privileges. Neither is a file. A link to a folder is
            // removed as a folder on Windows.
            match std::fs::symlink_metadata(&out) {
                Ok(file) if file.is_file() => {
                    super::count_output(&mut written, file.len(), super::OUTPUT_LIMIT)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        super::set_mode(&out, Some(file.permissions().mode()))?;
                    }
                }
                Ok(_) => {
                    std::fs::remove_file(&out).or_else(|_| std::fs::remove_dir(&out))?;
                    continue;
                }
                Err(_) => continue,
            }
            if let Some(wanted) = selection.as_deref_mut() {
                wanted.claim(&out);
                if wanted.satisfied() {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The file paths a RAR holds, read from its headers alone.
    ///
    /// On Unix a Unix-made symlink is left out. Elsewhere the headers do not say, so extraction
    /// is what leaves it out.
    pub(super) fn names(archive: &Path) -> Result<Vec<String>> {
        let listing = unrar::Archive::new(archive)
            .open_for_listing()
            .map_err(error)?;
        let mut names = Vec::new();
        for header in listing {
            let header = header.map_err(error)?;
            if header.is_split() {
                return Err(split());
            }
            if header.is_file() && !is_symlink(header.file_attr) {
                names.push(entry_name(&header.filename));
            }
        }
        Ok(names)
    }

    /// An entry's path with `/` separators. `UnRAR` on Windows reports `\`.
    fn entry_name(path: &Path) -> String {
        let name = path.to_string_lossy();
        if cfg!(windows) {
            name.replace('\\', "/")
        } else {
            name.into_owned()
        }
    }

    /// Whether an entry's attributes mark a symlink. `UnRAR` reports a Unix mode only on Unix,
    /// for an archive made on Unix.
    const fn is_symlink(attributes: u32) -> bool {
        cfg!(unix) && attributes & super::S_IFMT == super::S_IFLNK
    }

    fn split() -> VendorError {
        error("multi-volume archives are not supported")
    }

    fn error(error: impl std::fmt::Display) -> VendorError {
        VendorError::Http(format!("cannot read the RAR archive: {error}"))
    }
}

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
        VendorError::Http("this build of vendor cannot read RAR archives".to_owned())
    }
}

/// The ZIP inside a CRX container, read in place.
fn crx_zip(archive: &Path) -> Result<Offset<BufReader<File>>> {
    let mut file = File::open(archive)?;
    let head = read_head(&mut file)?;
    let length = file.metadata()?.len();
    let start = crx_payload_offset(&head)
        .filter(|start| *start <= length)
        .ok_or_else(|| VendorError::Http("unsupported CRX header".to_owned()))?;
    Ok(Offset::new(BufReader::new(file), start)?)
}

/// Byte offset of the ZIP payload inside a CRX file, for both CRX2 and CRX3 layouts.
///
/// `header` needs the first 16 bytes. The offset may still lie past the end of the file.
#[must_use]
pub fn crx_payload_offset(header: &[u8]) -> Option<u64> {
    let le = |at: usize| -> Option<u64> {
        let slice: [u8; 4] = header.get(at..at + 4)?.try_into().ok()?;
        Some(u64::from(u32::from_le_bytes(slice)))
    };
    if !header.starts_with(b"Cr24") {
        return None;
    }
    match le(4)? {
        2 => 16_u64.checked_add(le(8)?)?.checked_add(le(12)?),
        3 => 12_u64.checked_add(le(8)?),
        _ => None,
    }
}

/// A reader over `inner` that starts `start` bytes in, so a ZIP inside a container reads as a
/// ZIP of its own.
struct Offset<R> {
    inner: R,
    start: u64,
}

impl<R: Seek> Offset<R> {
    fn new(mut inner: R, start: u64) -> std::io::Result<Self> {
        inner.seek(SeekFrom::Start(start))?;
        Ok(Self { inner, start })
    }
}

impl<R: Read> Read for Offset<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<R: Seek> Seek for Offset<R> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a seek before the start of the ZIP",
            )
        };
        let position = match position {
            SeekFrom::Start(at) => SeekFrom::Start(self.start.checked_add(at).ok_or_else(invalid)?),
            relative => relative,
        };
        self.inner
            .seek(position)?
            .checked_sub(self.start)
            .ok_or_else(invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::{ArchiveKind, Compression, TAR_MAGIC_OFFSET, crx_payload_offset, extract, sniff};
    use std::io::Write;

    #[test]
    fn enclosed_refuses_backslashes_and_anything_but_plain_parts() {
        use super::enclosed;
        for name in [
            r"a\..\x",
            r"\x",
            r"\\h\s\x",
            "../x",
            "a/../../x",
            "/x",
            "C:x",
            "c:/x",
            "",
            "./",
        ] {
            assert_eq!(enclosed(name), None, "{name}");
        }
        assert_eq!(
            enclosed("./bin//tool"),
            Some(std::path::Path::new("bin").join("tool"))
        );
        for name in ["CON", "bin/aux.txt", "com1", "tool.", "tool "] {
            assert_eq!(enclosed(name).is_none(), cfg!(windows), "{name}");
        }
    }

    #[test]
    fn sniffing_recognises_the_supported_containers() {
        assert_eq!(sniff(b"PK\x03\x04rest"), Some(ArchiveKind::Zip));
        assert_eq!(sniff(b"Cr24\x02\0\0\0"), Some(ArchiveKind::Crx));
        assert_eq!(
            sniff(&[0x1f, 0x8b, 0x08]),
            Some(ArchiveKind::Compressed(Compression::Gzip))
        );
        assert_eq!(sniff(b"not an archive"), None);

        let mut tar = vec![0u8; 512];
        tar[TAR_MAGIC_OFFSET..TAR_MAGIC_OFFSET + 5].copy_from_slice(b"ustar");
        assert_eq!(sniff(&tar), Some(ArchiveKind::Tar));
    }

    #[test]
    fn crx_offsets_follow_the_two_container_versions() {
        let mut crx2 = b"Cr24".to_vec();
        crx2.extend_from_slice(&2u32.to_le_bytes());
        crx2.extend_from_slice(&3u32.to_le_bytes()); // public key length
        crx2.extend_from_slice(&5u32.to_le_bytes()); // signature length
        crx2.extend_from_slice(&[0u8; 8]);
        assert_eq!(crx_payload_offset(&crx2), Some(24));

        let mut crx3 = b"Cr24".to_vec();
        crx3.extend_from_slice(&3u32.to_le_bytes());
        crx3.extend_from_slice(&4u32.to_le_bytes()); // header length
        crx3.extend_from_slice(&[0u8; 8]);
        assert_eq!(crx_payload_offset(&crx3), Some(16));
    }

    #[test]
    fn zip_archives_round_trip_through_extract() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("a.zip");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file::<_, ()>("nested/hello.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer.finish().unwrap();
        }
        let out = dir.path().join("out");
        extract(&archive_path, &out).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("nested/hello.txt")).unwrap(),
            "hi"
        );
    }

    #[test]
    fn tar_gz_archives_round_trip_through_extract() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("a.tar.gz");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "fzf", &b"hi"[..]).unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = dir.path().join("out");
        extract(&archive_path, &out).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("fzf")).unwrap(), "hi");
    }

    #[test]
    fn a_full_tar_extraction_keeps_only_links_that_stay_inside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.tar");
        {
            let mut builder = tar::Builder::new(std::fs::File::create(&path).unwrap());
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "pkg/bin/tool", &b"hi"[..])
                .unwrap();
            for (name, target) in [
                ("pkg/tool", "bin/tool"),
                ("pkg/passwd", "/etc/passwd"),
                ("pkg/climb", "../../secret"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_cksum();
                builder.append_link(&mut header, name, target).unwrap();
            }
            builder.finish().unwrap();
        }

        // Windows refuses a symlink without privileges, which used to fail the whole extraction.
        let out = dir.path().join("out");
        extract(&path, &out).unwrap();
        assert_eq!(std::fs::read(out.join("pkg/bin/tool")).unwrap(), b"hi");
        assert!(std::fs::symlink_metadata(out.join("pkg/passwd")).is_err());
        assert!(std::fs::symlink_metadata(out.join("pkg/climb")).is_err());
        let inside = std::fs::symlink_metadata(out.join("pkg/tool"));
        if cfg!(windows) {
            assert!(inside.is_err());
        } else {
            assert!(inside.unwrap().file_type().is_symlink());
        }
    }

    #[test]
    fn a_v7_tar_without_the_ustar_magic_is_still_a_tar() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("a.tar.gz");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_old();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::new(0));
            header.set_cksum();
            builder
                .append_data(&mut header, "jq-1.8.2/COPYING", &b"hi"[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let out = dir.path().join("out");
        super::extract_members(&archive_path, &out, &["jq-1.8.2/COPYING".to_owned()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("jq-1.8.2/COPYING")).unwrap(),
            "hi"
        );
        assert_eq!(super::members(&archive_path).unwrap(), ["jq-1.8.2/COPYING"]);

        // Zeroes, as at the end of a tar, are not a header.
        assert!(!super::is_tar(&[0; 512]));
    }

    #[test]
    fn tar_xz_archives_round_trip_through_extract() {
        // `sinelaw/fresh` and others publish `.tar.xz`, which used to be unopenable.
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("a.tar.xz");
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "fresh", &b"hi"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut compressed = Vec::new();
        xz_compress(&tarred, &mut compressed);
        std::fs::write(&archive_path, &compressed).unwrap();

        // Sniffed from its magic bytes, like every other container.
        assert_eq!(
            sniff(&compressed),
            Some(ArchiveKind::Compressed(Compression::Xz))
        );
        let out = dir.path().join("out");
        extract(&archive_path, &out).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("fresh")).unwrap(), "hi");
    }

    #[test]
    fn every_xz_check_type_extracts_and_lists() {
        // `upx` ships SHA-256-checked `.tar.xz`; xz itself defaults to CRC64.
        use lzma_rust2::CheckType;

        let dir = tempfile::tempdir().unwrap();
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "upx", &b"hi"[..]).unwrap();
            builder.finish().unwrap();
        }
        for check in [
            CheckType::None,
            CheckType::Crc32,
            CheckType::Crc64,
            CheckType::Sha256,
        ] {
            let mut compressed = Vec::new();
            xz_compress_checked(&tarred, &mut compressed, check);
            let path = dir.path().join(format!("{check:?}.tar.xz"));
            std::fs::write(&path, compressed).unwrap();

            assert_eq!(super::members(&path).unwrap(), ["upx"], "{check:?}");
            let out = dir.path().join(format!("out-{check:?}"));
            super::extract_members(&path, &out, &["upx".to_owned()]).unwrap();
            assert_eq!(std::fs::read_to_string(out.join("upx")).unwrap(), "hi");
        }
    }

    #[test]
    fn a_damaged_stream_names_the_format_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let mut compressed = Vec::new();
        xz_compress_checked(
            &vec![b'q'; 4096],
            &mut compressed,
            lzma_rust2::CheckType::Sha256,
        );
        // The SHA-256 sits just before the 12-byte index and the 12-byte stream footer.
        let check = compressed.len() - 40;
        compressed[check] ^= 0xff;
        let path = dir.path().join("notes.txt.xz");
        std::fs::write(&path, compressed).unwrap();

        let error = super::members(&path).unwrap_err().to_string();
        assert!(
            error.starts_with("cannot decompress the xz data: "),
            "{error}"
        );
        let error = extract(&path, &dir.path().join("out"))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("cannot decompress the xz data: "),
            "{error}"
        );
    }

    #[test]
    fn plain_xz_becomes_a_single_file_named_without_the_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("notes.txt.xz");
        let mut compressed = Vec::new();
        xz_compress(b"plain content", &mut compressed);
        std::fs::write(&archive_path, compressed).unwrap();

        let out = dir.path().join("out");
        extract(&archive_path, &out).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("notes.txt")).unwrap(),
            "plain content"
        );
    }

    /// A tar.gz holding `wanted`, then `bulk` filled with compressible padding.
    fn tar_gz_with_padding(path: &std::path::Path, wanted: &str, bulk: &str, bulk_len: usize) {
        let file = std::fs::File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for (name, size) in [(wanted, 2usize), (bulk, bulk_len)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(size as u64);
            header.set_mode(0o644);
            header.set_cksum();
            let body = vec![b'x'; size];
            let body = if size == 2 { b"hi".to_vec() } else { body };
            builder.append_data(&mut header, name, &body[..]).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn selective_extraction_writes_only_the_members_asked_for() {
        let dir = tempfile::tempdir().unwrap();

        let zipped = dir.path().join("a.zip");
        {
            let file = std::fs::File::create(&zipped).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            for name in ["bin/tool", "share/man/tool.1", "other-platform/tool"] {
                writer
                    .start_file::<_, ()>(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(b"hi").unwrap();
            }
            writer.finish().unwrap();
        }

        let out = dir.path().join("out");
        super::extract_members(&zipped, &out, &["bin/tool".to_owned()]).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("bin/tool")).unwrap(), "hi");
        // The rest of the archive was never written out.
        assert!(!out.join("share").exists());
        assert!(!out.join("other-platform").exists());
    }

    #[test]
    fn selective_extraction_resolves_names_as_paths_not_strings() {
        // A `./` prefix is how plenty of tars spell their entries, and users write either form.
        let dir = tempfile::tempdir().unwrap();
        let tgz = dir.path().join("a.tar.gz");
        tar_gz_with_padding(&tgz, "./bin/tool", "docs/manual.txt", 64);

        let out = dir.path().join("out");
        super::extract_members(&tgz, &out, &["bin/tool".to_owned()]).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("bin/tool")).unwrap(), "hi");
        assert!(!out.join("docs").exists());
    }

    #[test]
    fn selective_extraction_of_a_tar_stops_at_the_last_wanted_member() {
        // The point of the early stop: the padding after the wanted file is never decompressed,
        // so it never reaches the disk either.
        let dir = tempfile::tempdir().unwrap();
        let tgz = dir.path().join("a.tar.gz");
        tar_gz_with_padding(&tgz, "tool", "bulk.bin", 4 * 1024 * 1024);

        let out = dir.path().join("out");
        super::extract_members(&tgz, &out, &["tool".to_owned()]).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("tool")).unwrap(), "hi");
        assert!(!out.join("bulk.bin").exists());
    }

    #[test]
    fn a_member_the_selective_pass_misses_falls_back_to_full_extraction() {
        // A directory cannot be pulled out selectively, so the whole archive comes out and the
        // caller sees exactly what it saw before this path existed.
        let dir = tempfile::tempdir().unwrap();
        let zipped = dir.path().join("a.zip");
        {
            let file = std::fs::File::create(&zipped).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .add_directory::<_, ()>("themes", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer
                .start_file::<_, ()>("themes/dark.css", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer.finish().unwrap();
        }

        let out = dir.path().join("out");
        super::extract_members(&zipped, &out, &["themes".to_owned()]).unwrap();
        assert!(out.join("themes").is_dir());
        assert_eq!(
            std::fs::read_to_string(out.join("themes/dark.css")).unwrap(),
            "hi"
        );
    }

    #[test]
    fn a_member_the_archive_does_not_hold_extracts_nothing_more() {
        let dir = tempfile::tempdir().unwrap();
        let tgz = dir.path().join("a.tar.gz");
        tar_gz_with_padding(&tgz, "tool", "bulk.bin", 64);

        let out = dir.path().join("out");
        super::extract_members(&tgz, &out, &["toool".to_owned()]).unwrap();
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
    }

    #[test]
    fn a_lone_compressed_file_is_selected_by_the_name_it_extracts_to() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("notes.txt.gz");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            encoder.write_all(b"plain content").unwrap();
            encoder.finish().unwrap();
        }

        let out = dir.path().join("out");
        super::extract_members(&archive_path, &out, &["notes.txt".to_owned()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("notes.txt")).unwrap(),
            "plain content"
        );
    }

    #[test]
    fn a_zip_written_with_backslashes_lists_and_extracts_with_slashes() {
        // Windows PowerShell 5's Compress-Archive writes names like this.
        let dir = tempfile::tempdir().unwrap();
        let zipped = dir.path().join("a.zip");
        {
            let file = std::fs::File::create(&zipped).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file(r"dir\tool", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(super::members(&zipped).unwrap(), ["dir/tool"]);
        let out = dir.path().join("out");
        super::extract_members(&zipped, &out, &["dir/tool".to_owned()]).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("dir/tool")).unwrap(), "hi");
    }

    #[test]
    fn a_gzip_of_several_members_is_read_to_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("notes.txt.gz");
        let mut bytes = Vec::new();
        for part in [&b"first, "[..], b"second"] {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(part).unwrap();
            bytes.extend(encoder.finish().unwrap());
        }
        std::fs::write(&archive_path, bytes).unwrap();

        let out = dir.path().join("out");
        super::extract_members(&archive_path, &out, &["notes.txt".to_owned()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("notes.txt")).unwrap(),
            "first, second"
        );
    }

    #[test]
    fn selective_extraction_of_a_tar_xz_writes_only_the_wanted_member() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("a.tar.xz");
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            for name in ["fresh", "README.md"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(2);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, &b"hi"[..]).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut compressed = Vec::new();
        xz_compress(&tarred, &mut compressed);
        std::fs::write(&archive_path, &compressed).unwrap();

        let out = dir.path().join("out");
        super::extract_members(&archive_path, &out, &["fresh".to_owned()]).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("fresh")).unwrap(), "hi");
        assert!(!out.join("README.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_selected_zip_member_keeps_its_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let zipped = dir.path().join("a.zip");
        {
            let file = std::fs::File::create(&zipped).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file::<_, ()>(
                    "tool",
                    zip::write::SimpleFileOptions::default().unix_permissions(0o755),
                )
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer.finish().unwrap();
        }

        let out = dir.path().join("out");
        super::extract_members(&zipped, &out, &["tool".to_owned()]).unwrap();
        let mode = std::fs::metadata(out.join("tool"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "the binary has to stay runnable");
    }

    #[test]
    fn output_past_the_limit_is_refused_across_members() {
        let mut written = 0;
        let mut sink = Vec::new();
        super::copy_capped(&mut &b"abc"[..], &mut sink, &mut written, 5).unwrap();
        let error = super::copy_capped(&mut &b"abc"[..], &mut sink, &mut written, 5).unwrap_err();
        assert!(
            error.to_string().contains("unpacks to more than"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_lone_compressed_binary_comes_out_executable_and_a_text_file_does_not() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        for (name, content, executable) in [
            ("tool.gz", &b"\x7fELF\x02rest"[..], true),
            ("notes.txt.gz", &b"plain"[..], false),
        ] {
            let path = dir.path().join(name);
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(content).unwrap();
            std::fs::write(&path, encoder.finish().unwrap()).unwrap();

            let out = dir.path().join(format!("out-{name}"));
            extract(&path, &out).unwrap();
            let lone = out.join(name.trim_end_matches(".gz"));
            let mode = std::fs::metadata(lone).unwrap().permissions().mode();
            assert_eq!(mode & 0o111 != 0, executable, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_zip_member_never_keeps_setuid() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let zipped = dir.path().join("a.zip");
        {
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&zipped).unwrap());
            writer
                .start_file::<_, ()>(
                    "tool",
                    zip::write::SimpleFileOptions::default().unix_permissions(0o4755),
                )
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer.finish().unwrap();
        }
        for selective in [false, true] {
            let out = dir.path().join(format!("out-{selective}"));
            if selective {
                super::extract_members(&zipped, &out, &["tool".to_owned()]).unwrap();
            } else {
                extract(&zipped, &out).unwrap();
            }
            let mode = std::fs::metadata(out.join("tool"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o7777, 0o755, "selective: {selective}");
        }
    }

    #[test]
    fn members_are_listed_without_extracting_anything() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();

        // A tar.gz, as most Unix releases ship.
        let tgz = dir.path().join("a.tar.gz");
        {
            let file = std::fs::File::create(&tgz).unwrap();
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            for name in ["tool-1.0/LICENSE", "tool-1.0/tool"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(2);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, &b"hi"[..]).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }
        let mut listed = super::members(&tgz).unwrap();
        listed.sort();
        assert_eq!(listed, ["tool-1.0/LICENSE", "tool-1.0/tool"]);
        // Nothing was written out: only the archive is in the directory.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // A zip, as most Windows releases ship.
        let zipped = dir.path().join("b.zip");
        {
            let file = std::fs::File::create(&zipped).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file::<_, ()>("tool.exe", zip::write::FileOptions::default())
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(super::members(&zipped).unwrap(), ["tool.exe"]);

        // A tar.xz, which has to be decompressed before it can be listed.
        let txz = dir.path().join("c.tar.xz");
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "nested/fresh", &b"hi"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut compressed = Vec::new();
        xz_compress(&tarred, &mut compressed);
        std::fs::write(&txz, compressed).unwrap();
        assert_eq!(super::members(&txz).unwrap(), ["nested/fresh"]);
    }

    /// A ZIP holding one entry, as the payload of an extension container.
    fn zip_bytes(name: &str) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file::<_, ()>(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"hi").unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn a_crx_whose_payload_starts_past_its_end_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut crx = b"Cr24".to_vec();
        crx.extend_from_slice(&2u32.to_le_bytes());
        crx.extend_from_slice(&u32::MAX.to_le_bytes());
        crx.extend_from_slice(&u32::MAX.to_le_bytes());
        let path = dir.path().join("ext.crx");
        std::fs::write(&path, &crx).unwrap();
        assert_eq!(crx_payload_offset(&crx), Some(16 + 2 * u64::from(u32::MAX)));

        let error = super::members(&path).unwrap_err().to_string();
        assert_eq!(error, "unsupported CRX header");
    }

    #[test]
    fn crx_containers_are_listed_through_their_wrapped_zip() {
        let dir = tempfile::tempdir().unwrap();
        let payload = zip_bytes("manifest.json");

        // CRX2: the public key and signature sit between the header and the ZIP.
        let mut crx2 = b"Cr24".to_vec();
        crx2.extend_from_slice(&2u32.to_le_bytes());
        crx2.extend_from_slice(&3u32.to_le_bytes()); // public key length
        crx2.extend_from_slice(&5u32.to_le_bytes()); // signature length
        crx2.extend_from_slice(&[0u8; 8]); // the key and signature themselves
        crx2.extend_from_slice(&payload);
        let crx2_path = dir.path().join("ext2.crx");
        std::fs::write(&crx2_path, &crx2).unwrap();
        assert_eq!(sniff(&crx2), Some(ArchiveKind::Crx));
        assert_eq!(super::members(&crx2_path).unwrap(), ["manifest.json"]);

        // CRX3: one length covers the whole protobuf header.
        let mut crx3 = b"Cr24".to_vec();
        crx3.extend_from_slice(&3u32.to_le_bytes());
        crx3.extend_from_slice(&4u32.to_le_bytes()); // header length
        crx3.extend_from_slice(&[0u8; 4]);
        crx3.extend_from_slice(&payload);
        let crx3_path = dir.path().join("ext3.crx");
        std::fs::write(&crx3_path, &crx3).unwrap();
        assert_eq!(super::members(&crx3_path).unwrap(), ["manifest.json"]);

        // Nothing was written out: only the two containers are in the directory.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// Appends `input`, xz-compressed with xz's default CRC64 check, to `out`.
    fn xz_compress(input: &[u8], out: &mut Vec<u8>) {
        xz_compress_checked(input, out, lzma_rust2::CheckType::Crc64);
    }

    fn xz_compress_checked(input: &[u8], out: &mut Vec<u8>, check: lzma_rust2::CheckType) {
        let mut options = lzma_rust2::XzOptions::with_preset(1);
        options.set_check_sum_type(check);
        let mut writer = lzma_rust2::XzWriter::new(out, options).unwrap();
        writer.write_all(input).unwrap();
        writer.finish().unwrap();
    }

    /// A tar of `count` files of `size` bytes each, xz-compressed.
    fn tar_xz(count: usize, size: usize) -> Vec<u8> {
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            for index in 0..count {
                let body = vec![b'a'; size];
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, format!("big/file-{index}"), &body[..])
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        let mut compressed = Vec::new();
        xz_compress(&tarred, &mut compressed);
        compressed
    }

    #[test]
    fn a_large_tar_xz_is_listed_without_storing_its_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.tar.xz");
        std::fs::write(&path, tar_xz(4, 2 * 1024 * 1024)).unwrap();

        let listed = super::members(&path).unwrap();
        assert_eq!(
            listed,
            ["big/file-0", "big/file-1", "big/file-2", "big/file-3"]
        );
        // 8 MiB decompressed, and not a byte of it written anywhere.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_truncated_xz_is_an_error_rather_than_a_made_up_name() {
        // Listing derives a lone file's name from the archive's own, so a stream that stops
        // decoding could quietly look like one. It has to stay an error, as it is for extraction.
        let dir = tempfile::tempdir().unwrap();

        // Truncated before anything decodes at all.
        let mut nothing = Vec::new();
        xz_compress(&vec![b'z'; 400_000], &mut nothing);
        nothing.truncate(nothing.len() / 2);
        let nothing_path = dir.path().join("notes.txt.xz");
        std::fs::write(&nothing_path, nothing).unwrap();
        assert!(super::members(&nothing_path).is_err());

        // Truncated after a tar header has come through, so the listing starts and then runs out.
        let mut partial = tar_xz(4, 512 * 1024);
        partial.truncate(partial.len() * 2 / 3);
        let partial_path = dir.path().join("big.tar.xz");
        std::fs::write(&partial_path, partial).unwrap();
        assert!(super::members(&partial_path).is_err());
    }

    #[test]
    fn a_tar_xz_padded_past_its_end_marker_still_lists() {
        // What GNU tar really ships: zero blocks after the end-of-archive marker. A tar reader
        // stops at the marker, and the listing reads on through the padding to reach the xz check.
        let dir = tempfile::tempdir().unwrap();
        for pad in [0usize, 8 * 1024, 64 * 1024, 1024 * 1024] {
            let mut tarred = Vec::new();
            {
                let mut builder = tar::Builder::new(&mut tarred);
                let mut header = tar::Header::new_gnu();
                header.set_size(2);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, "tool", &b"hi"[..])
                    .unwrap();
                builder.finish().unwrap();
            }
            tarred.extend(std::iter::repeat_n(0u8, pad));
            let mut compressed = Vec::new();
            xz_compress(&tarred, &mut compressed);
            let path = dir.path().join(format!("pad-{pad}.tar.xz"));
            std::fs::write(&path, compressed).unwrap();
            assert_eq!(
                super::members(&path).unwrap(),
                ["tool"],
                "padded with {pad} trailing bytes"
            );
        }
    }

    #[test]
    fn a_damaged_lone_compressed_file_is_an_error_rather_than_a_made_up_name() {
        // Both branches derive a lone file's name from the archive's own, so a payload that does
        // not decode could quietly look like one. It has to stay an error, as it is for extraction.
        let dir = tempfile::tempdir().unwrap();
        let mut whole = Vec::new();
        {
            let mut encoder =
                flate2::write::GzEncoder::new(&mut whole, flate2::Compression::fast());
            encoder.write_all(&vec![b'q'; 400_000]).unwrap();
            encoder.finish().unwrap();
        }

        // Truncated well past the 512 bytes the tar sniff reads.
        let mut truncated = whole.clone();
        truncated.truncate(truncated.len() / 2);
        let truncated_path = dir.path().join("notes.txt.gz");
        std::fs::write(&truncated_path, truncated).unwrap();
        assert!(super::members(&truncated_path).is_err());
        assert!(extract(&truncated_path, &dir.path().join("out-truncated")).is_err());

        // Intact deflate data with a damaged trailer: only reading to the very end catches this.
        let mut checksum = whole;
        let trailer = checksum.len() - 5;
        checksum[trailer] ^= 0xff;
        let checksum_path = dir.path().join("checksum.txt.gz");
        std::fs::write(&checksum_path, checksum).unwrap();
        assert!(super::members(&checksum_path).is_err());
        assert!(extract(&checksum_path, &dir.path().join("out-checksum")).is_err());
    }

    #[test]
    fn directory_entries_are_left_out_of_the_listing() {
        // A `member` naming a directory cannot install - the move falls back to a file copy when
        // rename cannot cross filesystems - so listing one would let a wrong `member` look right.
        let dir = tempfile::tempdir().unwrap();

        let zipped = dir.path().join("with-dirs.zip");
        {
            let file = std::fs::File::create(&zipped).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .add_directory::<_, ()>("tool/bin", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer
                .start_file::<_, ()>("tool/bin/tool", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(super::members(&zipped).unwrap(), ["tool/bin/tool"]);

        let tarred = dir.path().join("with-dirs.tar");
        {
            let file = std::fs::File::create(&tarred).unwrap();
            let mut builder = tar::Builder::new(file);
            let mut directory = tar::Header::new_gnu();
            directory.set_entry_type(tar::EntryType::Directory);
            directory.set_size(0);
            directory.set_mode(0o755);
            directory.set_cksum();
            builder
                .append_data(&mut directory, "tool/bin", std::io::empty())
                .unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "tool/bin/tool", &b"hi"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        assert_eq!(super::members(&tarred).unwrap(), ["tool/bin/tool"]);
    }

    #[test]
    fn links_are_left_out_of_the_listing_in_zip_and_tar() {
        let dir = tempfile::tempdir().unwrap();
        let zipped = dir.path().join("links.zip");
        {
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&zipped).unwrap());
            writer
                .start_file::<_, ()>("tool", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"hi").unwrap();
            writer
                .add_symlink::<_, _, ()>("link", "tool", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.finish().unwrap();
        }
        assert_eq!(super::members(&zipped).unwrap(), ["tool"]);

        let tarred = dir.path().join("links.tar");
        {
            let mut builder = tar::Builder::new(std::fs::File::create(&tarred).unwrap());
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "tool", &b"hi"[..])
                .unwrap();
            for kind in [tar::EntryType::Symlink, tar::EntryType::Link] {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_cksum();
                builder
                    .append_link(&mut header, format!("{kind:?}"), "tool")
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        assert_eq!(super::members(&tarred).unwrap(), ["tool"]);
    }

    #[test]
    fn lone_compressed_files_are_listed_under_the_name_they_extract_to() {
        // The registry lets a `member` name a `.gz` or `.xz` that is not a tar, in which case
        // extraction writes exactly one file - so listing has to report that one name, not fail.
        let dir = tempfile::tempdir().unwrap();

        let gzipped = dir.path().join("yamlfmt.gz");
        {
            let file = std::fs::File::create(&gzipped).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            encoder.write_all(b"not a tar").unwrap();
            encoder.finish().unwrap();
        }
        assert_eq!(super::members(&gzipped).unwrap(), ["yamlfmt"]);

        let xzed = dir.path().join("yamlfmt.xz");
        let mut compressed = Vec::new();
        xz_compress(b"not a tar", &mut compressed);
        std::fs::write(&xzed, compressed).unwrap();
        assert_eq!(super::members(&xzed).unwrap(), ["yamlfmt"]);

        // And that is the name extraction really produces.
        let out = dir.path().join("out");
        extract(&gzipped, &out).unwrap();
        extract(&xzed, &out).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("yamlfmt")).unwrap(),
            "not a tar"
        );
    }

    #[test]
    fn plain_gzip_becomes_a_single_file_named_without_the_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("notes.txt.gz");
        {
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            encoder.write_all(b"plain content").unwrap();
            encoder.finish().unwrap();
        }
        let out = dir.path().join("out");
        extract(&archive_path, &out).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("notes.txt")).unwrap(),
            "plain content"
        );
    }

    #[test]
    fn unrecognised_content_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.bin");
        std::fs::write(&path, b"definitely not an archive").unwrap();
        let error = extract(&path, &dir.path().join("out")).unwrap_err();
        assert_eq!(error.to_string(), "not a recognised archive");
        let error = super::members(&path).unwrap_err();
        assert_eq!(error.to_string(), "not a recognised archive");
    }

    mod seven_zip {
        use std::path::Path;

        use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

        use super::super::{ArchiveKind, extract, extract_members, members, sniff};

        /// Writes a 7z of `files`, each in its own block, or all in one block when `solid`.
        fn write(path: &Path, files: &[(&str, &[u8])], solid: bool) {
            let mut writer = ArchiveWriter::create(path).unwrap();
            if solid {
                let entries = files
                    .iter()
                    .map(|(n, _)| ArchiveEntry::new_file(n))
                    .collect();
                let readers = files.iter().map(|(_, d)| SourceReader::new(*d)).collect();
                writer.push_archive_entries(entries, readers).unwrap();
            } else {
                for (name, data) in files {
                    writer
                        .push_archive_entry(ArchiveEntry::new_file(name), Some(*data))
                        .unwrap();
                }
            }
            writer.finish().unwrap();
        }

        #[test]
        fn a_7z_is_sniffed_and_extracts_whole() {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("download");
            write(
                &archive,
                &[("bin/tool.exe", b"exe"), ("README.txt", b"hi")],
                true,
            );

            assert_eq!(
                sniff(&std::fs::read(&archive).unwrap()),
                Some(ArchiveKind::SevenZip)
            );
            let out = dir.path().join("out");
            extract(&archive, &out).unwrap();
            assert_eq!(std::fs::read(out.join("bin/tool.exe")).unwrap(), b"exe");
            assert_eq!(std::fs::read(out.join("README.txt")).unwrap(), b"hi");
        }

        #[test]
        fn named_members_come_out_of_solid_and_split_archives() {
            for solid in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let archive = dir.path().join("a.7z");
                let files: [(&str, &[u8]); 3] =
                    [("a.txt", b"a"), ("dir/b.txt", b"b"), ("c.txt", b"c")];
                write(&archive, &files, solid);

                let out = dir.path().join("out");
                extract_members(&archive, &out, &["dir/b.txt".to_owned()]).unwrap();
                assert_eq!(std::fs::read(out.join("dir/b.txt")).unwrap(), b"b");
                assert!(!out.join("a.txt").exists(), "solid: {solid}");
                assert!(!out.join("c.txt").exists(), "solid: {solid}");
            }
        }

        #[test]
        fn a_block_without_a_wanted_member_is_never_decoded() {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("a.7z");
            let noise: Vec<u8> = (0..64 * 1024_u32).map(|i| (i * 7919 % 251) as u8).collect();
            write(
                &archive,
                &[("skip.bin", &noise), ("keep.txt", b"kept")],
                false,
            );

            // Packed data starts after the 32-byte start header, and the first block is
            // `skip.bin`. Damaging it fails any pass that decodes that block.
            let mut bytes = std::fs::read(&archive).unwrap();
            for byte in &mut bytes[40..80] {
                *byte ^= 0xff;
            }
            std::fs::write(&archive, &bytes).unwrap();

            let out = dir.path().join("out");
            extract_members(&archive, &out, &["keep.txt".to_owned()]).unwrap();
            assert_eq!(std::fs::read(out.join("keep.txt")).unwrap(), b"kept");
            assert!(extract(&archive, &dir.path().join("all")).is_err());
        }

        #[test]
        fn members_lists_files_from_the_index() {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("a.7z");
            let mut writer = ArchiveWriter::create(&archive).unwrap();
            writer
                .push_archive_entry::<&[u8]>(ArchiveEntry::new_directory("bin"), None)
                .unwrap();
            writer
                .push_archive_entry(ArchiveEntry::new_file("bin/tool"), Some(&b"x"[..]))
                .unwrap();
            writer.finish().unwrap();

            assert_eq!(members(&archive).unwrap(), ["bin/tool"]);
        }

        #[test]
        fn an_entry_that_escapes_the_folder_is_not_written() {
            let dir = tempfile::tempdir().unwrap();
            let archive = dir.path().join("a.7z");
            write(&archive, &[("../evil.txt", b"x"), ("ok.txt", b"y")], true);

            let out = dir.path().join("out");
            extract(&archive, &out).unwrap();
            assert!(!dir.path().join("evil.txt").exists());
            assert_eq!(std::fs::read(out.join("ok.txt")).unwrap(), b"y");

            let picked = dir.path().join("picked");
            extract_members(&archive, &picked, &["../evil.txt".to_owned()]).unwrap();
            assert!(!dir.path().join("evil.txt").exists());
        }
    }

    /// `input` compressed as `suffix` says: `bz2`, `zst` or `br`.
    fn compress(suffix: &str, input: &[u8]) -> Vec<u8> {
        match suffix {
            "bz2" => {
                let mut encoder =
                    bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
                encoder.write_all(input).unwrap();
                encoder.finish().unwrap()
            }
            "zst" => zstd::stream::encode_all(input, 1).unwrap(),
            "br" => {
                let mut out = Vec::new();
                {
                    let mut encoder = brotli::CompressorWriter::new(&mut out, 4096, 5, 22);
                    encoder.write_all(input).unwrap();
                }
                out
            }
            other => panic!("no encoder for {other}"),
        }
    }

    /// A tar holding each `(name, content)`.
    fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            for (name, content) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, *content).unwrap();
            }
            builder.finish().unwrap();
        }
        tarred
    }

    #[test]
    fn bzip2_and_zstd_are_sniffed_from_their_magic_bytes() {
        assert_eq!(
            sniff(&compress("bz2", b"x")),
            Some(ArchiveKind::Compressed(Compression::Bzip2))
        );
        assert_eq!(
            sniff(&compress("zst", b"x")),
            Some(ArchiveKind::Compressed(Compression::Zstd))
        );
        // `BZh` needs a block size digit after it.
        assert_eq!(sniff(b"BZhello"), None);
        // A tar whose first member spells the bzip2 magic is still a tar.
        assert_eq!(
            sniff(&tar_of(&[("BZh9-notes.txt", b"hi")])),
            Some(ArchiveKind::Tar)
        );
    }

    #[test]
    fn bzip2_zstd_and_brotli_tars_extract_list_and_select() {
        let dir = tempfile::tempdir().unwrap();
        let tarred = tar_of(&[("tool/bin/tool", b"hi"), ("tool/README", b"docs")]);
        for suffix in ["bz2", "zst", "br"] {
            let path = dir.path().join(format!("tool.tar.{suffix}"));
            std::fs::write(&path, compress(suffix, &tarred)).unwrap();

            assert_eq!(
                super::members(&path).unwrap(),
                ["tool/bin/tool", "tool/README"],
                "{suffix}"
            );

            let all = dir.path().join(format!("all-{suffix}"));
            extract(&path, &all).unwrap();
            assert_eq!(std::fs::read(all.join("tool/README")).unwrap(), b"docs");

            let picked = dir.path().join(format!("picked-{suffix}"));
            super::extract_members(&path, &picked, &["tool/bin/tool".to_owned()]).unwrap();
            assert_eq!(std::fs::read(picked.join("tool/bin/tool")).unwrap(), b"hi");
            assert!(!picked.join("tool/README").exists(), "{suffix}");
        }
    }

    #[test]
    fn lone_bzip2_zstd_and_brotli_files_lose_their_suffix() {
        // restic ships each Unix build as one bare `restic_<version>_<os>_<arch>.bz2`.
        let dir = tempfile::tempdir().unwrap();
        for suffix in ["bz2", "zst", "br"] {
            let path = dir.path().join(format!("restic_linux_amd64.{suffix}"));
            std::fs::write(&path, compress(suffix, b"binary")).unwrap();

            assert_eq!(super::members(&path).unwrap(), ["restic_linux_amd64"]);
            let out = dir.path().join(format!("out-{suffix}"));
            super::extract_members(&path, &out, &["restic_linux_amd64".to_owned()]).unwrap();
            assert_eq!(
                std::fs::read(out.join("restic_linux_amd64")).unwrap(),
                b"binary"
            );
        }
    }

    #[test]
    fn concatenated_bzip2_and_zstd_streams_read_to_the_end() {
        // `pbzip2` and `zstd -T0` can write several streams back to back.
        let dir = tempfile::tempdir().unwrap();
        for suffix in ["bz2", "zst"] {
            let mut joined = compress(suffix, b"first ");
            joined.extend(compress(suffix, b"second"));
            let path = dir.path().join(format!("notes.txt.{suffix}"));
            std::fs::write(&path, joined).unwrap();

            let out = dir.path().join(format!("out-{suffix}"));
            extract(&path, &out).unwrap();
            assert_eq!(
                std::fs::read_to_string(out.join("notes.txt")).unwrap(),
                "first second",
                "{suffix}"
            );
        }
    }

    #[test]
    fn brotli_is_recognised_by_name_only() {
        let dir = tempfile::tempdir().unwrap();
        let brotli = compress("br", b"plain content");

        let named = dir.path().join("notes.txt.br");
        std::fs::write(&named, &brotli).unwrap();
        assert_eq!(super::members(&named).unwrap(), ["notes.txt"]);

        // The name marks brotli in any case, and the member keeps the name's case.
        let shouted = dir.path().join("NOTES.TXT.BR");
        std::fs::write(&shouted, &brotli).unwrap();
        assert_eq!(super::members(&shouted).unwrap(), ["NOTES.TXT.BR"]);

        // The same bytes under another name are not an archive vendor reads.
        let unnamed = dir.path().join("notes.bin");
        std::fs::write(&unnamed, &brotli).unwrap();
        assert!(super::members(&unnamed).is_err());
    }

    #[test]
    fn a_zstd_frame_asking_for_a_2_gib_window_is_refused() {
        // A frame header declaring a 2 GiB window and no content size, then one raw block.
        let frame = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0xa8, 0x09, 0x00, 0x00, b'x'];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt.zst");
        std::fs::write(&path, frame).unwrap();

        let error = super::members(&path).unwrap_err().to_string();
        assert!(
            error.starts_with("cannot decompress the zstd data: "),
            "{error}"
        );
    }

    #[test]
    fn an_xz_stream_asking_for_a_huge_dictionary_is_refused() {
        let mut compressed = Vec::new();
        xz_compress(b"tiny", &mut compressed);
        // The block header follows the 12-byte stream header: its size, flags, the LZMA2 filter
        // id and property size, then the dictionary byte. 36 declares 1 GiB.
        let header = 12;
        let header_len = (usize::from(compressed[header]) + 1) * 4;
        compressed[header + 4] = 36;
        let mut crc = flate2::Crc::new();
        crc.update(&compressed[header..header + header_len - 4]);
        compressed[header + header_len - 4..header + header_len]
            .copy_from_slice(&crc.sum().to_le_bytes());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt.xz");
        std::fs::write(&path, compressed).unwrap();

        let error = super::members(&path).unwrap_err().to_string();
        assert!(
            error.starts_with("cannot decompress the xz data: "),
            "{error}"
        );
    }

    #[test]
    fn a_damaged_zstd_stream_names_the_format_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let mut compressed = compress("zst", &vec![b'q'; 4096]);
        compressed.truncate(compressed.len() - 4);
        let path = dir.path().join("notes.txt.zst");
        std::fs::write(&path, compressed).unwrap();

        let error = super::members(&path).unwrap_err().to_string();
        assert!(
            error.starts_with("cannot decompress the zstd data: "),
            "{error}"
        );
    }

    /// RAR test archives. `WinRAR` 7 made the RAR 5 pair from `tool/bin/tool` ("hi"),
    /// `tool/README` ("docs") and an empty `tool/empty/`, once plain and once solid. RAR 4 comes
    /// from the `unrar` crate's test data and holds `VERSION`.
    #[cfg(feature = "rar")]
    mod rar_fixtures {
        pub const TOOL: &[u8] = include_bytes!("../tests/fixtures/rar/tool.rar");
        pub const TOOL_SOLID: &[u8] = include_bytes!("../tests/fixtures/rar/tool_solid.rar");
        pub const RAR4: &[u8] = include_bytes!("../tests/fixtures/rar/rar4.rar");
        /// 4 KiB of random bytes, stored uncompressed as `blob.bin`.
        pub const BLOB: &[u8] = include_bytes!("../tests/fixtures/rar/blob.rar");
        /// `pkg/a.bin`, and `pkg/b.bin` stored as a reference to it (`rar -oi`). Both hold the
        /// same 2 KiB.
        pub const REFERENCE: &[u8] = include_bytes!("../tests/fixtures/rar/reference.rar");
    }

    #[cfg(feature = "rar")]
    #[test]
    fn rar_4_and_5_are_sniffed_from_their_magic_bytes() {
        assert_eq!(sniff(rar_fixtures::TOOL), Some(ArchiveKind::Rar));
        assert_eq!(sniff(rar_fixtures::RAR4), Some(ArchiveKind::Rar));
    }

    #[cfg(feature = "rar")]
    #[test]
    fn rar_5_archives_extract_list_and_select() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("tool.rar", rar_fixtures::TOOL),
            ("tool_solid.rar", rar_fixtures::TOOL_SOLID),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();

            let mut listed = super::members(&path).unwrap();
            listed.sort();
            assert_eq!(listed, ["tool/README", "tool/bin/tool"], "{name}");

            let all = dir.path().join(format!("all-{name}"));
            extract(&path, &all).unwrap();
            assert_eq!(std::fs::read(all.join("tool/README")).unwrap(), b"docs");
            assert_eq!(std::fs::read(all.join("tool/bin/tool")).unwrap(), b"hi");
            assert!(all.join("tool/empty").is_dir(), "{name}");

            let picked = dir.path().join(format!("picked-{name}"));
            super::extract_members(&path, &picked, &["tool/bin/tool".to_owned()]).unwrap();
            assert_eq!(std::fs::read(picked.join("tool/bin/tool")).unwrap(), b"hi");
            assert!(!picked.join("tool/README").exists(), "{name}");
        }
    }

    #[cfg(feature = "rar")]
    #[test]
    fn a_rar_file_reference_extracts_where_unrar_can_find_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ref.rar");
        std::fs::write(&path, rar_fixtures::REFERENCE).unwrap();

        let mut listed = super::members(&path).unwrap();
        listed.sort();
        assert_eq!(listed, ["pkg/a.bin", "pkg/b.bin"]);

        let out = dir.path().join("out");
        let extracted = super::extract_members(&path, &out, &["pkg/b.bin".to_owned()]);
        if cfg!(any(target_os = "linux", target_os = "netbsd")) {
            let error = extracted.unwrap_err().to_string();
            assert!(error.contains("`rar -oi`"), "{error}");
            return;
        }
        extracted.unwrap();
        let copy = std::fs::read(out.join("pkg/b.bin")).unwrap();
        assert_eq!(copy.len(), 2048);
        assert_eq!(copy, std::fs::read(out.join("pkg/a.bin")).unwrap());
    }

    #[cfg(feature = "rar")]
    #[test]
    fn rar_4_archives_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.rar");
        std::fs::write(&path, rar_fixtures::RAR4).unwrap();

        assert_eq!(super::members(&path).unwrap(), ["VERSION"]);
        let out = dir.path().join("out");
        super::extract_members(&path, &out, &["VERSION".to_owned()]).unwrap();
        assert!(out.join("VERSION").is_file());
    }

    #[cfg(feature = "rar")]
    #[test]
    fn a_rar_cut_inside_an_entry_says_so() {
        // `UnRAR` reads a cut at an entry boundary as the archive's end. A short download fails
        // before it gets here, since the body falls short of its length.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.rar");
        std::fs::write(&path, &rar_fixtures::BLOB[..2048]).unwrap();

        let error = extract(&path, &dir.path().join("out"))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("cannot read the RAR archive"), "{error}");
    }
}
