//! `sync`, `update` and `outdated` - all three are one traversal with different flags.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::error::{Result, VendorError};
use crate::model::Dependency;
use crate::ops::clear::clear_previous;
use crate::ops::fetch::download;
use crate::ops::install::Prepared;
use crate::ops::{InstallOptions, Mode, Session};
use crate::progress;
use crate::ui;

/// How many dependencies may be downloading at once.
///
/// Enough to hide latency on a large config, low enough that GitHub does not see a burst of
/// requests from one client.
const MAX_CONCURRENT_DOWNLOADS: usize = 8;

/// How a traversal of every configured dependency should behave.
#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    /// Look for newer versions instead of honouring the configured one.
    pub should_update: bool,
    /// Reinstall everything regardless of the lockfile.
    pub force: bool,
    /// What to do with each stale dependency.
    pub mode: Mode,
    /// The config keys to walk, in any order. Empty walks every dependency.
    pub only: Vec<String>,
}

/// A dependency queued for installation, with the decision about whether to look for a
/// newer version already made.
#[derive(Debug)]
struct Plan {
    dependency: Dependency,
    options: InstallOptions,
    progress: Arc<progress::Dependency>,
}

type DownloadTask = JoinHandle<Result<Prepared>>;

/// What [`Session::run_plans`] did.
struct Ran {
    /// Whether any dependency was stale.
    stale: bool,
    /// The version each commit moved to, in config order.
    versions: Vec<Option<String>>,
}

impl Session {
    /// Walks every dependency, installing or reporting as configured.
    ///
    /// Three passes, arranged so the slow parts overlap and the visible parts do not:
    ///
    /// 1. **Resolve** every target version concurrently. One API round trip per dependency,
    ///    and the cost that dominates `update` and `outdated` on a large config.
    /// 2. **Download** each dependency on its own task, up to
    ///    [`MAX_CONCURRENT_DOWNLOADS`] at a time, collecting the log lines instead of
    ///    printing them. Before the first one starts, what the previous installs left behind
    ///    is cleared for every dependency, since they may swap folders.
    /// 3. **Commit** in config order: update the config, write each lockfile, and settle that
    ///    dependency's line. Awaiting the tasks in order is what keeps piped output ordered
    ///    while later dependencies are still downloading.
    ///
    /// Then, unless only reporting, lock entries the config no longer lists are dropped. Their
    /// files stay on disk.
    ///
    /// Errors from an earlier pass are held until the ordered pass reaches them, so the first
    /// failure reported is always the first failure in the file. When one is reached, the
    /// remaining downloads are cancelled.
    ///
    /// # Errors
    ///
    /// Returns the first error any dependency produces; earlier dependencies keep their effects.
    pub async fn sync(&mut self, options: SyncOptions) -> Result<()> {
        let _config = if options.mode == Mode::Outdated {
            None
        } else {
            self.lock_mutation().await?
        };
        self.progress.begin(if options.only.is_empty() {
            self.workspace.dependencies.len()
        } else {
            options.only.len()
        });
        let plans = self.plan(&options).inspect_err(|_| self.progress.end())?;
        if plans.is_empty() {
            self.progress.end();
            ui::info(self.workspace.no_dependencies_notice());
            return Ok(());
        }

        let locked = plans.iter().filter(|plan| plan.dependency.locked).count();
        let _files = if options.mode == Mode::Install {
            self.workspace
                .lock_folders(
                    plans
                        .iter()
                        .flat_map(|p| self.install_folders(&p.dependency)),
                )
                .await
                .inspect_err(|_| self.progress.end())?
        } else {
            Vec::new()
        };

        // Closed before any error leaves, so the outcome rows print above it.
        let outcome = self
            .run_plans(plans, options.mode, false)
            .await
            .map(|ran| ran.stale);
        self.progress.end();
        let outcome = match outcome {
            // Pruning is a whole-config pass, so a named sync leaves it to a full one.
            Ok(stale) if options.mode == Mode::Install && options.only.is_empty() => {
                self.prune_lockfiles().await.map(|()| stale)
            }
            other => other,
        };
        if outcome.as_ref().is_ok_and(|stale| !stale) {
            ui::info(nothing_changed(&options, locked));
        }
        outcome.map(|_| ())
    }

