//! 7z archives.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use sevenz_rust2::EntryDecision;

use super::{S_IFLNK, S_IFMT, Selection, enclosed, write_member};
use crate::error::{Result, VendorError};

/// The 7z attribute bit that says the high 16 bits hold a Unix mode.
const SEVEN_ZIP_UNIX_EXTENSION: u32 = 0x8000;

/// Writes out a 7z's regular files: all of them, or only those `selection` still wants.
///
/// A member is only reachable by decoding everything before it in its block, and a solid archive
/// keeps most of its files in one block. So a selective pass skips, undecoded, each block that
/// holds no wanted member, and stops once the last one is out.
pub(super) fn un7z(file: File, dest: &Path, mut selection: Option<&mut Selection>) -> Result<()> {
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
pub(super) fn seven_zip_names(file: File) -> Result<Vec<String>> {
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
pub(super) const fn unix_mode(entry: &sevenz_rust2::ArchiveEntry) -> Option<u32> {
    let attributes = entry.windows_attributes;
    if entry.has_windows_attributes && attributes & SEVEN_ZIP_UNIX_EXTENSION != 0 {
        Some(attributes >> 16)
    } else {
        None
    }
}

fn seven_zip_error(error: &sevenz_rust2::Error) -> VendorError {
    VendorError::Archive(format!("cannot read the 7z archive: {error}"))
}
