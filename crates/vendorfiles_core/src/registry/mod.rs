//! The registry of programs installable by name.
//!
//! `vendor add fd` should not require knowing that `fd` lives at `sharkdp/fd` and ships its binary
//! inside a directory named after the target triple. A hosted file records that once, and a pull
//! request against it is how a program becomes installable by name.
//!
//! `install`, `search` and `completions` read it. The file is fetched from
//! `raw.githubusercontent.com` rather than the GitHub API - no anonymous rate limit - and cached,
//! so the usual case makes no request at all. See [`cache`] for the freshness rules and [`schema`]
//! for the trust boundary.

pub mod cache;
pub mod resolve;
pub mod schema;
pub mod search;

use std::path::Path;

use serde::Deserialize;

pub use resolve::Entry;
use schema::{Document, SUPPORTED_VERSION};

use crate::error::{Result, VendorError};

/// The registry, as loaded.
#[derive(Debug, Clone)]
pub struct Registry {
    document: Document,
}

impl Registry {
    /// Parses a registry, refusing one written for a newer `vendor`.
    ///
    /// # Errors
    ///
    /// Returns [`VendorError::RegistryUnreadable`] if the text is not a registry, and
    /// [`VendorError::RegistryTooNew`] if it declares a version this build does not understand.
    pub fn parse(text: &str) -> Result<Self> {
        // The version is read on its own first. A newer registry has fields this build refuses,
        // and the strict parse would report one of those instead of saying to update.
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        if let Ok(Header { version }) = serde_yaml_ng::from_str(text)
            && version > SUPPORTED_VERSION
        {
            return Err(VendorError::RegistryTooNew {
                found: version,
                supported: SUPPORTED_VERSION,
            });
        }

        let document: Document = serde_yaml_ng::from_str(text)
            .map_err(|source| VendorError::RegistryUnreadable(source.to_string()))?;

        // Builds before version 3 refuse these keys as unknown, or read a folder `member` as a
        // file. A file that keeps saying 2 would break them without telling them to update, so
        // it has to say 3.
        if document.version < 3
            && let Some((name, what)) = document
                .programs
                .iter()
                .find_map(|(name, program)| program.needs_version_3().map(|what| (name, what)))
        {
            return Err(VendorError::RegistryUnreadable(format!(
                "'{name}' {what}, which needs `version: 3`"
            )));
        }
        Ok(Self { document })
    }

    /// The program `name` refers to, by canonical name first and then by alias.
    ///
    /// Canonical names win, so adding an alias can never quietly redirect an existing one.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<(&str, &schema::Program)> {
        if let Some((canonical, program)) = self.document.programs.get_key_value(name) {
            return Some((canonical.as_str(), program));
        }
        self.document
            .programs
            .iter()
            .find(|(_, program)| program.aliases.iter().any(|alias| alias == name))
            .map(|(canonical, program)| (canonical.as_str(), program))
    }

    /// Resolves `name` for this host.
    ///
    /// # Errors
    ///
    /// Propagates [`resolve::for_host`] when the name is known but this platform is not covered.
    pub fn entry(&self, name: &str) -> Result<Option<Entry>> {
        // `name:variant`, for a program that ships variants.
        let (name, variant) = name
            .split_once(':')
            .map_or((name, None), |(name, variant)| (name, Some(variant)));
        match self.find(name) {
            Some((canonical, program)) => {
                let mut entry = resolve::for_host(canonical, program, &resolve::host())?;
                entry.choose_variant(program.variants.as_ref(), variant)?;
                Ok(Some(entry))
            }
            None => Ok(None),
        }
    }

    /// Every canonical name, in file order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.document.programs.keys().map(String::as_str)
    }

    /// Every program with its canonical name, in file order.
    pub fn programs(&self) -> impl Iterator<Item = (&str, &schema::Program)> {
        self.document
            .programs
            .iter()
            .map(|(name, program)| (name.as_str(), program))
    }
}

/// Loads the registry without touching the network: a local override, else the cached copy
/// however old it is.
///
/// # Errors
///
/// Returns an error when the override is a URL, or when nothing is cached.
pub async fn load_cached() -> Result<Registry> {
    let offline = |why: &str| {
        VendorError::RegistryUnreachable(format!("{why}, and --offline asks the network nothing"))
    };
    if let Some(source) = std::env::var_os(cache::OVERRIDE) {
        let text = source.to_string_lossy();
        if text.starts_with("http://") || text.starts_with("https://") {
            return Err(offline(&format!("{} is a URL", cache::OVERRIDE)));
        }
        return Registry::parse(&from_override(&source).await?);
    }
    let file = cache::directory()
        .map(|directory| directory.join("registry.yml"))
        .ok_or_else(|| offline("no copy is cached"))?;
    let text = tokio::fs::read_to_string(&file)
        .await
        .map_err(|_| offline("no copy is cached"))?;
    Registry::parse(&text)
}

