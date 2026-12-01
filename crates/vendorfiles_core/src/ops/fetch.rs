//! Downloading a prepared dependency's files: repository files, release assets and `url` files,
//! extracting archives as they land.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::archive;
use crate::bin_links;
use crate::error::{Result, VendorError};
use crate::fsx::{self, anchor, stream_to_file};
use crate::github::GitHubClient;
use crate::model::{
    Dependency, Fetch, FileOutput, FileSpec, Placement, Repository, Source, flatten_files,
};
use crate::ops::expand::{Fetched, Planned, download_selected};
use crate::ops::install::{Prepared, blame};
use crate::ops::place::place_members;
use crate::progress;
use crate::remote_zip;
use crate::template::{replace_version, strip_release_prefix};
use crate::ui;
use crate::url_source::{self, UrlSource};

/// The link files `bin` writes for `dependency`, relative to its folder. An installer keeps none.
/// Fetches everything a prepared dependency needs, returning it with its pending log lines.
///
/// Deliberately a free function taking an `Arc`: it borrows nothing from the session, so `sync`
/// can run one of these per dependency on its own task while committing earlier ones.
///
/// # Errors
///
/// Returns whatever the downloads, the archive extraction or the pruning of the previous
/// install produced.
pub async fn download(github: Arc<GitHubClient>, mut prepared: Prepared) -> Result<Prepared> {
    if !prepared.has_work() {
        return Ok(prepared);
    }
    if let Placement::Installer(_) = prepared.dependency.placement {
        match tempfile::Builder::new()
            .prefix("vendorfiles-installer-")
            .tempdir()
        {
            Ok(staging) => {
                prepared.progress.stage_downloads();
                prepared.staging = Some(staging);
            }
            Err(error) => return Err(blame(&prepared.progress, error.into())),
        }
    }
    if let Err(error) = fetch_all(&github, &prepared).await {
        return Err(blame(&prepared.progress, error));
    }
    // Links go last, once the files they run are in place.
    if let Placement::Files { .. } = prepared.dependency.placement {
        let dependency = &prepared.dependency;
        match bin_links::create(&dependency.name, &prepared.folder, &dependency.links()).await {
            Ok(written) => record(&prepared.progress, written.iter()),
            Err(error) => return Err(blame(&prepared.progress, error)),
        }
    }
    // Committing waits its turn behind earlier dependencies; there is nothing to animate in
    // the meantime, and the writes themselves are local and immediate.
    prepared.progress.waiting();
    Ok(prepared)
}

/// Fetches every file into the dependency folder.
///
/// Split out of [`download`] only so that a failure of any part of it is reported once, in one
/// place, against the right dependency.
async fn fetch_all(github: &GitHubClient, prepared: &Prepared) -> Result<()> {
    let folder = prepared
        .staging
        .as_ref()
        .map_or(prepared.folder.as_path(), tempfile::TempDir::path);
    tokio::fs::create_dir_all(folder)
        .await
        .map_err(|source| VendorError::WriteFile {
            path: folder.to_owned(),
            source,
        })?;

    download_all(
        github,
        &prepared.dependency,
        folder,
        &prepared.version,
        prepared.plan.as_ref(),
        &prepared.progress,
    )
    .await
}

/// Downloads every declared file.
///
/// Files download concurrently, and every file gets its own bar for as long as it is in flight.
async fn download_all(
    github: &GitHubClient,
    dependency: &Dependency,
    folder: &Path,
    version: &str,
    plan: Option<&Planned>,
    progress: &progress::Dependency,
) -> Result<()> {
    let repo = match &dependency.source {
        Source::GitHub(repo) => repo,
        Source::Url(source) => {
            return download_urls(
                github.http(),
                dependency,
                source,
                folder,
                version,
                plan,
                progress,
            )
            .await;
        }
    };
    match download_each(github, dependency, repo, folder, version, plan, progress).await {
        Ok(()) => Ok(()),
        Err(error) => Err(explain_absence(github, dependency, repo, error).await),
    }
}

