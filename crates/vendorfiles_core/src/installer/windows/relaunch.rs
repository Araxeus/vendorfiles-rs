//! Closing and restarting programs during installation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{folded, shell};
use crate::error::{Result, VendorError};

/// A process running from a program's install folder.
pub(super) struct Running {
    pid: u32,
    parent: u32,
    image: PathBuf,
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
            let resolved = std::fs::canonicalize(&image).unwrap_or_else(|_| image.clone());
            lower(&resolved)
                .starts_with(&folder)
                .then_some(Running { pid, parent, image })
        })
        .collect()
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
    let pids: Vec<u32> = running.iter().map(|process| process.pid).collect();
    shell::close(&pids).map_err(|error| failed(error.to_string()))?;
    let started = Instant::now();
    while shell::processes().iter().any(|(pid, _)| pids.contains(pid)) {
        if started.elapsed() > CLOSE_LIMIT {
            return Err(failed("it is still running".to_owned()));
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
        if !started.insert(process.image.clone()) {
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
