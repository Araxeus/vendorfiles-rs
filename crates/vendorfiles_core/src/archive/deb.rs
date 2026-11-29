//! Debian packages: an `ar` archive whose `data.tar` member holds the installed files.
//!
//! Only regular files and folders come out. Symlinks and hard links are left out, as for an RPM,
//! since a package is full of them and Windows refuses a symlink without privileges.

use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;

use super::{ArchiveKind, package_path, read_head, read_up_to, sniff};
use crate::error::{Result, VendorError};

const AR_MAGIC: &[u8] = b"!<arch>\n";
const AR_HEADER_LEN: usize = 60;

/// Whether `header` opens a Debian package: an `ar` archive whose first member is
/// `debian-binary`. A static library is an `ar` archive too, but not a package.
pub(super) fn is_deb(header: &[u8]) -> bool {
    header.starts_with(AR_MAGIC)
        && header
            .get(AR_MAGIC.len()..)
            .is_some_and(|rest| rest.starts_with(b"debian-binary"))
}

/// The regular files the package installs.
pub(super) fn names(archive: &Path) -> Result<Vec<String>> {
    let mut tarball = tar::Archive::new(data_tar(archive)?);
    let mut names = Vec::new();
    for entry in tarball.entries()? {
        let entry = entry?;
        if entry.header().entry_type().is_file() {
            names.push(package_path(&entry.path()?.to_string_lossy()).to_owned());
        }
    }
    Ok(names)
}

/// Writes out the package's regular files and folders.
pub(super) fn extract(archive: &Path, dest: &Path) -> Result<()> {
    let mut tarball = tar::Archive::new(data_tar(archive)?);
    for entry in tarball.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        // `unpack_in` drops a leading `/` and refuses `..`.
        if kind.is_file() || kind.is_dir() {
            entry.unpack_in(dest)?;
        }
    }
    Ok(())
}

/// The package's `data.tar`, decompressed.
pub(super) fn data_tar(archive: &Path) -> Result<Box<dyn Read>> {
    member_tar(archive, "data.tar")
}

/// The package's name, from the `Package:` field of its `control` file.
pub(super) fn package_name(archive: &Path) -> Result<String> {
    let mut tarball = tar::Archive::new(member_tar(archive, "control.tar")?);
    for entry in tarball.entries()? {
        let mut entry = entry?;
        if package_path(&entry.path()?.to_string_lossy()) != "control" {
            continue;
        }
        let mut control = String::new();
        entry.read_to_string(&mut control)?;
        return control
            .lines()
            .find_map(|line| line.strip_prefix("Package:"))
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| error("its control file names no package"));
    }
    Err(error("it has no control file"))
}

/// The tar member whose name starts with `prefix`, like `data.tar.xz`, decompressed.
fn member_tar(archive: &Path, prefix: &str) -> Result<Box<dyn Read>> {
    let mut file = BufReader::new(File::open(archive)?);
    let mut magic = [0u8; AR_MAGIC.len()];
    file.read_exact(&mut magic)?;

    loop {
        let mut header = [0u8; AR_HEADER_LEN];
        if read_up_to(&mut file, &mut header)? < AR_HEADER_LEN {
            return Err(error(&format!("it has no {prefix} member")));
        }
        if &header[58..] != b"`\n" {
            return Err(error("a member header is malformed"));
        }
        // GNU `ar` ends a name with `/`, and BSD `ar` pads it with spaces.
        let name = String::from_utf8_lossy(&header[..16]);
        let name = name.trim_end().trim_end_matches('/');
        let size: u64 = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|digits| digits.trim().parse().ok())
            .ok_or_else(|| error("a member size is malformed"))?;

        if name.starts_with(prefix) {
            let mut body = file.take(size);
            let head = read_head(&mut body)?;
            let kind = sniff(&head);
            let stream = Cursor::new(head).chain(body);
            return match kind {
                Some(ArchiveKind::Tar) => Ok(Box::new(stream)),
                Some(ArchiveKind::Compressed(compression)) => {
                    Ok(Box::new(compression.decoder(stream)?))
                }
                _ => Err(error(&format!(
                    "its {name} is in a format vendor cannot read"
                ))),
            };
        }
        // Members start on an even offset.
        let skip = size + size % 2;
        let skip = i64::try_from(skip).map_err(|_| error("a member size is malformed"))?;
        file.seek_relative(skip)?;
    }
}