/// Reports a `404` as the missing repository it may actually be.
///
/// A missing repository and a missing file are the same answer from GitHub, so telling them
/// apart takes another question, and it is only worth asking once something has already failed.
/// The error is handed back untouched unless the repository is definitively not there.
async fn explain_absence(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    error: VendorError,
) -> VendorError {
    let cause = match &error {
        VendorError::FileDownloadFailed { source, .. } => source.as_ref(),
        other => other,
    };
    if !matches!(cause, VendorError::RequestFailed { status: 404, .. }) {
        return error;
    }
    if github.repository_exists(repo).await == Some(false) {
        return VendorError::RepositoryNotFound {
            repository: dependency.repository.clone(),
        };
    }
    error
}

/// Downloads a GitHub dependency's files: repository files first, then release assets.
async fn download_each(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    folder: &Path,
    version: &str,
    plan: Option<&Planned>,
    progress: &progress::Dependency,
) -> Result<()> {
    let mut repo_files = Vec::new();
    let mut release_files = Vec::new();
    for (fetch, spec) in dependency.specs() {
        match fetch {
            Fetch::RepoFile(_) => repo_files.push(spec),
            Fetch::ReleaseAsset(_) => release_files.push(spec),
            // Selections come from `plan`, below.
            Fetch::RepoSelection(_) | Fetch::Url(_) => {}
        }
    }

    if !repo_files.is_empty() {
        progress.status(format!("downloading {} file(s)", repo_files.len()));
        let saved = futures_util::future::try_join_all(repo_files.iter().map(|spec| {
            download_repo_file(github, dependency, repo, folder, version, spec, progress)
        }))
        .await?;
        record(progress, saved.iter());
    }

    if !release_files.is_empty() {
        progress.status(format!(
            "downloading {} release asset(s)",
            release_files.len()
        ));
        let saved = futures_util::future::try_join_all(release_files.iter().map(|spec| async {
            match listed(plan, spec) {
                Some((fetched, pairs)) => fetched.place(&pairs, version, folder, progress).await,
                None => {
                    download_release_file(github, dependency, repo, folder, version, spec, progress)
                        .await
                }
            }
        }))
        .await?;
        record(progress, saved.iter().flatten());
    }

    if let Some(plan) = plan {
        let saved = download_selected(github, dependency, repo, plan, folder, progress).await?;
        record(progress, saved.iter());
    }

    Ok(())
}

/// The archive expansion already downloaded for `spec`, with the members to take from it.
fn listed<'a>(
    plan: Option<&'a Planned>,
    spec: &FileSpec,
) -> Option<(&'a Fetched, Vec<(String, String)>)> {
    let plan = plan?;
    let fetched = plan.archive(&spec.input)?;
    let pairs = plan.files.get(&spec.input)?.extraction_pairs()?;
    Some((fetched, pairs))
}

/// Notes every destination a batch produced, in declaration order.
///
/// The transfers finish in whatever order the network decides; ordering the record here is what
/// keeps piped output identical from run to run.
pub(super) fn record<'a>(
    progress: &progress::Dependency,
    saved: impl Iterator<Item = &'a PathBuf>,
) {
    for path in saved {
        progress.saved(path);
    }
}

/// Downloads one file from the repository tree at `version`.
async fn download_repo_file(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    folder: &Path,
    version: &str,
    spec: &FileSpec,
    progress: &progress::Dependency,
) -> Result<PathBuf> {
    let FileOutput::File(output) = spec.output.output() else {
        let rendered = serde_json::to_string(&(&spec.input, &spec.output))
            .unwrap_or_else(|_| spec.input.clone());
        return Err(VendorError::NonStringOutputWithoutRelease(rendered));
    };

    let response = github
        .download_file(repo, &spec.input, Some(version))
        .await
        .map_err(|source| VendorError::FileDownloadFailed {
            file: spec.input.clone(),
            repository: dependency.repository.clone(),
            version: version.to_owned(),
            source: Box::new(source),
        })?;

    let save_path = anchor(folder, output.as_str());
    save(response, &save_path, progress).await?;
    Ok(save_path)
}

