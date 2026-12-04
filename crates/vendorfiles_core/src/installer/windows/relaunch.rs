//! Closing and restarting programs during installation.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::FILETIME;

use super::{folded, shell};
use crate::error::{Result, VendorError};

/// A process running from a program's install folder.
pub(super) struct Running {
    pid: u32,
    parent: u32,
    image: PathBuf,
    created: FILETIME,
}

/// Every process, other than this one, that runs from inside `folder`.
pub(super) fn running_from(folder: &Path) -> Vec<Running> {
    let lower = folded;
    let folder = lower(&std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned()));
    let own = std::process::id();
    shell::processes()
        .into_iter()
        .filter(|&(pid, _)| pid != own)
        .filter_map(|(pid, parent)| {
            let image = shell::image_path(pid)?;
            let created = shell::start_time(pid)?;
            let resolved = std::fs::canonicalize(&image).unwrap_or_else(|_| image.clone());
            lower(&resolved).starts_with(&folder).then_some(Running {
                pid,
                parent,
                image,
                created,
            })
        })
        .collect()
}

impl Running {
    fn alive(&self) -> bool {
        shell::start_time(self.pid).is_some_and(|time| {
            time.dwLowDateTime == self.created.dwLowDateTime
                && time.dwHighDateTime == self.created.dwHighDateTime
        })
    }
}

fn describe(running: &[Running]) -> String {
    running
        .iter()
        .filter(|p| p.alive())
        .map(|p| format!("{} (PID {})", p.image.display(), p.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Recheck short-lived helpers and protect the shell that launched vendor.
pub(super) fn check(name: &str, running: &mut Vec<Running>, relaunch: bool) -> Result<()> {
    if running.is_empty() {
        return Ok(());
    }
    std::thread::sleep(Duration::from_millis(300));
    running.retain(Running::alive);
    if running.is_empty() {
        return Ok(());
    }
    let parents: HashMap<_, _> = shell::processes().into_iter().collect();
    let mut ancestors = HashSet::new();
    let mut pid = std::process::id();
    while let Some(&parent) = parents.get(&pid) {
        if !ancestors.insert(parent) {
            break;
        }
        pid = parent;
    }
    if running.iter().any(|p| ancestors.contains(&p.pid)) {
        return Err(VendorError::InstallerError {
            name: name.to_owned(),
            message: format!(
                "the invoking shell uses {}. Run vendor from a shell outside the install folder",
                describe(running)
            ),
        });
    }
    if !relaunch {
        return Err(VendorError::InstallerBlocked {
            name: name.to_owned(),
            program: describe(running),
        });
    }
    Ok(())
}

/// How long a program gets to quit before the install gives up on it.
const CLOSE_LIMIT: Duration = Duration::from_secs(30);

/// Closes the running processes and waits until every one has exited.
pub(super) fn close(name: &str, program: &str, running: &[Running]) -> Result<()> {
    if running.is_empty() {
        return Ok(());
    }
    let failed = |reason: String| VendorError::InstallerError {
        name: name.to_owned(),
        message: format!("could not close {program}: {reason}"),
    };
    let processes = running
        .iter()
        .map(|p| (p.pid, p.created))
        .collect::<Vec<_>>();
    if let Err(error) = shell::close(&processes) {
        let remaining = describe(running);
        if !remaining.is_empty() {
            return Err(failed(format!("{error}. Still running: {remaining}")));
        }
    }
    let started = Instant::now();
    while running.iter().any(Running::alive) {
        if started.elapsed() > CLOSE_LIMIT {
            return Err(failed(describe(running)));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(())
}

/// Starts again the programs [`close`] closed. Child processes are left for their parent to start.
pub(super) fn reopen(running: &[Running]) {
    let pids: HashSet<u32> = running.iter().map(|process| process.pid).collect();
    let mut started = HashSet::new();
    for process in running
        .iter()
        .filter(|process| !pids.contains(&process.parent))
    {
        // Only windowed applications can be reopened meaningfully without their arguments.
        let mut header = [0u8; 4096];
        if process.alive()
            || !std::fs::File::open(&process.image)
                .and_then(|mut file| file.read(&mut header))
                .is_ok_and(|len| winshim::opens_windows(&header[..len]))
            || !started.insert(process.image.clone())
        {
            continue;
        }
        if let Err(error) = shell::start(&process.image) {
            crate::ui::warning(format!(
                "Could not start {} again: {error}",
                process.image.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Running, check, shell};

    #[test]
    fn a_reused_pid_does_not_block_or_close_its_new_process() {
        let own = std::process::id();
        let mut created = shell::start_time(own).unwrap();
        created.dwLowDateTime ^= 1;
        let mut stale = vec![Running {
            pid: own,
            parent: 0,
            image: std::env::current_exe().unwrap(),
            created,
        }];
        check("git", &mut stale, false).unwrap();
        assert!(stale.is_empty());
    }

    #[test]
    fn an_invoking_process_is_protected_even_with_relaunch_enabled() {
        let own = std::process::id();
        let parent = shell::processes()
            .into_iter()
            .find(|&(pid, _)| pid == own)
            .unwrap()
            .1;
        let image = shell::image_path(parent).unwrap();
        let mut running = vec![Running {
            pid: parent,
            parent: 0,
            image: image.clone(),
            created: shell::start_time(parent).unwrap(),
        }];
        let message = check("git", &mut running, true).unwrap_err().to_string();
        assert!(message.contains("invoking shell"));
        assert!(message.contains(&format!("PID {parent}")));
        assert!(message.contains(&image.display().to_string()));
    }
}
