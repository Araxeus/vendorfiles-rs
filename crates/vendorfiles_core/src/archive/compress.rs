//! Single compressed files: gzip, bzip2, xz, zstd and brotli streams around one file.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use super::{Selection, is_tar, names_in, read_head, untar, write_member};
use crate::error::Result;

/// The most memory an xz stream may ask for. `xz -9` needs 65 MiB to decode, and a stream header
/// may otherwise declare a dictionary of up to 4 GiB.
const XZ_MEMORY_LIMIT_KIB: u32 = 256 * 1024;

/// A compressed stream is a tarball when it decompresses to a tar; otherwise it is a lone file,
/// named after the archive.
pub(super) fn uncompress(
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

/// The names inside a compressed stream, decoded on the fly and never stored.
///
/// The stream is always read to its end, past the tar's end-of-archive marker or through a lone
/// file whose name needs none of the payload. A gzip CRC or an xz check sits in the trailer, so
/// stopping early would let a damaged archive list cleanly here and fail at install time instead.
pub(super) fn compressed_names(
    archive: &Path,
    compression: Compression,
    file: File,
) -> Result<Vec<String>> {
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
    pub(super) fn decoder(self, source: impl Read + 'static) -> std::io::Result<Decoder> {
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
pub(super) struct Decoder {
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