fn error(reason: &str) -> VendorError {
    VendorError::Http(format!("cannot read the Debian package: {reason}"))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::super::{ArchiveKind, extract, extract_members, members, sniff};

    /// One `ar` member: a 60-byte header, then the data padded to an even length.
    fn ar_member(out: &mut Vec<u8>, name: &str, data: &[u8]) {
        out.extend_from_slice(format!("{name:<16}").as_bytes());
        out.extend_from_slice(format!("{:<12}{:<6}{:<6}{:<8}", 0, 0, 0, 100_644).as_bytes());
        out.extend_from_slice(format!("{:<10}", data.len()).as_bytes());
        out.extend_from_slice(b"`\n");
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }

    /// A tar of `./usr/bin/tool` ("hi") and `/usr/share/doc/tool/copyright` ("odd"), with
    /// folders, a symlink and a hard link, as packages lay them out.
    fn data_tar() -> Vec<u8> {
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            for folder in ["./", "./usr/", "./usr/bin/"] {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, folder, &[][..]).unwrap();
            }
            for (name, content, mode) in [
                ("./usr/bin/tool", &b"hi"[..], 0o755),
                // nfpm writes names from the root.
                ("/usr/share/doc/tool/copyright", &b"odd"[..], 0o644),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(mode);
                // Written by hand, since the builder refuses a name from the root.
                header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
                header.set_cksum();
                builder.append(&header, content).unwrap();
            }
            for (name, kind) in [
                ("./usr/bin/tool-link", tar::EntryType::Symlink),
                ("./usr/bin/tool-hard", tar::EntryType::Link),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_mode(0o777);
                header.set_link_name("tool").unwrap();
                header.set_cksum();
                builder.append_data(&mut header, name, &[][..]).unwrap();
            }
            builder.finish().unwrap();
        }
        tarred
    }

    /// A package whose `data.tar` is `data` under `data_name`. `slash` picks GNU `ar` names,
    /// which end in `/`, over BSD ones.
    fn deb(data_name: &str, data: &[u8], slash: bool) -> Vec<u8> {
        let name = |plain: &str| {
            if slash {
                format!("{plain}/")
            } else {
                plain.to_owned()
            }
        };
        let mut control = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        control
            .write_all(&control_tar(
                b"Package: tool
Version: 1.0
",
            ))
            .unwrap();
        let control = control.finish().unwrap();

        let mut out = b"!<arch>\n".to_vec();
        ar_member(&mut out, &name("debian-binary"), b"2.0\n");
        ar_member(&mut out, &name("control.tar.gz"), &control);
        ar_member(&mut out, &name(data_name), data);
        out
    }

    /// A tar of `./control` holding `fields`.
    fn control_tar(fields: &[u8]) -> Vec<u8> {
        let mut tarred = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tarred);
            let mut header = tar::Header::new_gnu();
            header.set_size(fields.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "./control", fields)
                .unwrap();
            builder.finish().unwrap();
        }
        tarred
    }

    #[test]
    fn a_package_names_itself_in_its_control_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.deb");
        std::fs::write(&path, deb("data.tar", &data_tar(), true)).unwrap();
        assert_eq!(super::package_name(&path).unwrap(), "tool");
    }

    fn compressed(suffix: &str, input: &[u8]) -> Vec<u8> {
        match suffix {
            "gz" => {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(input).unwrap();
                encoder.finish().unwrap()
            }
            "xz" => {
                let mut out = Vec::new();
                let mut writer =
                    lzma_rust2::XzWriter::new(&mut out, lzma_rust2::XzOptions::with_preset(1))
                        .unwrap();
                writer.write_all(input).unwrap();
                writer.finish().unwrap();
                out
            }
            "zst" => zstd::stream::encode_all(input, 1).unwrap(),
            "bz2" => {
                let mut encoder =
                    bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
                encoder.write_all(input).unwrap();
                encoder.finish().unwrap()
            }
            "" => input.to_vec(),
            other => panic!("no encoder for {other}"),
        }
    }

    #[test]
    fn packages_extract_list_and_select_with_every_data_compression() {
        let dir = tempfile::tempdir().unwrap();
        for (suffix, slash) in [
            ("gz", true),
            ("xz", false),
            ("zst", true),
            ("bz2", false),
            ("", true),
        ] {
            let data_name = if suffix.is_empty() {
                "data.tar".to_owned()
            } else {
                format!("data.tar.{suffix}")
            };
            let path = dir.path().join(format!("tool-{suffix}.deb"));
            std::fs::write(
                &path,
                deb(&data_name, &compressed(suffix, &data_tar()), slash),
            )
            .unwrap();

            assert_eq!(
                members(&path).unwrap(),
                ["usr/bin/tool", "usr/share/doc/tool/copyright"],
                "{data_name}"
            );

            let all = dir.path().join(format!("all-{suffix}"));
            extract(&path, &all).unwrap();
            assert_eq!(std::fs::read(all.join("usr/bin/tool")).unwrap(), b"hi");
            assert_eq!(
                std::fs::read(all.join("usr/share/doc/tool/copyright")).unwrap(),
                b"odd"
            );

            let picked = dir.path().join(format!("picked-{suffix}"));
            extract_members(&path, &picked, &["usr/bin/tool".to_owned()]).unwrap();
            assert_eq!(std::fs::read(picked.join("usr/bin/tool")).unwrap(), b"hi");
            assert!(!picked.join("usr/share").exists(), "{data_name}");
            assert!(!all.join("usr/bin/tool-link").exists(), "{data_name}");
            assert!(!all.join("usr/bin/tool-hard").exists(), "{data_name}");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(picked.join("usr/bin/tool"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o111, 0o111, "{data_name}");
            }
        }
    }

    #[test]
    fn only_an_ar_archive_that_opens_with_debian_binary_is_a_package() {
        let package = deb("data.tar.gz", &compressed("gz", &data_tar()), true);
        assert_eq!(sniff(&package), Some(ArchiveKind::Deb));

        // A static library is an `ar` archive of object files.
        let mut library = b"!<arch>\n".to_vec();
        ar_member(&mut library, "tool.o/", b"\x7fELF");
        assert_eq!(sniff(&library), None);
    }

    #[test]
    fn a_package_without_data_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut package = b"!<arch>\n".to_vec();
        ar_member(&mut package, "debian-binary", b"2.0\n");
        let path = dir.path().join("empty.deb");
        std::fs::write(&path, package).unwrap();

        let error = members(&path).unwrap_err().to_string();
        assert_eq!(
            error,
            "cannot read the Debian package: it has no data.tar member"
        );
    }
}
