//! RPM packages: a lead, a signature header, a header, then a compressed `cpio` archive of the
//! installed files.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use super::{ArchiveKind, S_IFMT, Selection, enclosed, read_head, sniff};
use crate::error::{Result, VendorError};

const RPM_MAGIC: &[u8] = &[0xed, 0xab, 0xee, 0xdb];
const LEAD_LEN: usize = 96;
const HEADER_MAGIC: &[u8] = &[0x8e, 0xad, 0xe8];

/// The cpio "new ASCII" format, without and with a checksum. RPM writes the first.
const CPIO_MAGICS: [&[u8]; 2] = [b"070701", b"070702"];
/// The longest name a cpio entry may carry. Linux's `PATH_MAX` is 4096.
const CPIO_NAME_MAX: usize = 4096;
/// The stripped cpio format RPM uses when a file is 4 GiB or larger.
const CPIO_STRIPPED_MAGIC: &[u8] = b"07070X";
const CPIO_HEADER_LEN: usize = 110;
const CPIO_TRAILER: &str = "TRAILER!!!";

const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;

/// Whether `header` opens an RPM package.
pub(super) fn is_rpm(header: &[u8]) -> bool {
    header.starts_with(RPM_MAGIC)
}

/// The file paths the package installs.
pub(super) fn names(archive: &Path) -> Result<Vec<String>> {
    let mut cpio = payload(archive)?;
    let mut names = Vec::new();
    while let Some(entry) = next_entry(&mut cpio)? {
        if entry.mode & S_IFMT == S_IFREG {
            names.push(entry.name);
        }
        skip_data(&mut cpio, entry.size)?;
    }
    Ok(names)
}

/// Writes out the package's regular files and folders, or only the files `selection` asks for.
///
/// Symlinks and names that would escape `dest` are left out, as for 7z and RAR.
pub(super) fn extract(
    archive: &Path,
    dest: &Path,
    mut selection: Option<&mut Selection>,
) -> Result<()> {
    let mut cpio = payload(archive)?;

    // A hard-linked file carries its data in the last of its links. The earlier ones have no
    // data, so their paths wait here for it, keyed by inode, with their mode.
    let mut waiting: HashMap<u32, (u32, Vec<PathBuf>)> = HashMap::new();

    while let Some(entry) = next_entry(&mut cpio)? {
        if let Some(wanted) = selection.as_deref_mut() {
            wanted.see(dest, &entry.name);
        }
        let out = selection.as_deref().map_or_else(
            || enclosed(&entry.name).map(|relative| dest.join(relative)),
            |wanted| {
                wanted
                    .target(dest, &entry.name)
                    .filter(|_| enclosed(&entry.name).is_some())
            },
        );
        let kind = entry.mode & S_IFMT;
        if kind == S_IFDIR {
            if let (Some(out), None) = (&out, &selection) {
                std::fs::create_dir_all(out)?;
            }
            skip_data(&mut cpio, entry.size)?;
            continue;
        }
        if kind != S_IFREG {
            skip_data(&mut cpio, entry.size)?;
            continue;
        }
        if entry.links > 1 && entry.size == 0 {
            if let Some(out) = out {
                waiting
                    .entry(entry.ino)
                    .or_insert_with(|| (entry.mode, Vec::new()))
                    .1
                    .push(out);
            }
            continue;
        }

        let mut targets = waiting
            .remove(&entry.ino)
            .map(|(_, paths)| paths)
            .unwrap_or_default();
        targets.extend(out);
        if targets.is_empty() {
            skip_data(&mut cpio, entry.size)?;
            continue;
        }
        write_file(&mut cpio, entry.size, entry.mode, &targets)?;
        if let Some(wanted) = selection.as_deref_mut() {
            for target in &targets {
                wanted.claim(target);
            }
            if wanted.satisfied() {
                break;
            }
        }
    }

    // An empty hard-linked file has no link with data, so its links are still waiting.
    for (mode, targets) in waiting.into_values() {
        write_file(&mut std::io::empty(), 0, mode, &targets)?;
        if let Some(wanted) = selection.as_deref_mut() {
            for target in &targets {
                wanted.claim(target);
            }
        }
    }
    Ok(())
}

/// The `NAME` tag of an RPM header, and the string type it holds.
const TAG_NAME: u32 = 1000;
const TYPE_STRING: u32 = 6;

