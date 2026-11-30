//! RAR archives, read through RARLAB's `UnRAR` library, which opens them by path.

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
                super::select::count_output(&mut written, file.len(), super::select::OUTPUT_LIMIT)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    super::select::set_mode(&out, Some(file.permissions().mode()))?;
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
    VendorError::Archive(format!("cannot read the RAR archive: {error}"))
}