/// Loads the registry from the override, the cache or the network.
///
/// # Errors
///
/// Returns an error when the registry cannot be obtained or read. `install` treats that as a
/// miss - being offline should not stop `vendor add owner/repo` from working - so the message is
/// the caller's to report.
pub async fn load(refresh: bool) -> Result<Registry> {
    if let Some(source) = std::env::var_os(cache::OVERRIDE) {
        return Registry::parse(&from_override(&source).await?);
    }

    let Some(directory) = cache::directory() else {
        // Nowhere to cache: fetch and use it for this run only.
        return Registry::parse(&download(None).await.map(Fetched::into_text)?);
    };
    let file = directory.join("registry.yml");
    let tag = directory.join("registry.etag");

    let action = cache::decide(
        cache::age(&file),
        tokio::fs::read_to_string(&tag).await.ok(),
        refresh,
    );
    if action == cache::Action::UseCache
        && let Ok(text) = tokio::fs::read_to_string(&file).await
    {
        return Registry::parse(&text);
    }

    let etag = match action {
        cache::Action::Revalidate(etag) => etag,
        _ => None,
    };
    match download(etag.as_deref()).await {
        Ok(Fetched {
            text: None,
            etag: _,
        }) => {
            // Unchanged. Mark the copy fresh so the next day's installs skip the request too.
            let text =
                tokio::fs::read_to_string(&file)
                    .await
                    .map_err(|source| VendorError::ReadFile {
                        path: file.clone(),
                        source,
                    })?;
            let _ = touch(&file);
            Registry::parse(&text)
        }
        Ok(Fetched {
            text: Some(text),
            etag,
        }) => accept(&directory, &file, &tag, &text, etag.as_deref()).await,
        // A failed fetch falls back to whatever is on disk, however old: a registry that cannot be
        // reached should slow nobody down.
        Err(error) => {
            let text = tokio::fs::read_to_string(&file).await.map_err(|_| error)?;
            Registry::parse(&text)
        }
    }
}

/// Parses a freshly fetched registry and caches it only when it parses.
///
/// A registry that does not parse leaves the last good copy and its `ETag` alone, and the run
/// uses that copy. With no copy on disk, the parse error is the answer.
async fn accept(
    directory: &Path,
    file: &Path,
    tag: &Path,
    text: &str,
    etag: Option<&str>,
) -> Result<Registry> {
    match Registry::parse(text) {
        Ok(registry) => {
            store(directory, file, tag, text, etag).await;
            Ok(registry)
        }
        Err(error) => {
            let cached = tokio::fs::read_to_string(file).await.map_err(|_| error)?;
            Registry::parse(&cached)
        }
    }
}

/// Reads the override, which may be a URL or a path.
async fn from_override(source: &std::ffi::OsStr) -> Result<String> {
    let source = source.to_string_lossy().into_owned();
    if source.starts_with("http://") || source.starts_with("https://") {
        return get(&source, None).await.map(Fetched::into_text);
    }
    let expanded = crate::fsx::expand_home(&source);
    let path = Path::new(&expanded);
    tokio::fs::read_to_string(path)
        .await
        .map_err(|source| VendorError::ReadFile {
            path: path.to_path_buf(),
            source,
        })
}

/// A registry response: `None` text means the cached copy is still current.
struct Fetched {
    text: Option<String>,
    etag: Option<String>,
}

impl Fetched {
    /// The body, empty when the server said nothing changed and there is no cache to fall back on.
    fn into_text(self) -> String {
        self.text.unwrap_or_default()
    }
}

/// Fetches the default registry.
async fn download(etag: Option<&str>) -> Result<Fetched> {
    get(cache::DEFAULT_URL, etag).await
}

/// Conditionally fetches `url`.
async fn get(url: &str, etag: Option<&str>) -> Result<Fetched> {
    let mut request = crate::github::http::client()?.get(url);
    if let Some(etag) = etag {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let response = request
        .send()
        .await
        .map_err(|source| VendorError::RegistryUnreachable(source.to_string()))?;

    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(Fetched {
            text: None,
            etag: etag.map(str::to_owned),
        });
    }
    if !response.status().is_success() {
        return Err(VendorError::RegistryUnreachable(format!(
            "{url} returned {}",
            response.status()
        )));
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let text = response
        .text()
        .await
        .map_err(|source| VendorError::RegistryUnreachable(source.to_string()))?;
    Ok(Fetched {
        text: Some(text),
        etag,
    })
}

/// Writes the registry and its `ETag`, ignoring failures - a cache that cannot be written only
/// costs the next run a request.
///
/// The registry is written atomically. A half-written file would carry a fresh timestamp, and
/// nothing would look at it again for [`cache::TTL`]. The `ETag` needs no such care, because a
/// damaged one fails to match and costs one full download.
async fn store(directory: &Path, file: &Path, tag: &Path, text: &str, etag: Option<&str>) {
    if tokio::fs::create_dir_all(directory).await.is_err()
        || crate::fsx::write_atomic(file, text).await.is_err()
    {
        return;
    }
    match etag {
        Some(etag) => {
            let _ = tokio::fs::write(tag, etag).await;
        }
        None => {
            let _ = tokio::fs::remove_file(tag).await;
        }
    }
}

/// Marks the cache as current, without touching its contents.
///
/// Rewriting the file to move its timestamp would risk corrupting a copy that is known to be
/// good, which is the one thing this is trying to avoid.
fn touch(file: &Path) -> std::io::Result<()> {
    std::fs::File::options()
        .write(true)
        .open(file)?
        .set_modified(std::time::SystemTime::now())
}

#[cfg(test)]
mod tests;