/// The package's name, from the `NAME` tag of its main header.
pub(super) fn package_name(archive: &Path) -> Result<String> {
    let mut file = BufReader::new(File::open(archive)?);
    let mut lead = [0u8; LEAD_LEN];
    file.read_exact(&mut lead)
        .map_err(|_| error("it ends inside its lead"))?;
    if !is_rpm(&lead) {
        return Err(error("its lead is malformed"));
    }
    skip_header(&mut file, true)?;

    let mut preamble = [0u8; 16];
    file.read_exact(&mut preamble)
        .map_err(|_| error("it ends inside a header"))?;
    if !preamble.starts_with(HEADER_MAGIC) {
        return Err(error("a header is malformed"));
    }
    let word = |bytes: &[u8]| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let count = word(&preamble[8..12]) as usize;
    let store = word(&preamble[12..16]) as usize;
    // A header lists tens of tags in a few kilobytes. Far more is a damaged one.
    if count > 1 << 16 || store > 64 << 20 {
        return Err(error("a header is malformed"));
    }
    let mut index = vec![0u8; count * 16];
    file.read_exact(&mut index)
        .map_err(|_| error("it ends inside a header"))?;
    let mut data = vec![0u8; store];
    file.read_exact(&mut data)
        .map_err(|_| error("it ends inside a header"))?;
    index
        .as_chunks::<16>()
        .0
        .iter()
        .find(|entry| word(&entry[0..4]) == TAG_NAME && word(&entry[4..8]) == TYPE_STRING)
        .and_then(|entry| data.get(word(&entry[8..12]) as usize..))
        .and_then(|text| text.split(|byte| *byte == 0).next())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| error("its header names no package"))
}

/// The package's cpio payload, decompressed.
fn payload(archive: &Path) -> Result<Box<dyn Read>> {
    let mut file = BufReader::new(File::open(archive)?);
    let mut lead = [0u8; LEAD_LEN];
    file.read_exact(&mut lead)
        .map_err(|_| error("it ends inside its lead"))?;
    if !is_rpm(&lead) {
        return Err(error("its lead is malformed"));
    }
    // The signature header is padded to a multiple of 8 bytes, and the main header is not.
    skip_header(&mut file, true)?;
    skip_header(&mut file, false)?;

    let head = read_head(&mut file)?;
    let kind = sniff(&head);
    let stream = Cursor::new(head).chain(file);
    match kind {
        Some(ArchiveKind::Compressed(compression)) => Ok(Box::new(compression.decoder(stream)?)),
        _ if stream.get_ref().0.get_ref().starts_with(b"0707") => Ok(Box::new(stream)),
        // Old packages compress with raw lzma, which has no magic bytes to sniff.
        _ => Err(error(
            "its payload is compressed in a format vendor cannot read",
        )),
    }
}

/// Moves past one header structure: 16 bytes of preamble, an index, then a data store.
fn skip_header(file: &mut BufReader<File>, padded: bool) -> Result<()> {
    let mut preamble = [0u8; 16];
    file.read_exact(&mut preamble)
        .map_err(|_| error("it ends inside a header"))?;
    if !preamble.starts_with(HEADER_MAGIC) {
        return Err(error("a header is malformed"));
    }
    let count = u64::from(u32::from_be_bytes([
        preamble[8],
        preamble[9],
        preamble[10],
        preamble[11],
    ]));
    let store = u64::from(u32::from_be_bytes([
        preamble[12],
        preamble[13],
        preamble[14],
        preamble[15],
    ]));
    let mut length = count * 16 + store;
    if padded {
        length += (8 - (16 + length) % 8) % 8;
    }
    let length = i64::try_from(length).map_err(|_| error("a header is malformed"))?;
    file.seek_relative(length)?;
    Ok(())
}

/// One cpio entry's header, with the reader left at its data.
struct Entry {
    name: String,
    ino: u32,
    mode: u32,
    links: u32,
    size: u64,
}

