use super::compress::Compression;
use super::sniff::TAR_MAGIC_OFFSET;
use super::zip::crx_payload_offset;
use super::{ArchiveKind, extract, sniff};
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
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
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
    super::select::copy_capped(&mut &b"abc"[..], &mut sink, &mut written, 5).unwrap();
    let error =
        super::select::copy_capped(&mut &b"abc"[..], &mut sink, &mut written, 5).unwrap_err();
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
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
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
        let mut encoder = flate2::write::GzEncoder::new(&mut whole, flate2::Compression::fast());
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
            let files: [(&str, &[u8]); 3] = [("a.txt", b"a"), ("dir/b.txt", b"b"), ("c.txt", b"c")];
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
            let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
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
    pub const TOOL: &[u8] = include_bytes!("../../tests/fixtures/rar/tool.rar");
    pub const TOOL_SOLID: &[u8] = include_bytes!("../../tests/fixtures/rar/tool_solid.rar");
    pub const RAR4: &[u8] = include_bytes!("../../tests/fixtures/rar/rar4.rar");
    /// 4 KiB of random bytes, stored uncompressed as `blob.bin`.
    pub const BLOB: &[u8] = include_bytes!("../../tests/fixtures/rar/blob.rar");
    /// `pkg/a.bin`, and `pkg/b.bin` stored as a reference to it (`rar -oi`). Both hold the
    /// same 2 KiB.
    pub const REFERENCE: &[u8] = include_bytes!("../../tests/fixtures/rar/reference.rar");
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
