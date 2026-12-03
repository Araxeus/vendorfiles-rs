#![doc = include_str!("../README.md")]

#[cfg(all(windows, feature = "launcher"))]
pub mod launcher;

use std::path::Path;

/// The shim for console programs.
pub const CONSOLE: &[u8] = include_bytes!("../prebuilt/winshim-console.exe");

/// The shim for programs that open windows. Starting it opens no console.
pub const GUI: &[u8] = include_bytes!("../prebuilt/winshim-gui.exe");

/// The extension of the file naming a shim's target.
pub const TARGET_EXTENSION: &str = "shim";

/// The extensions of the files a shim can run.
pub const RUNS: [&str; 5] = ["exe", "com", "cmd", "bat", "ps1"];

/// Every message a shim prints starts with this, which is also how [`is_shim`] knows one.
pub const MARKER: &str = "winshim: ";

/// What a `.shim` file holds for `target`: the path with Windows separators, and a line break.
#[must_use]
pub fn target_file(target: &str) -> String {
    format!("{}\r\n", target.replace('/', "\\"))
}

const TRAILER: &[u8] = b"winshim-target-v1";

/// Appends a UTF-8 target path to a launcher, after the PE image.
#[must_use]
pub fn with_target(launcher: &[u8], target: &str) -> Vec<u8> {
    let mut exe = launcher.to_vec();
    exe.extend_from_slice(target.as_bytes());
    exe.extend_from_slice(&(target.len() as u64).to_le_bytes());
    exe.extend_from_slice(TRAILER);
    exe
}

/// Reads the target stored by [`with_target`], if present.
#[must_use]
pub fn embedded_target(bytes: &[u8]) -> Option<&str> {
    let payload = bytes.strip_suffix(TRAILER)?;
    let (image, len) = payload.split_at_checked(payload.len().checked_sub(8)?)?;
    let len = usize::try_from(u64::from_le_bytes(len.try_into().ok()?)).ok()?;
    std::str::from_utf8(image.get(image.len().checked_sub(len)?..)?).ok()
}

/// Whether a shim can run `path`, by its extension.
#[must_use]
pub fn runs(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| RUNS.iter().any(|runs| extension.eq_ignore_ascii_case(runs)))
}

/// Whether `bytes` are a shim, from this version of the crate or any other.
#[must_use]
pub fn is_shim(bytes: &[u8]) -> bool {
    let marker = MARKER.as_bytes();
    bytes.starts_with(b"MZ") && bytes.windows(marker.len()).any(|window| window == marker)
}

/// The shim for the program whose file starts with `head`: [`GUI`] for one that opens windows,
/// and [`CONSOLE`] for anything else, scripts included. The first 4 KB is plenty.
#[must_use]
pub fn shim_for(head: &[u8]) -> &'static [u8] {
    if opens_windows(head) { GUI } else { CONSOLE }
}

/// Whether the Windows executable starting with `head` opens windows rather than a console.
#[must_use]
pub fn opens_windows(head: &[u8]) -> bool {
    let read = |offset: usize, len: usize| head.get(offset..offset.checked_add(len)?);
    let header = read(0x3c, 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_le_bytes)
        .and_then(|offset| usize::try_from(offset).ok());
    // The subsystem sits 68 bytes into the optional header, after the signature and file header.
    let subsystem = header.and_then(|pe| {
        (read(pe, 4)? == b"PE\0\0").then_some(())?;
        read(pe.checked_add(24 + 68)?, 2)
    });
    head.starts_with(b"MZ") && subsystem == Some(&[2, 0])
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn the_prebuilt_shims_are_recognized_and_pick_their_subsystem() {
        assert!(super::is_shim(super::CONSOLE) && super::is_shim(super::GUI));
        assert!(!super::opens_windows(super::CONSOLE));
        assert!(super::opens_windows(super::GUI));
        assert_eq!(super::shim_for(super::GUI), super::GUI);
        assert_eq!(super::shim_for(b"@echo off"), super::CONSOLE);
        assert!(!super::is_shim(b"MZ another program"));
    }

    #[test]
    fn a_target_file_names_its_target_with_windows_separators() {
        assert_eq!(super::target_file("go/bin/go.exe"), "go\\bin\\go.exe\r\n");
        assert!(super::runs(Path::new("npm.CMD")));
        assert!(!super::runs(Path::new("npm")));
    }
}
