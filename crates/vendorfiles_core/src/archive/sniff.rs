//! Telling an archive's format from its first bytes.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::{ArchiveKind, Compression};
use crate::error::Result;

pub(super) const TAR_MAGIC_OFFSET: usize = 257;

const TAR_HEADER_LEN: usize = 512;

const TAR_CHECKSUM_OFFSET: usize = 148;

const SEVEN_ZIP_MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";

const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

/// RAR 4 follows this with `0x00`, and RAR 5 with `0x01 0x00`.
const RAR_MAGIC: &[u8] = b"Rar!\x1a\x07";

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
    if super::deb::is_deb(header) {
        return Some(ArchiveKind::Deb);
    }
    if super::rpm::is_rpm(header) {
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
pub(super) fn is_tar(header: &[u8]) -> bool {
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

/// Opens `archive` and identifies it, leaving the handle at the start.
///
/// The content decides, except for brotli, which has no magic bytes. A file the content does
/// not identify is brotli when its name ends in `.br`.
pub(super) fn open_sniffed(archive: &Path) -> Result<(File, Option<ArchiveKind>)> {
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
pub(super) fn read_head(reader: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut head = vec![0u8; TAR_HEADER_LEN];
    let read = read_up_to(reader, &mut head)?;
    head.truncate(read);
    Ok(head)
}

pub(super) fn read_up_to(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}