/// Downloads one release asset, extracting it when the target names archive members.
async fn download_release_file(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    folder: &Path,
    version: &str,
    spec: &FileSpec,
    progress: &progress::Dependency,
) -> Result<Vec<PathBuf>> {
    let asset = strip_release_prefix(&replace_version(&spec.input, version));
    let asset = github
        .release_asset_name(repo, &asset, version, dependency.release_regex.as_deref())
        .await?;

    let pairs = match spec.output.output() {
        FileOutput::Members(pairs) => pairs,
        FileOutput::File(output) => {
            // The asset itself is the file, so all of it is wanted.
            let (response, digest) = fetch_asset(github, dependency, repo, &asset, version).await?;
            let save_path = anchor(folder, replace_version(&output, version).as_str());
            save(response, &save_path, progress).await?;
            if let Some(digest) = &digest
                && let Err(error) = url_source::verify(&save_path, digest, &asset).await
            {
                let _ = tokio::fs::remove_file(&save_path).await;
                return Err(error);
            }
            return Ok(vec![save_path]);
        }
    };

    // Only the declared members come out. An asset that ships every platform's binary, or a
    // manual nobody asked for, costs neither the disk to unpack it nor - for a tar stream - the
    // CPU to decompress past the last file wanted.
    let wanted: Vec<String> = pairs
        .iter()
        .map(|(from, _)| replace_version(from, version))
        .collect();

    let temp = tempfile::Builder::new()
        .prefix("vendorfiles-")
        .tempdir()
        .map_err(VendorError::from)?;
    let extracted = temp.path().join("extracted");

    if !read_remotely(
        github, dependency, repo, &asset, version, &wanted, &extracted, progress,
    )
    .await
    {
        download_and_extract(
            github,
            dependency,
            repo,
            &asset,
            version,
            &wanted,
            temp.path(),
            progress,
        )
        .await?;
    }

    place_members(&extracted, &pairs, version, folder).await
}

/// Streams a response to `path` with its own bar.
pub(super) async fn save(
    response: reqwest::Response,
    path: &Path,
    progress: &progress::Dependency,
) -> Result<()> {
    let transfer = progress.transfer(response.content_length());
    stream_to_file(response, path, Some(&transfer)).await
}

/// Downloads every file of a `url` dependency, all at once.
///
/// The GitHub token is never involved: `http` is the plain client.
async fn download_urls(
    http: &reqwest::Client,
    dependency: &Dependency,
    source: &UrlSource,
    folder: &Path,
    version: &str,
    plan: Option<&Planned>,
    progress: &progress::Dependency,
) -> Result<()> {
    let specs = flatten_files(&dependency.files);
    for spec in &specs {
        let url = source.download_url(&spec.input, version);
        let verified = source.checksum().is_some() && source.is_url_download(&spec.input, version);
        if !verified && url.to_ascii_lowercase().starts_with("http://") {
            ui::warning(format!(
                "{url} is plain http with no published checksum, so nothing checks what it serves"
            ));
        }
    }
    progress.status(format!("downloading {} file(s)", specs.len()));
    let saved = futures_util::future::try_join_all(specs.iter().map(|spec| async {
        match listed(plan, spec) {
            Some((fetched, pairs)) => fetched.place(&pairs, version, folder, progress).await,
            None => {
                download_url_file(http, dependency, source, folder, version, spec, progress).await
            }
        }
    }))
    .await?;
    record(progress, saved.iter().flatten());
    Ok(())
}