    /// Runs the three passes over `plans`, in `mode`.
    ///
    /// A dependency already current settles quietly, unless `every` asks for its row too.
    async fn run_plans(&mut self, plans: Vec<Plan>, mode: Mode, every: bool) -> Result<Ran> {
        let versions = futures_util::future::join_all(
            plans
                .iter()
                .map(|plan| self.decide_version(&plan.dependency, &plan.options)),
        )
        .await;
        self.progress.summary(if mode == Mode::Install {
            "installing"
        } else {
            "checking for updates"
        });

        let mut prepared = Vec::with_capacity(plans.len());
        for (mut plan, version) in plans.into_iter().zip(versions) {
            let version = version.inspect_err(|error| plan.progress.failed(&error.brief()))?;
            self.attach_values(&mut plan.dependency, &version)
                .await
                .inspect_err(|error| plan.progress.failed(&error.brief()))?;
            prepared.push(
                self.prepare(plan.dependency, plan.options, version, plan.progress)
                    .await,
            );
        }

        // Now that staleness is known, reserve exactly the rows the downloads can use: a
        // project already up to date - or `outdated`, which never downloads - gets none, and
        // the height is settled before the first byte moves.
        let working = prepared.iter().filter(|item| item.has_work()).count();
        let stale = prepared.iter().any(|item| item.needs_update);
        self.progress
            .reserve_rows(MAX_CONCURRENT_DOWNLOADS.min(working));

        // Expanding may download an archive, so it shares the download limit.
        futures_util::StreamExt::for_each_concurrent(
            futures_util::stream::iter(prepared.iter_mut()),
            MAX_CONCURRENT_DOWNLOADS,
            |item| self.expand(item),
        )
        .await;
        // Every check passes before anything is cleared, so no dependency's mistake leaves
        // another half-removed.
        // Every dependency's need for trust is gathered first, so the user is asked once.
        let mut untrusted: Option<Box<crate::trust::TrustRequest>> = None;
        for item in &mut prepared {
            match (item.preflight().await, &mut untrusted) {
                (Err(VendorError::Untrusted(others)), Some(all)) => all.needs.extend(others.needs),
                (Err(VendorError::Untrusted(first)), None) => untrusted = Some(first),
                (checked, _) => checked?,
            }
        }
        if let Some(request) = untrusted {
            return Err(VendorError::Untrusted(request));
        }
        // A dependency whose folders and lockfile no other one touches clears on its own task,
        // just before its download, so another's failure never leaves it deleted. The rest clear
        // here, before any download, since one may write where another clears.
        let alone = isolated(&prepared);
        for (item, alone) in prepared.iter_mut().zip(&alone) {
            if !alone {
                clear_previous(item).await?;
            }
        }

        let mut tasks = self.spawn_downloads(prepared, &alone);
        let committed = self.commit_in_order(&mut tasks, every).await;
        if committed.is_err() {
            cancel(&tasks);
        }
        committed.map(|versions| Ran { stale, versions })
    }

    /// Awaits each download in config order and commits it, stopping at the first error.
    /// Returns the version each commit moved to.
    ///
    /// Tasks not yet reached stay in `tasks`, so the caller can cancel them.
    async fn commit_in_order(
        &mut self,
        tasks: &mut VecDeque<DownloadTask>,
        every: bool,
    ) -> Result<Vec<Option<String>>> {
        let mut versions = Vec::with_capacity(tasks.len());
        while let Some(task) = tasks.pop_front() {
            let prepared = crate::joined(task.await)??;

            // A traversal reports only what it affects. `vendor list` shows the rest.
            if !prepared.needs_update && !every {
                prepared.progress.finish_quietly();
                versions.push(None);
                continue;
            }

            versions.push(self.commit(prepared).await?);
        }
        Ok(versions)
    }

    /// Validates every dependency `options` selects and resolves it, in config order, with the
    /// options a traversal under `options` gives it.
    ///
    /// # Errors
    ///
    /// Returns the first invalid entry's error.
    pub(crate) fn plans(&self, options: &SyncOptions) -> Result<Vec<(Dependency, InstallOptions)>> {
        let mut plans = Vec::with_capacity(self.workspace.dependencies.len());
        let selected = self
            .workspace
            .dependencies
            .iter()
            .filter(|(name, _)| options.only.is_empty() || options.only.contains(name));
        for (name, raw) in selected {
            let dependency = raw.validate_and_resolve(name)?;
            let install = InstallOptions {
                should_update: !dependency.locked && options.should_update,
                force: options.force,
                new_version: None,
                mode: options.mode,
            };
            plans.push((dependency, install));
        }
        Ok(plans)
    }

    /// [`plans`](Self::plans), each with its row.
    fn plan(&self, options: &SyncOptions) -> Result<Vec<Plan>> {
        Ok(self
            .plans(options)?
            .into_iter()
            .map(|(dependency, options)| self.queue(dependency, options))
            .collect())
    }