/// The next entry, or `None` at the trailer.
fn next_entry(cpio: &mut impl Read) -> Result<Option<Entry>> {
    let mut header = [0u8; CPIO_HEADER_LEN];
    cpio.read_exact(&mut header)
        .map_err(|_| error("its payload ends early"))?;
    let magic = &header[..6];
    if magic == CPIO_STRIPPED_MAGIC {
        return Err(error(
            "its payload uses the large-file format, which vendor cannot read",
        ));
    }
    if !CPIO_MAGICS.contains(&magic) {
        return Err(error("its payload is not a cpio archive vendor can read"));
    }
    // Thirteen 8-digit hex fields follow the magic.
    let field = |index: usize| -> Result<u32> {
        let start = 6 + index * 8;
        std::str::from_utf8(&header[start..start + 8])
            .ok()
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .ok_or_else(|| error("a payload header is malformed"))
    };
    let ino = field(0)?;
    let mode = field(1)?;
    let links = field(4)?;
    let size = u64::from(field(6)?);
    let name_len = usize::try_from(field(11)?)
        .ok()
        .filter(|len| *len <= CPIO_NAME_MAX)
        .ok_or_else(|| error("a payload header is malformed"))?;

    // The name ends in a NUL, and the header and name together pad to 4 bytes.
    let padded = (CPIO_HEADER_LEN + name_len).next_multiple_of(4) - CPIO_HEADER_LEN;
    let mut name = vec![0u8; padded];
    cpio.read_exact(&mut name)
        .map_err(|_| error("its payload ends early"))?;
    name.truncate(name_len.saturating_sub(1));
    // `/` separators, as for 7z and RAR, so listing and extraction agree on every platform.
    let name = String::from_utf8_lossy(&name).replace('\\', "/");
    let name = super::package_path(&name).to_owned();

    if name == CPIO_TRAILER {
        return Ok(None);
    }
    Ok(Some(Entry {
        name,
        ino,
        mode,
        links,
        size,
    }))
}

/// Reads past an entry's data and its padding.
fn skip_data(cpio: &mut impl Read, size: u64) -> Result<()> {
    skip(cpio, size.next_multiple_of(4))
}

/// Reads past `length` bytes.
fn skip(cpio: &mut impl Read, length: u64) -> Result<()> {
    let skipped = std::io::copy(&mut cpio.take(length), &mut std::io::sink())?;
    if skipped < length {
        return Err(error("its payload ends early"));
    }
    Ok(())
}