/// Downloads one file of a `url` dependency, extracting it when the target names archive
/// members.
async fn download_url_file(
    http: &reqwest::Client,
    dependency: &Dependency,
    source: &UrlSource,
    folder: &Path,
    version: &str,
    spec: &FileSpec,
    progress: &progress::Dependency,
) -> Result<Vec<PathBuf>> {
    let url = source.download_url(&spec.input, version);
    let checksum = source
        .checksum()
        .filter(|_| source.is_url_download(&spec.input, version));
    let response =
        url_source::fetch(http, &url)
            .await
            .map_err(|cause| VendorError::FileDownloadFailed {
                file: spec.input.clone(),
                repository: dependency.repository.clone(),
                version: version.to_owned(),
                source: Box::new(cause),
            })?;

    let pairs = match spec.output.output() {
        FileOutput::Members(pairs) => pairs,
        FileOutput::File(output) => {
            let save_path = anchor(folder, replace_version(&output, version).as_str());
            save(response, &save_path, progress).await?;
            if let Some(checksum) = &checksum
                && let Err(error) = url_source::verify(&save_path, checksum, &spec.input).await
            {
                let _ = tokio::fs::remove_file(&save_path).await;
                return Err(error);
            }
            return Ok(vec![save_path]);
        }
    };

    let wanted: Vec<String> = pairs
        .iter()
        .map(|(from, _)| replace_version(from, version))
        .collect();
    let temp = tempfile::Builder::new()
        .prefix("vendorfiles-")
        .tempdir()
        .map_err(VendorError::from)?;
    // After redirects, so `/latest` saves under the versioned name it points at.
    let name = archive_name(response.url().as_str());
    progress.status(format!("downloading {name}"));
    save_and_extract(
        response,
        &name,
        &wanted,
        temp.path(),
        checksum.as_ref(),
        progress,
    )
    .await?;
    place_members(&temp.path().join("extracted"), &pairs, version, folder).await
}

/// The file name to save a downloaded archive under: the URL's last path segment.
///
/// The name matters, because a lone `.gz` or `.xz` extracts to its name minus the suffix.
/// Characters no file system takes become `_`, and an empty segment becomes `download`.
pub fn archive_name(url: &str) -> String {
    let segment = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.path_segments()?.next_back().map(str::to_owned))
        .unwrap_or_default();
    if segment.is_empty() {
        return "download".to_owned();
    }
    let unsafe_in_names =
        |c: char| matches!(c, '<' | '>' | ':' | '"' | '|' | '*' | '\\') || c.is_control();
    let mut name: String = segment
        .chars()
        .map(|c| if unsafe_in_names(c) { '_' } else { c })
        .collect();
    if fsx::is_reserved_on_windows(&name) {
        name.insert(name.find('.').unwrap_or(name.len()), '_');
    }
    name
}

/// Starts a streaming download of one of a dependency's release assets, with the digest GitHub
/// publishes for it.
async fn fetch_asset(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    asset: &str,
    version: &str,
) -> Result<(reqwest::Response, Option<url_source::Checksum>)> {
    let regex = dependency.release_regex.as_deref();
    let digest = github
        .release_asset_digest(repo, asset, version, regex)
        .await?;
    let response = github
        .download_release_asset(repo, asset, version, regex)
        .await?;
    Ok((response, digest))
}

