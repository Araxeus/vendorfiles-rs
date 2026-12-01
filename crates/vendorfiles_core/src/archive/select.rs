//! Choosing which members to write, and writing them safely inside the destination.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::fsx::join_normalized;

/// The members an extraction was asked for, tracked by where each one lands under `dest`.
///
/// Names are compared as *paths*, resolved the way installation resolves them, so `./bin/tool`
/// and `bin/tool` are the same member - a raw string comparison would miss one of them.
pub(super) struct Selection {
    pending: HashSet<PathBuf>,
    /// The pending members the archive holds, as themselves or as a folder of entries.
    seen: HashSet<PathBuf>,
}

impl Selection {
    pub(super) fn new(dest: &Path, wanted: &[String]) -> Self {
        Self {
            pending: wanted
                .iter()
                .map(|name| join_normalized(dest, &[name]))
                .collect(),
            seen: HashSet::new(),
        }
    }

    /// Records that the archive holds an entry called `name`.
    pub(super) fn see(&mut self, dest: &Path, name: &str) {
        let path = join_normalized(dest, &[name]);
        for ancestor in path.ancestors() {
            if self.pending.contains(ancestor) {
                self.seen.insert(ancestor.to_path_buf());
            }
        }
    }

    /// Whether the archive holds a wanted member this pass did not write out.
    pub(super) fn skipped_any(&self) -> bool {
        self.pending.iter().any(|path| self.seen.contains(path))
    }

    /// Where `name` would land, if it is a member still being looked for.
    pub(super) fn target(&self, dest: &Path, name: &str) -> Option<PathBuf> {
        let path = join_normalized(dest, &[name]);
        self.pending.contains(&path).then_some(path)
    }

    /// Records that `path` has been written out.
    pub(super) fn claim(&mut self, path: &Path) {
        self.pending.remove(path);
    }

    /// Whether every member asked for has been written out.
    pub(super) fn satisfied(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Where an entry called `name` is written, if anywhere: inside `dest` for a full pass, or where
/// a member `selection` still wants lands.
pub(super) fn member_out(
    selection: Option<&mut Selection>,
    dest: &Path,
    name: &str,
) -> Option<PathBuf> {
    let relative = selection.map_or(Some(()), |wanted| {
        wanted.see(dest, name);
        wanted.target(dest, name).map(|_| ())
    });
    relative
        .and_then(|()| enclosed(name))
        .map(|relative| dest.join(relative))
}

/// The most an archive may unpack to, all its members together.
pub(super) const OUTPUT_LIMIT: u64 = 8 << 30;

/// Writes one regular file to `out` and returns its length, counting it into `written` too.
///
/// The folder it lands in is created first and must resolve inside `dest`, so nothing is written
/// through a link that leads out. On Unix the file gets `mode`'s permission bits, never setuid,
/// setgid or sticky. Without a mode, a native binary or a script is made executable.
pub(super) fn write_member(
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
pub(super) fn copy_capped(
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
pub(super) fn count_output(written: &mut u64, more: u64, limit: u64) -> std::io::Result<()> {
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
pub(super) fn set_mode(out: &Path, mode: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mode = if let Some(mode) = mode {
        mode & 0o777
    } else {
        let mut head = [0u8; 4];
        let read = super::sniff::read_up_to(&mut File::open(out)?, &mut head)?;
        if !crate::fsx::looks_executable(&head[..read]) {
            return Ok(());
        }
        std::fs::metadata(out)?.permissions().mode() & 0o777 | 0o111
    };
    std::fs::set_permissions(out, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the unix signature, which can fail"
)]
pub(super) const fn set_mode(_: &Path, _: Option<u32>) -> std::io::Result<()> {
    Ok(())
}

/// Makes a symlink at `out` pointing at `target`, in a folder inside `dest`.
#[cfg(unix)]
pub(super) fn write_link(dest: &Path, out: &Path, target: &Path) -> std::io::Result<()> {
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
pub(super) const fn write_link(_: &Path, _: &Path, _: &Path) -> std::io::Result<()> {
    Ok(())
}

/// `name` as a relative path that stays inside the folder it is joined to, or `None`.
///
/// `/` is the only separator. A `\` is refused on every platform, since Windows reads it as a
/// separator, and every part must be one plain path component there too.
///
/// On Windows a device name like `CON` or `aux.txt` is refused, and so is a part ending in a dot
/// or a space, which Windows strips, so that `a.` and `a` would collide.
pub(super) fn enclosed(name: &str) -> Option<PathBuf> {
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

/// The Unix file-type bits of a mode, and the type among them that marks a symlink.
pub(super) const S_IFMT: u32 = 0o170_000;

pub(super) const S_IFLNK: u32 = 0o120_000;