/// Writes an entry's data to each of `targets`, then reads past its padding.
fn write_file(cpio: &mut impl Read, size: u64, mode: u32, targets: &[PathBuf]) -> Result<()> {
    let (first, rest) = targets
        .split_first()
        .expect("write_file is called with at least one target");
    if let Some(parent) = first.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut sink = File::create(first)?;
    let written = std::io::copy(&mut cpio.take(size), &mut sink)?;
    sink.flush()?;
    drop(sink);
    if written < size {
        return Err(error("its payload ends early"));
    }
    skip(cpio, size.next_multiple_of(4) - size)?;

    for path in rest {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(first, path)?;
    }
    #[cfg(unix)]
    for path in targets {
        use std::os::unix::fs::PermissionsExt;
        // Permission bits only. Setuid, setgid and sticky stay off, as the tar extraction does.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

fn error(reason: &str) -> VendorError {
    VendorError::Http(format!("cannot read the RPM package: {reason}"))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::super::{ArchiveKind, extract, extract_members, members, sniff};

    /// One cpio entry, as RPM writes it: `./`-relative names and inodes that number the files.
    struct Entry<'a> {
        name: &'a str,
        mode: u32,
        ino: u32,
        links: u32,
        data: &'a [u8],
    }

    fn file<'a>(name: &'a str, ino: u32, data: &'a [u8]) -> Entry<'a> {
        Entry {
            name,
            mode: 0o100_755,
            ino,
            links: 1,
            data,
        }
    }

    /// A newc cpio archive of `entries`, ended by the trailer.
    fn cpio(entries: &[Entry<'_>], magic: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let trailer = Entry {
            name: "TRAILER!!!",
            mode: 0,
            ino: 0,
            links: 1,
            data: b"",
        };
        for entry in entries.iter().chain(std::iter::once(&trailer)) {
            let fields = [
                entry.ino,
                entry.mode,
                0,
                0,
                entry.links,
                0,
                u32::try_from(entry.data.len()).unwrap(),
                0,
                0,
                0,
                0,
                u32::try_from(entry.name.len() + 1).unwrap(),
                0,
            ];
            out.extend_from_slice(magic.as_bytes());
            for field in fields {
                out.extend_from_slice(format!("{field:08X}").as_bytes());
            }
            out.extend_from_slice(entry.name.as_bytes());
            out.push(0);
            out.resize(out.len().next_multiple_of(4), 0);
            out.extend_from_slice(entry.data);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }

    /// An RPM whose main header holds one tag, `NAME`, set to `name`.
    fn named_rpm(name: &str) -> Vec<u8> {
        let mut out = vec![0xed, 0xab, 0xee, 0xdb, 3, 0];
        out.resize(96, 0);
        out.extend_from_slice(&[0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let store = format!("{name}\0");
        out.extend_from_slice(&[0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0]);
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&u32::try_from(store.len()).unwrap().to_be_bytes());
        for word in [1000u32, 6, 0, 1] {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(store.as_bytes());
        out
    }

    #[test]
    fn a_package_names_itself_in_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gh.rpm");
        std::fs::write(&path, named_rpm("gh")).unwrap();
        assert_eq!(super::package_name(&path).unwrap(), "gh");

        std::fs::write(&path, rpm(b"")).unwrap();
        let error = super::package_name(&path).unwrap_err().to_string();
        assert!(error.contains("names no package"), "{error}");
    }

    /// An RPM around `payload`. The signature header holds one entry and 5 bytes of data, so it
    /// needs padding, and the main header is empty.
    fn rpm(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0xed, 0xab, 0xee, 0xdb, 3, 0];
        out.resize(96, 0);
        out.extend_from_slice(&[0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0]);
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&5u32.to_be_bytes());
        out.extend_from_slice(&[0; 16]);
        out.extend_from_slice(b"abcde");
        out.resize(out.len().next_multiple_of(8), 0);
        out.extend_from_slice(&[0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(payload);
        out
    }

    fn tool_payload() -> Vec<u8> {
        cpio(
            &[
                Entry {
                    name: "./usr/share/doc/tool",
                    mode: 0o040_755,
                    ino: 1,
                    links: 2,
                    data: b"",
                },
                file("./usr/bin/tool", 2, b"hi"),
                file("./usr/share/doc/tool/README", 3, b"odd"),
                Entry {
                    name: "./usr/bin/tool-link",
                    mode: 0o120_777,
                    ino: 4,
                    links: 1,
                    data: b"tool",
                },
            ],
            "070701",
        )
    }

    fn gzip(input: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(input).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn packages_extract_list_and_select_with_every_payload_compression() {
        let dir = tempfile::tempdir().unwrap();
        let payload = tool_payload();
        // nfpm writes gzip, and Fedora and Rocky write zstd.
        for (label, compressed) in [
            ("gzip", gzip(&payload)),
            ("zstd", zstd::stream::encode_all(&payload[..], 1).unwrap()),
            ("plain", payload.clone()),
        ] {
            let path = dir.path().join(format!("tool-{label}.rpm"));
            std::fs::write(&path, rpm(&compressed)).unwrap();
            assert_eq!(sniff(&rpm(&compressed)), Some(ArchiveKind::Rpm));

            // The symlink and the folder are not members.
            assert_eq!(
                members(&path).unwrap(),
                ["usr/bin/tool", "usr/share/doc/tool/README"],
                "{label}"
            );

            let all = dir.path().join(format!("all-{label}"));
            extract(&path, &all).unwrap();
            assert_eq!(std::fs::read(all.join("usr/bin/tool")).unwrap(), b"hi");
            assert_eq!(
                std::fs::read(all.join("usr/share/doc/tool/README")).unwrap(),
                b"odd"
            );
            assert!(!all.join("usr/bin/tool-link").exists(), "{label}");

            let picked = dir.path().join(format!("picked-{label}"));
            extract_members(&path, &picked, &["usr/bin/tool".to_owned()]).unwrap();
            assert_eq!(std::fs::read(picked.join("usr/bin/tool")).unwrap(), b"hi");
            assert!(!picked.join("usr/share").exists(), "{label}");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(picked.join("usr/bin/tool"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o755, "{label}");
            }
        }
    }

    #[test]
    fn a_hard_link_gets_the_data_its_last_link_carries() {
        let payload = cpio(
            &[
                Entry {
                    name: "./usr/bin/first",
                    mode: 0o100_755,
                    ino: 7,
                    links: 2,
                    data: b"",
                },
                Entry {
                    name: "./usr/bin/second",
                    mode: 0o100_755,
                    ino: 7,
                    links: 2,
                    data: b"shared",
                },
            ],
            "070701",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("links.rpm");
        std::fs::write(&path, rpm(&gzip(&payload))).unwrap();

        let picked = dir.path().join("picked");
        extract_members(&path, &picked, &["usr/bin/first".to_owned()]).unwrap();
        assert_eq!(
            std::fs::read(picked.join("usr/bin/first")).unwrap(),
            b"shared"
        );
        assert!(!picked.join("usr/bin/second").exists());

        let all = dir.path().join("all");
        extract(&path, &all).unwrap();
        assert_eq!(std::fs::read(all.join("usr/bin/first")).unwrap(), b"shared");
        assert_eq!(
            std::fs::read(all.join("usr/bin/second")).unwrap(),
            b"shared"
        );
    }

    #[test]
    fn an_empty_hard_linked_file_is_still_written() {
        // Every link of an empty file has size 0, the last one included.
        let empty = |name| Entry {
            name,
            mode: 0o100_644,
            ino: 9,
            links: 2,
            data: b"",
        };
        let payload = cpio(&[empty("./etc/a"), empty("./etc/b")], "070701");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.rpm");
        std::fs::write(&path, rpm(&gzip(&payload))).unwrap();

        assert_eq!(members(&path).unwrap(), ["etc/a", "etc/b"]);
        let picked = dir.path().join("picked");
        extract_members(&path, &picked, &["etc/b".to_owned()]).unwrap();
        assert_eq!(std::fs::read(picked.join("etc/b")).unwrap(), b"");

        let all = dir.path().join("all");
        extract(&path, &all).unwrap();
        assert!(all.join("etc/a").is_file());
    }

    #[test]
    fn a_huge_name_length_is_malformed_rather_than_allocated() {
        let mut payload = cpio(&[file("./a", 1, b"hi")], "070701");
        // `namesize` is the twelfth field after the magic.
        let at = 6 + 11 * 8;
        payload[at..at + 8].copy_from_slice(b"FFFFFFFF");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.rpm");
        std::fs::write(&path, rpm(&payload)).unwrap();

        let error = members(&path).unwrap_err().to_string();
        assert_eq!(
            error,
            "cannot read the RPM package: a payload header is malformed"
        );
    }

    #[test]
    fn an_unknown_payload_compression_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lzma.rpm");
        // Raw lzma opens with its properties byte, often 0x5d.
        std::fs::write(&path, rpm(&[0x5d, 0, 0, 0x80, 0, 1, 2, 3])).unwrap();

        let error = members(&path).unwrap_err().to_string();
        assert!(error.contains("compressed in a format"), "{error}");
    }

    #[test]
    fn absolute_names_install_under_the_destination() {
        // nfpm, which builds the GitHub CLI's packages, writes `/usr/bin/gh`.
        let payload = cpio(&[file("/usr/bin/gh", 1, b"hi")], "070701");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gh.rpm");
        std::fs::write(&path, rpm(&gzip(&payload))).unwrap();

        assert_eq!(members(&path).unwrap(), ["usr/bin/gh"]);
        let picked = dir.path().join("picked");
        extract_members(&path, &picked, &["usr/bin/gh".to_owned()]).unwrap();
        assert_eq!(std::fs::read(picked.join("usr/bin/gh")).unwrap(), b"hi");
    }

    #[test]
    fn backslashed_names_never_land_outside_the_destination() {
        let names = [r"./a\..\..\..\escaped", r"\escaped", r"\\h\s\escaped"];
        let entries: Vec<_> = (1..)
            .zip(names)
            .map(|(ino, name)| file(name, ino, b"x"))
            .collect();
        let payload = cpio(&entries, "070701");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evil.rpm");
        std::fs::write(&path, rpm(&gzip(&payload))).unwrap();

        let out = dir.path().join("a/b/c/out");
        // A wanted name the package does not hold, as a crafted package would arrange.
        let _ = extract_members(&path, &out, &["usr/bin/tool".to_owned()]);
        extract(&path, &out).unwrap();
        let mut stray = Vec::new();
        for entry in walk(dir.path()) {
            if entry.file_name().is_some_and(|name| name == "escaped") && !entry.starts_with(&out) {
                stray.push(entry);
            }
        }
        assert!(stray.is_empty(), "{stray:?}");
    }

    /// Every path under `root`.
    fn walk(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path.clone());
                }
                found.push(path);
            }
        }
        found
    }

    #[test]
    fn the_large_file_payload_format_is_refused_by_name() {
        let payload = cpio(&[file("./usr/bin/tool", 1, b"hi")], "07070X");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.rpm");
        std::fs::write(&path, rpm(&gzip(&payload))).unwrap();

        let error = members(&path).unwrap_err().to_string();
        assert!(error.contains("large-file format"), "{error}");
    }

    #[test]
    fn a_cut_payload_says_so() {
        let payload = tool_payload();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.rpm");
        let package = rpm(&payload);
        std::fs::write(&path, &package[..package.len() - 150]).unwrap();

        let error = members(&path).unwrap_err().to_string();
        assert_eq!(error, "cannot read the RPM package: its payload ends early");
    }
}