/// Pulls the wanted members straight out of the asset over HTTP range requests.
///
/// Answers whether it worked, and is never an error: all of this is an optimisation over
/// downloading the asset, so every reason it cannot happen - a container that is not a ZIP,
/// storage that will not serve ranges, an index that does not hold one of the members - simply
/// hands the work back to [`download_and_extract`]. A user should never see a failure that only
/// this route could produce.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a distinct input the route needs"
)]
async fn read_remotely(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    asset: &str,
    version: &str,
    wanted: &[String],
    extracted: &Path,
    progress: &progress::Dependency,
) -> bool {
    // ZIP is the only container here whose index is at the end, which is the whole basis for
    // reading one out of order. Checked by name so a tarball never costs even the one request it
    // would take to find that out.
    if !asset.to_ascii_lowercase().ends_with(".zip") {
        return false;
    }
    // Under `WORTH_RANGING` the round trips cost more than the bytes they save, and the release
    // JSON already knows how big the asset is - so a small one is ruled out without a request.
    let Ok(Some(source)) = github
        .asset_range_source(
            repo,
            asset,
            version,
            dependency.release_regex.as_deref(),
            remote_zip::WORTH_RANGING,
        )
        .await
    else {
        return false;
    };

    progress.status(format!("reading {} member(s) from {asset}", wanted.len()));
    // The transfer is unmeasured: how much of the asset is about to be read is only known once
    // the index has been, and by then most of the reading is done. The bytes are still counted
    // as they land, which is what the display actually shows.
    let transfer = progress.transfer(None);
    let (arrivals, mut arrived) = tokio::sync::mpsc::unbounded_channel();
    let source = github.range_source(source, Some(arrivals));

    let destination = extracted.to_path_buf();
    let wanted = wanted.to_vec();
    let reading =
        crate::blocking(move || remote_zip::extract_members(source, &destination, &wanted));
    // Ends when the blocking task drops the source, and with it the sender.
    let counting = async {
        while let Some(bytes) = arrived.recv().await {
            transfer.advance(bytes);
        }
    };
    let (outcome, ()) = tokio::join!(reading, counting);
    matches!(outcome, Ok(Ok(true)))
}

/// Downloads the whole asset into `temp` and extracts the wanted members from it.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a distinct input the route needs"
)]
async fn download_and_extract(
    github: &GitHubClient,
    dependency: &Dependency,
    repo: &Repository,
    asset: &str,
    version: &str,
    wanted: &[String],
    temp: &Path,
    progress: &progress::Dependency,
) -> Result<()> {
    // Said again because the range route may have set its own status before handing the work
    // back: what happens next is a download, and the line has to say so.
    progress.status(format!("downloading {asset}"));
    let (response, digest) = fetch_asset(github, dependency, repo, asset, version).await?;
    save_and_extract(response, asset, wanted, temp, digest.as_ref(), progress).await
}

/// Saves an archive into `temp` under `archive_name` and extracts the wanted members into
/// `temp/extracted`.
async fn save_and_extract(
    response: reqwest::Response,
    archive_name: &str,
    wanted: &[String],
    temp: &Path,
    checksum: Option<&url_source::Checksum>,
    progress: &progress::Dependency,
) -> Result<()> {
    // Saved under the archive's own name: a lone `.gz` or `.xz` extracts to its name minus the
    // suffix, so a random temporary name would produce the wrong member. Its own folder keeps
    // that name, whatever it is, clear of `extracted`.
    let archive_folder = temp.join("archive");
    tokio::fs::create_dir_all(&archive_folder)
        .await
        .map_err(|source| VendorError::WriteFile {
            path: archive_folder.clone(),
            source,
        })?;
    let archive_path = archive_folder.join(archive_name);
    // Reported as the extraction failure the reference prints for it, because that is what a
    // half-written archive amounts to - but carrying the reason, which used to be dropped here
    // so that extraction could rediscover the symptom and not the cause.
    save(response, &archive_path, progress)
        .await
        .map_err(|source| cannot_extract(archive_name, source))?;
    if let Some(checksum) = checksum {
        url_source::verify(&archive_path, checksum, archive_name).await?;
    }

    extract(
        archive_path,
        archive_name,
        wanted,
        temp.join("extracted"),
        progress,
    )
    .await
}

/// Extracts the `wanted` members of the archive at `path` into `target`.
pub(super) async fn extract(
    path: PathBuf,
    name: &str,
    wanted: &[String],
    target: PathBuf,
    progress: &progress::Dependency,
) -> Result<()> {
    progress.status(format!("extracting {name}"));
    let wanted = wanted.to_vec();
    crate::blocking(move || archive::extract_members(&path, &target, &wanted))
        .await?
        .map_err(|source| cannot_extract(name, source))
}

/// The reference's wording for an archive that would not open, over the reason it would not.
pub(super) fn cannot_extract(asset: &str, source: VendorError) -> VendorError {
    VendorError::CannotExtract {
        file: asset.to_owned(),
        source: Box::new(source),
    }
}
