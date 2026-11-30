//! ZIP archives, and the ZIP inside a CRX extension.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::{
    ArchiveKind, Selection, link_stays_inside, member_out, read_head, write_link, write_member,
};
use crate::error::{Result, VendorError};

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

/// Opens a ZIP. Content that matched no format is tried as one too, since a self-extracting ZIP
/// opens with an executable, so a failure there says the content was not recognised at all.
pub(super) fn open_zip<R: Read + Seek>(
    reader: R,
    kind: Option<ArchiveKind>,
) -> Result<zip::ZipArchive<R>> {
    zip::ZipArchive::new(reader).map_err(|error| match kind {
        Some(_) => VendorError::Archive(error.to_string()),
        None => VendorError::Archive("not a recognised archive".to_owned()),
    })
}

/// Writes out a ZIP's members: all of them, or only the regular files `selection` still wants.
///
/// A selective pass opens no entry it was not asked for. Names are matched against the index
/// alone: opening an entry reads its local file header, which costs a round trip per member when
/// [`crate::remote_zip`] reads the ZIP over the network.
pub(super) fn unzip(
    mut archive: zip::ZipArchive<impl Read + Seek>,
    dest: &Path,
    mut selection: Option<&mut Selection>,
) -> Result<()> {
    let mut chosen = Vec::new();
    for (index, name) in archive.file_names().enumerate() {
        // Some Windows tools write `\` between folders, which the ZIP format forbids.
        let name = name
            .map_err(|e| VendorError::Archive(e.to_string()))?
            .replace('\\', "/");
        if let Some(out) = member_out(selection.as_deref_mut(), dest, &name) {
            chosen.push((index, name, out));
        }
    }

    let mut written = 0;
    for (index, name, out) in chosen {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| VendorError::Archive(e.to_string()))?;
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

pub(super) fn zip_names(archive: &zip::ZipArchive<impl Read + Seek>) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for index in 0..archive.len() {
        // Read from the central directory, without parsing any local header.
        let entry = archive
            .by_index_data(index)
            .map_err(|e| VendorError::Archive(e.to_string()))?;
        let name = entry
            .name()
            .map_err(|e| VendorError::Archive(e.to_string()))?;
        // A folder written with `\` ends in one.
        if entry.is_file() && !name.ends_with('\\') {
            // Some Windows tools write `\` between folders, which the ZIP format forbids.
            names.push(name.replace('\\', "/"));
        }
    }
    Ok(names)
}

/// The ZIP inside a CRX container, read in place.
pub(super) fn crx_zip(archive: &Path) -> Result<Offset<BufReader<File>>> {
    let mut file = File::open(archive)?;
    let head = read_head(&mut file)?;
    let length = file.metadata()?.len();
    let start = crx_payload_offset(&head)
        .filter(|start| *start <= length)
        .ok_or_else(|| VendorError::Archive("unsupported CRX header".to_owned()))?;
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
pub(super) struct Offset<R> {
    inner: R,
    start: u64,
}

impl<R: Seek> Offset<R> {
    pub(super) fn new(mut inner: R, start: u64) -> std::io::Result<Self> {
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