    /// `dependency` queued under `options`, with its row.
    fn queue(&self, dependency: Dependency, options: InstallOptions) -> Plan {
        let progress = self
            .progress
            .dependency(&dependency.name)
            .linked_to(&dependency.link());
        Plan {
            dependency,
            options,
            progress: Arc::new(progress),
        }
    }

    /// Installs (or refreshes) a single dependency.
    ///
    /// Returns the version installed when `should_update` is set, and `None` otherwise or when
    /// nothing was done.
    ///
    /// # Errors
    ///
    /// Returns whichever [`VendorError`] the version lookup, the downloads, the archive
    /// extraction or the config/lockfile write produced.
    pub async fn install(
        &mut self,
        dependency: Dependency,
        options: InstallOptions,
    ) -> Result<Option<String>> {
        let _held = match options.mode {
            Mode::Outdated => None,
            _ => self.lock_mutation().await?,
        };
        let _files = if options.mode == Mode::Install {
            self.workspace
                .lock_folders(self.install_folders(&dependency))
                .await?
        } else {
            Vec::new()
        };
        self.progress.begin(1);
        let mode = options.mode;
        let plan = self.queue(dependency, options);
        plan.progress.status("resolving version");
        let outcome = self.run_plans(vec![plan], mode, true).await;
        // Closed here rather than left to `Reporter`'s `Drop`, which drains the held lines only
        // once the session goes - by which point `main` has printed `ERROR:` and the outcome row
        // would land underneath the error it belongs above.
        self.progress.end();
        outcome.map(|ran| ran.versions.into_iter().flatten().next())
    }

    /// Starts one download task per dependency, bounded by a shared permit pool.
    ///
    /// A dependency marked in `clear` clears what its last install left first.
    fn spawn_downloads(&self, prepared: Vec<Prepared>, clear: &[bool]) -> VecDeque<DownloadTask> {
        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS));
        prepared
            .into_iter()
            .zip(clear.iter().copied())
            .map(|(mut item, clear)| {
                let github = Arc::clone(&self.github);
                let permits = Arc::clone(&permits);
                tokio::spawn(async move {
                    // A closed semaphore is impossible here; treat it as "no limit" anyway.
                    let _permit = permits.acquire().await.ok();
                    if clear {
                        clear_previous(&mut item).await?;
                    }
                    download(github, item).await
                })
            })
            .collect()
    }
}

/// For each dependency, whether it installs without touching another's folders or lockfile.
///
/// Its folders are where it goes now and where its last install went. Two overlap when one
/// holds the other.
fn isolated(prepared: &[Prepared]) -> Vec<bool> {
    let places: Vec<_> = prepared
        .iter()
        .map(|item| {
            item.has_work()
                .then(|| (item.folders(), item.lockfile_path.as_path()))
        })
        .collect();
    let apart = |a: &[PathBuf], b: &[PathBuf]| {
        a.iter()
            .all(|a| b.iter().all(|b| !a.starts_with(b) && !b.starts_with(a)))
    };
    places
        .iter()
        .enumerate()
        .map(|(index, mine)| {
            let Some((folders, lockfile)) = mine else {
                return false;
            };
            places
                .iter()
                .enumerate()
                .filter(|(other, _)| *other != index)
                .filter_map(|(_, place)| place.as_ref())
                .all(|(others, other_lockfile)| {
                    other_lockfile != lockfile && apart(folders, others)
                })
        })
        .collect()
}

/// What a traversal says when no dependency was stale.
///
/// `sync` compares files against the config and never looks for newer versions, so it cannot
/// claim anything is up to date. `update` and `outdated` skip locked dependencies, so they count
/// them.
fn nothing_changed(options: &SyncOptions, locked: usize) -> String {
    match (options.should_update, locked) {
        (false, _) => "Already in sync".to_owned(),
        (true, 0) => "Everything is up to date".to_owned(),
        (true, locked) => format!("Everything is up to date ({locked} locked)"),
    }
}

/// Cancels download work that will never be committed.
fn cancel(tasks: &VecDeque<DownloadTask>) {
    for task in tasks {
        task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::{SyncOptions, nothing_changed};

    #[test]
    fn only_a_version_check_counts_locked_dependencies() {
        let sync = SyncOptions::default();
        let update = SyncOptions {
            should_update: true,
            ..SyncOptions::default()
        };
        assert_eq!(nothing_changed(&sync, 2), "Already in sync");
        assert_eq!(nothing_changed(&update, 0), "Everything is up to date");
        assert_eq!(
            nothing_changed(&update, 2),
            "Everything is up to date (2 locked)"
        );
    }
}
