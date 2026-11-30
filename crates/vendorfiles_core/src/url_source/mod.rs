//! Versions and requests for dependencies that download from a plain URL.
//!
//! A `latest` URL ending in `.git` names a git repository, and its latest tag is the version.
//! Any other `latest` URL is a page whose body, selected element, JSON value or regex match is
//! the version.
//!
//! Every request here goes through the plain HTTP client, so a GitHub token never reaches
//! another host.

pub mod page;
pub mod tags;

use std::time::Duration;

use indexmap::IndexMap;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};

use crate::error::{Result, VendorError};
use crate::template::{expand_url, replace_values, replace_version};

/// A protocol v2 `ls-refs` request for tags alone.
const LS_TAGS: &[u8] = b"0014command=ls-refs\n0001001aref-prefix refs/tags/\n0000";

/// The content type of a protocol v2 answer.
const LS_TAGS_RESULT: &str = "application/x-git-upload-pack-result";

/// The content type of a full ref advertisement. Anything else at `info/refs` is a host that
/// does not speak git, or a login page.
const ADVERTISEMENT: &str = "application/x-git-upload-pack-advertisement";

/// How long a whole version lookup may take, every request included. A host that hangs would
/// otherwise stall the whole run. It is generous because some sites are slow but do answer, and
/// `diskanalyzer.com` often takes 30 to 45 seconds.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(90);

/// How much of a version page is read. A JSON listing is read whole, and GitHub's for a release
/// with a thousand assets is about 2 MB.
const MAX_VERSION_BODY: usize = 8 << 20;

/// How much of a tag listing is read. The full advertisement of a large repository runs to tens
/// of megabytes, and a host that never stops sending is cut off here.
const MAX_REFS_BODY: usize = 64 << 20;

/// The longest version accepted.
const MAX_VERSION_LEN: usize = 128;

/// Where a URL dependency downloads from and how its version is found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlSource {
    pub url: String,
    pub version_url: Option<String>,
    pub version_regex: Option<String>,
    pub version_selector: Option<String>,
    pub version_json_pointer: Option<String>,
    /// `latest.find`: values to read alongside the version, by name.
    pub find: IndexMap<String, Lookup>,
    /// The values found for the version being installed. They fill placeholders of the same
    /// names in the URLs this source downloads.
    pub values: IndexMap<String, String>,
    /// The values the dependency uses, or `None` to keep every one found.
    pub wanted: Option<Vec<String>>,
}

/// The digest names a found value can take, strongest first.
const CHECKSUM_NAMES: [&str; 3] = ["sha512", "sha256", "sha3_256"];

/// One `latest.find` entry: where a value comes from, and how to read it.
///
/// Without a `url` it reads the page `latest` fetched. `regex`, `selector` and `json` work as
/// they do for the version.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json: Option<String>,
}

/// A digest a download must have, as a found value published it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checksum {
    pub algorithm: &'static str,
    /// Lowercase hex.
    pub hex: String,
}

/// Checks that the file at `path`, downloaded for `file`, has `checksum`'s digest.
///
/// # Errors
///
/// [`VendorError::ChecksumMismatch`] when it differs, and an I/O error when the file can't be read.
pub async fn verify(path: &std::path::Path, checksum: &Checksum, file: &str) -> Result<()> {
    let owned = path.to_owned();
    let algorithm = checksum.algorithm;
    let actual = tokio::task::spawn_blocking(move || digest(&owned, algorithm))
        .await
        .map_err(|error| VendorError::Http(error.to_string()))??;
    if actual == checksum.hex {
        return Ok(());
    }
    Err(VendorError::ChecksumMismatch {
        file: file.to_owned(),
        algorithm,
        expected: checksum.hex.clone(),
        actual,
    })
}

/// The lowercase hex digest of the file at `path`.
fn digest(path: &std::path::Path, algorithm: &str) -> std::io::Result<String> {
    use sha2::Digest as _;

    fn hash<D: sha2::Digest>(mut hasher: D, path: &std::path::Path) -> std::io::Result<String> {
        use std::io::Read as _;

        let mut file = std::fs::File::open(path)?;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(crate::hex(&hasher.finalize()))
    }
    match algorithm {
        "sha512" => hash(sha2::Sha512::new(), path),
        "sha3_256" => hash(sha3::Sha3_256::new(), path),
        _ => hash(sha2::Sha256::new(), path),
    }
}

/// What a lookup found: the version, and the values its named groups and `find` gave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    pub version: String,
    pub values: IndexMap<String, String>,
}

impl UrlSource {
    /// The names a lookup can give: the named groups of the regex, then the `find` keys.
    fn value_names(&self) -> Vec<String> {
        let groups = self
            .version_regex
            .as_deref()
            .and_then(|re| fancy_regex::Regex::new(re).ok())
            .map(|re| {
                re.capture_names()
                    .flatten()
                    .filter(|name| !matches!(*name, "version" | "value"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        groups
            .into_iter()
            .chain(self.find.keys().cloned())
            .collect()
    }

    /// The value names a dependency uses: each one a placeholder in `url`, in one of `inputs`
    /// or in a `find` URL names, and each checksum.
    #[must_use]
    pub fn wanted_values(&self, inputs: &[String]) -> Vec<String> {
        let texts: Vec<&str> = std::iter::once(self.url.as_str())
            .chain(inputs.iter().map(String::as_str))
            .chain(
                self.find
                    .values()
                    .filter_map(|lookup| lookup.url.as_deref()),
            )
            .collect();
        self.value_names()
            .into_iter()
            .filter(|name| {
                let placeholder = format!("{{{name}}}");
                CHECKSUM_NAMES.contains(&name.as_str())
                    || texts.iter().any(|text| text.contains(&placeholder))
            })
            .collect()
    }

    /// The value names this source keeps: the wanted ones, or every one when that is unset.
    fn kept_values(&self) -> Vec<String> {
        self.wanted.clone().unwrap_or_else(|| self.value_names())
    }

    /// Whether installing needs found values, because the dependency uses some.
    #[must_use]
    pub fn finds_values(&self) -> bool {
        !self.kept_values().is_empty()
    }

    /// Whether `values` holds every value this source keeps.
    #[must_use]
    pub fn has_values(&self, values: &IndexMap<String, String>) -> bool {
        self.kept_values()
            .iter()
            .all(|name| values.contains_key(name))
    }

    /// The digest a found value says the `url` download must have: `sha512`, `sha256` or
    /// `sha3_256`, in that order.
    #[must_use]
    pub fn checksum(&self) -> Option<Checksum> {
        CHECKSUM_NAMES.into_iter().find_map(|algorithm| {
            self.values.get(algorithm).map(|hex| Checksum {
                algorithm,
                hex: hex.to_ascii_lowercase(),
            })
        })
    }

    /// Whether `input` downloads the `url` itself, the file a published checksum is for.
    #[must_use]
    pub fn is_url_download(&self, input: &str, version: &str) -> bool {
        self.download_url(input, version) == self.download_url("{url}", version)
    }

    /// The URL `input` downloads from at `version`: `{url}`, then the found values, then the
    /// version placeholders.
    #[must_use]
    pub fn download_url(&self, input: &str, version: &str) -> String {
        replace_version(
            &replace_values(&expand_url(input, &self.url), &self.values),
            version,
        )
    }
}

/// Whether `version_url` names a git repository, read for its tags.
#[must_use]
pub fn is_git_url(version_url: &str) -> bool {
    let url = version_url.trim_end_matches('/');
    url.get(url.len().saturating_sub(4)..)
        .is_some_and(|end| end.eq_ignore_ascii_case(".git"))
}

/// The latest version of `source`, or `None` when it has no `latest`.
///
/// # Errors
///
/// As [`latest`].
pub async fn latest_version(http: &reqwest::Client, source: &UrlSource) -> Result<Option<String>> {
    Ok(latest(http, source).await?.map(|found| found.version))
}

/// The latest version of `source` and the values found with it, or `None` when it has no
/// `latest`.
///
/// `{url}` in the `latest` URL expands to the `url`, so a download can hold its own version.
///
/// # Errors
///
/// [`VendorError::NoVersionAt`] when the answer holds no version or is a 404,
/// [`VendorError::NoValueAt`] when a `find` lookup reads nothing,
/// [`VendorError::RequestFailed`] for any other refusal, and [`VendorError::Http`] when the host
/// cannot be reached or takes longer than [`LOOKUP_TIMEOUT`].
pub async fn latest(http: &reqwest::Client, source: &UrlSource) -> Result<Option<Found>> {
    let Some(version_url) = source.version_url.as_deref() else {
        return Ok(None);
    };
    let version_url = &expand_url(version_url, &source.url);
    tokio::time::timeout(LOOKUP_TIMEOUT, look_up(http, source, version_url))
        .await
        .unwrap_or_else(|_| {
            Err(VendorError::Http(format!(
                "looking up the version at {version_url} took over {} seconds",
                LOOKUP_TIMEOUT.as_secs()
            )))
        })
}

/// [`latest`] without its deadline.
async fn look_up(
    http: &reqwest::Client,
    source: &UrlSource,
    version_url: &str,
) -> Result<Option<Found>> {
    let miss = || VendorError::NoVersionAt {
        url: version_url.to_owned(),
    };
    // A 404 is an answer: nothing is there. Any other refusal, like a 503, says nothing about
    // versions, so it is reported as itself.
    let refused = |e| match e {
        VendorError::RequestFailed { status: 404, .. } => miss(),
        e @ VendorError::RequestFailed { .. } => VendorError::VersionUrlRefused {
            url: version_url.to_owned(),
            source: Box::new(e),
        },
        other => other,
    };
    // Validation already compiled both, so a failure here cannot happen in practice.
    let regex = source
        .version_regex
        .as_deref()
        .map(fancy_regex::Regex::new)
        .transpose()
        .map_err(|_| miss())?;

    // The texts the version came from, which named groups read too, and the page that `find`
    // lookups without a URL read.
    let (found, texts, page): (Option<String>, Vec<String>, Option<String>) =
        if is_git_url(version_url) {
            let mut tags = git_tags(http, version_url)
                .await
                .map_err(refused)?
                .ok_or_else(miss)?;
            tags.retain(|tag| is_plausible_version(tag));
            let latest = tags::latest_tag(&tags, regex.as_ref());
            // A monorepo tags its packages, which count only when a regex picks one.
            if latest.is_none()
                && regex.is_none()
                && let Some(example) = tags.iter().find(|tag| tag.contains('@'))
            {
                return Err(VendorError::OnlyPackageTags {
                    url: version_url.to_owned(),
                    example: example.clone(),
                });
            }
            // The version is the whole tag, which is what a regex's named groups read.
            (latest.clone(), latest.into_iter().collect(), None)
        } else {
            let response = send(http.get(version_url)).await.map_err(refused)?;

            // A redirect can carry the version in its target, like `/latest` to `/v1.2.3/tool.zip`.
            // Without one, the URL is the configured `latest` URL and says nothing new.
            let redirected = reqwest::Url::parse(version_url).ok().as_ref() != Some(response.url());
            let target = response.url().as_str().to_owned();
            let from_target = if redirected
                && source.version_selector.is_none()
                && source.version_json_pointer.is_none()
            {
                regex
                    .as_ref()
                    .and_then(|re| page::extract_version(&target, Some(re)))
                    .filter(|version| is_plausible_version(version))
            } else {
                None
            };
            if let Some(version) = from_target {
                // The redirect target can be a large download, so it is read only for a lookup
                // that needs the page.
                let page = if source.find.values().any(|lookup| lookup.url.is_none()) {
                    Some(body_text(response).await?)
                } else {
                    None
                };
                (Some(version), vec![target], page)
            } else {
                let body = body_text(response).await?;
                let selector = source
                    .version_selector
                    .as_deref()
                    .map(|text| page::VersionSelector::parse(text).ok_or_else(miss))
                    .transpose()?;
                let pointer = source.version_json_pointer.as_deref();
                let version = pointer.map_or_else(
                    || page::find_version(&body, selector.as_ref(), regex.as_ref()),
                    |pointer| page::find_json_version(&body, pointer, regex.as_ref()),
                );
                let texts = page::texts(&body, selector.as_ref(), pointer);
                (version, texts, Some(body))
            }
        };
    let version = found
        .filter(|version| is_plausible_version(version))
        .ok_or_else(miss)?;

    let mut values = regex
        .as_ref()
        .and_then(|re| {
            texts
                .iter()
                .find(|text| {
                    *text == &version
                        || page::extract_version(text, Some(re)).as_deref() == Some(&version)
                })
                .map(|text| page::named_values(text, re))
        })
        .unwrap_or_default();
    find_all(
        http,
        source,
        version_url,
        &version,
        &mut values,
        page.as_deref(),
    )
    .await?;
    Ok(Some(Found { version, values }))
}

/// Runs the `find` lookups this source keeps, in order, adding each value to `values`. Then
/// drops what it doesn't keep, and refuses a kept value that nothing found.
async fn find_all(
    http: &reqwest::Client,
    source: &UrlSource,
    version_url: &str,
    version: &str,
    values: &mut IndexMap<String, String>,
    page: Option<&str>,
) -> Result<()> {
    let kept = source.kept_values();
    for (name, lookup) in source.find.iter().filter(|(name, _)| kept.contains(name)) {
        let at = || lookup.url.clone().unwrap_or_else(|| version_url.to_owned());
        let value = find(http, source, (name, lookup), version, values, page)
            .await
            .map_err(|error| match error {
                VendorError::RequestFailed { status: 404, .. } => VendorError::NoValueAt {
                    name: name.clone(),
                    url: at(),
                },
                error @ VendorError::RequestFailed { .. } => VendorError::LookupFailed {
                    name: name.clone(),
                    url: at(),
                    source: Box::new(error),
                },
                other => other,
            })?;
        values.insert(name.clone(), value);
    }
    // A value nothing uses is dropped, and one that is used but was not found is an error, so a
    // URL never keeps a bare `{name}`.
    values.retain(|name, _| kept.contains(name));
    if let Some(name) = kept.iter().find(|name| !values.contains_key(*name)) {
        return Err(VendorError::NoValueAt {
            name: name.clone(),
            url: version_url.to_owned(),
        });
    }
    Ok(())
}

/// The value one `find` lookup reads, at `version` and after the values found before it.
async fn find(
    http: &reqwest::Client,
    source: &UrlSource,
    (name, lookup): (&str, &Lookup),
    version: &str,
    values: &IndexMap<String, String>,
    page: Option<&str>,
) -> Result<String> {
    let fetched;
    let (body, at) = match lookup.url.as_deref() {
        None => (
            page.ok_or_else(|| VendorError::NoValueAt {
                name: name.to_owned(),
                url: source.version_url.clone().unwrap_or_default(),
            })?,
            source.version_url.clone().unwrap_or_default(),
        ),
        Some(url) => {
            let url = replace_version(
                &replace_values(&expand_url(url, &source.url), values),
                version,
            );
            fetched = body_text(send(http.get(&url)).await?).await?;
            (fetched.as_str(), url)
        }
    };
    let none = || VendorError::NoValueAt {
        name: name.to_owned(),
        url: at.clone(),
    };
    let selector = lookup
        .selector
        .as_deref()
        .map(|text| page::VersionSelector::parse(text).ok_or_else(none))
        .transpose()?;
    let regex = lookup
        .regex
        .as_deref()
        .map(fancy_regex::Regex::new)
        .transpose()
        .map_err(|_| none())?;
    let texts = page::texts(body, selector.as_ref(), lookup.json.as_deref());
    page::find_value(&texts, regex.as_ref()).ok_or_else(none)
}

/// The response body as text, cut off at [`MAX_VERSION_BODY`].
async fn body_text(response: reqwest::Response) -> Result<String> {
    let body = read_capped(response, MAX_VERSION_BODY).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Whether `version` can be one: letters, digits and `.`, `_`, `+`, `-`, `@`, starting with a
/// letter or digit, short, and holding a digit unless it is a full 40-character commit hash.
///
/// A version lands in file names through `{tag}`, and a remote host chooses it. So a path like
/// `../x`, a JSON body or a stray word like `Forbidden` is refused rather than used. `@` is in for
/// monorepo tags like `astro@5.0.0`.
fn is_plausible_version(version: &str) -> bool {
    let commit = version.len() == 40 && version.chars().all(|c| c.is_ascii_hexdigit());
    version.len() <= MAX_VERSION_LEN
        && version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && (commit || version.contains(|c: char| c.is_ascii_digit()))
        && !version.contains("..")
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-' | '@'))
}

/// The tag names of the git repository at `repository`, or `None` when no git host answers.
///
/// Protocol v2 is asked for tags alone first. The older full advertisement lists every branch
/// and merge request too, which runs to tens of megabytes on a large repository, so it is only
/// the fallback for a host that does not speak v2.
async fn git_tags(http: &reqwest::Client, repository: &str) -> Result<Option<Vec<String>>> {
    let repository = repository.trim_end_matches('/');
    let listing = http
        .post(format!("{repository}/git-upload-pack"))
        .header("Git-Protocol", "version=2")
        .header(CONTENT_TYPE, "application/x-git-upload-pack-request")
        .body(LS_TAGS);
    if let Ok(response) = send(listing).await
        && has_type(&response, LS_TAGS_RESULT)
    {
        let tags = tags::parse_advertisement(&read_capped(response, MAX_REFS_BODY).await?);
        if !tags.is_empty() {
            return Ok(Some(tags));
        }
    }

    let advertisement = http.get(format!("{repository}/info/refs?service=git-upload-pack"));
    let response = send(advertisement).await?;
    if !has_type(&response, ADVERTISEMENT) {
        return Ok(None);
    }
    Ok(Some(tags::parse_advertisement(
        &read_capped(response, MAX_REFS_BODY).await?,
    )))
}

/// Whether `response` declares the content type `expected`.
fn has_type(response: &reqwest::Response, expected: &str) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .is_some_and(|t| t.as_bytes().starts_with(expected.as_bytes()))
}

/// Sends a GET to `url`, following redirects.
///
/// # Errors
///
/// [`VendorError::RequestFailed`] for a non-2xx answer, and [`VendorError::Http`] when the host
/// cannot be reached.
pub async fn fetch(http: &reqwest::Client, url: &str) -> Result<reqwest::Response> {
    send(http.get(url)).await
}

/// The size `url` reports for its body, without reading the body.
///
/// `None` when the request fails or the server sends no length.
pub async fn content_length(http: &reqwest::Client, url: &str) -> Option<u64> {
    fetch(http, url).await.ok()?.content_length()
}

/// Sends `request`, turning a non-2xx answer into [`VendorError::RequestFailed`].
async fn send(request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let response = request.send().await?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(VendorError::RequestFailed {
        status: status.as_u16(),
        message: status.canonical_reason().unwrap_or_default().to_owned(),
    })
}

/// The first `limit` bytes of the body.
async fn read_capped(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while body.len() < limit
        && let Some(chunk) = response.chunk().await?
    {
        body.extend_from_slice(&chunk);
    }
    body.truncate(limit);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::{
        Checksum, LOOKUP_TIMEOUT, Lookup, UrlSource, fetch, latest, latest_version, tags, verify,
    };
    use crate::error::VendorError;
    use crate::github::http::client;
    use crate::test_server::{route, serve, serve_counted, serve_silence};

    #[tokio::test]
    async fn a_git_url_resolves_to_its_latest_tag() {
        let base = serve(vec![route(
            "/o/r.git/info/refs?service=git-upload-pack",
            200,
            "Content-Type: application/x-git-upload-pack-advertisement\r\n",
            &tags::tests::advertisement(&["refs/tags/v0.9.0", "refs/tags/v1.0.0"]),
        )]);
        let source = UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/o/r.git/")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        assert_eq!(
            latest_version(&client().unwrap(), &source)
                .await
                .unwrap()
                .as_deref(),
            Some("v1.0.0")
        );
    }

    #[tokio::test]
    async fn a_git_host_speaking_protocol_v2_lists_only_its_tags() {
        // No `info/refs` route: the full advertisement must not be needed.
        let base = serve(vec![route(
            "/o/r.git/git-upload-pack",
            200,
            "Content-Type: application/x-git-upload-pack-result\r\n",
            &tags::tests::ls_refs(&["refs/tags/v1.0.0", "refs/tags/v1.2.0"]),
        )]);
        let source = UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/o/r.git")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        assert_eq!(
            latest_version(&client().unwrap(), &source)
                .await
                .unwrap()
                .as_deref(),
            Some("v1.2.0")
        );
    }

    #[tokio::test]
    async fn a_redirect_target_is_matched_before_the_body() {
        let base = serve(vec![
            route("/latest", 302, "Location: /files/tool-v4.5.6.zip\r\n", b""),
            route("/files/tool-v4.5.6.zip", 200, "", b"PK\x03\x04 binary"),
        ]);
        let source = UrlSource {
            url: base.clone(),
            version_url: Some(format!("{base}/latest")),
            version_regex: Some(r"v(\d+\.\d+\.\d+)".into()),
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        assert_eq!(
            latest_version(&client().unwrap(), &source)
                .await
                .unwrap()
                .as_deref(),
            Some("4.5.6")
        );
    }

    #[tokio::test]
    async fn no_version_url_means_no_lookup_and_a_miss_is_an_error() {
        let http = client().unwrap();
        let none = UrlSource {
            url: "https://x.io".into(),
            version_url: None,
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        assert_eq!(latest_version(&http, &none).await.unwrap(), None);

        let base = serve(vec![route("/v", 200, "", b"<html>\n</html>")]);
        let page = UrlSource {
            version_url: Some(format!("{base}/v")),
            ..none
        };
        let error = latest_version(&http, &page).await.unwrap_err();
        assert_eq!(error.to_string(), format!("found no version at {base}/v"));
    }

    #[tokio::test]
    async fn a_version_url_of_url_reads_the_download_itself() {
        let script = b"// ==UserScript==
// @version      1.4.2
// ==/UserScript==
";
        let base = serve(vec![route("/a.user.js", 200, "", script)]);
        let source = UrlSource {
            url: format!("{base}/a.user.js"),
            version_url: Some("{url}".into()),
            version_regex: Some(r"@version +([0-9.]+)".into()),
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        assert_eq!(
            latest_version(&client().unwrap(), &source)
                .await
                .unwrap()
                .as_deref(),
            Some("1.4.2")
        );
    }

    #[tokio::test]
    async fn a_selector_reads_a_served_page() {
        let page = br#"<h1>Changes since 2019</h1><h2 id="latest">v2.1.0</h2>"#;
        let base = serve(vec![route(
            "/changelog",
            200,
            "Content-Type: text/html\r\n",
            page,
        )]);
        let source = UrlSource {
            url: base.clone(),
            version_url: Some(format!("{base}/changelog")),
            version_regex: None,
            version_selector: Some("#latest".into()),
            version_json_pointer: None,
            ..UrlSource::default()
        };
        assert_eq!(
            latest_version(&client().unwrap(), &source)
                .await
                .unwrap()
                .as_deref(),
            Some("v2.1.0")
        );
    }

    #[tokio::test]
    async fn a_json_pointer_reads_a_served_list() {
        let base = serve(vec![route(
            "/index.json",
            200,
            "Content-Type: application/json\r\n",
            br#"{"versions":["1.0.0","1.2.0","2.0.0-rc.1"]}"#,
        )]);
        let source = UrlSource {
            url: base.clone(),
            version_url: Some(format!("{base}/index.json")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: Some("/versions".into()),
            ..UrlSource::default()
        };
        assert_eq!(
            latest_version(&client().unwrap(), &source)
                .await
                .unwrap()
                .as_deref(),
            Some("1.2.0")
        );
    }

    #[tokio::test]
    async fn a_git_url_that_is_not_a_git_host_has_no_version() {
        let base = serve(vec![route(
            "/login.git/info/refs?service=git-upload-pack",
            200,
            "Content-Type: text/html\r\n",
            b"<html>sign in</html>",
        )]);
        let http = client().unwrap();
        for path in ["login.git", "gone.git"] {
            let source = UrlSource {
                url: "https://x.io".into(),
                version_url: Some(format!("{base}/{path}")),
                version_regex: None,
                version_selector: None,
                version_json_pointer: None,
                ..UrlSource::default()
            };
            let error = latest_version(&http, &source).await.unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("found no version at {base}/{path}")
            );
        }
    }

    #[test]
    fn a_version_lookup_can_run_on_any_thread() {
        // `scraper`'s parsed page is not `Send`; it must never be held across an `.await`.
        fn send<T: Send>(_: T) {}
        let http = client().unwrap();
        let source = UrlSource {
            url: String::new(),
            version_url: None,
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        send(latest_version(&http, &source));
    }

    #[tokio::test]
    async fn a_version_url_that_refuses_reports_why() {
        let base = serve(vec![route("/busy", 503, "", b"")]);
        let source = UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/busy")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        let error = latest_version(&client().unwrap(), &source)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "looking up the version at {base}/busy failed: Request failed with status 503: Service Unavailable"
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_version_url_times_out() {
        // The clock is paused, so the wait costs nothing: tokio jumps to the next timer. One
        // deadline covers the whole lookup, including a git host's second request.
        let http = client().unwrap();
        for version_url in [
            format!("{}/v", serve_silence()),
            format!("{}/r.git", serve_silence()),
        ] {
            let source = UrlSource {
                url: "https://x.io".into(),
                version_url: Some(version_url),
                version_regex: None,
                version_selector: None,
                version_json_pointer: None,
                ..UrlSource::default()
            };
            let outcome = tokio::time::timeout(
                LOOKUP_TIMEOUT + LOOKUP_TIMEOUT / 10,
                latest_version(&http, &source),
            )
            .await;
            assert!(matches!(outcome, Ok(Err(_))), "{outcome:?}");
        }
    }

    #[tokio::test]
    async fn an_answer_that_cannot_be_a_version_is_refused() {
        // Whatever a host answers ends up in file names through `{tag}`, so it has to look like
        // a version: no path, no JSON, no word without a digit.
        let base = serve(vec![
            route("/climb", 200, "", b"../../../v1"),
            route("/json", 200, "", br#"{"tag_name":"v1.2.3"}"#),
            route("/word", 200, "", b"Forbidden"),
            route("/fine", 200, "", b"v1.2.3+build.4"),
        ]);
        let http = client().unwrap();
        let lookup = |path: &str| UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/{path}")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        for path in ["climb", "json", "word"] {
            let error = latest_version(&http, &lookup(path)).await.unwrap_err();
            assert!(
                matches!(error, VendorError::NoVersionAt { .. }),
                "{path}: {error}"
            );
        }
        assert_eq!(
            latest_version(&http, &lookup("fine"))
                .await
                .unwrap()
                .as_deref(),
            Some("v1.2.3+build.4")
        );
    }

    #[tokio::test]
    async fn a_redirect_that_cannot_be_a_version_is_refused() {
        let base = serve(vec![
            route("/latest", 302, "Location: /dl/x?v=../../v1\r\n", b""),
            route("/dl/x?v=../../v1", 200, "", b"<html>\n</html>"),
        ]);
        let source = UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/latest")),
            version_regex: Some(r"[?&]v=([^&]+)".into()),
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        let error = latest_version(&client().unwrap(), &source)
            .await
            .unwrap_err();
        assert!(matches!(error, VendorError::NoVersionAt { .. }), "{error}");
    }

    #[test]
    fn versions_people_use_are_plausible() {
        for version in [
            "v1.2.3",
            "1.2.3-rc.1",
            "2024.01.15",
            "release-1.0",
            "curl-8_10_0",
            "v1.2.3+build.4",
            "astro@5.0.0",
            "f6ec482ea395cead4fd849c05df6edd8da284a52",
            "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
        ] {
            assert!(super::is_plausible_version(version), "{version}");
        }
        for version in ["../v1", "Forbidden", "", "a/1", r#"{"v":1}"#, "defaced"] {
            assert!(!super::is_plausible_version(version), "{version}");
        }
    }

    #[tokio::test]
    async fn a_repo_of_package_tags_says_to_set_a_regex() {
        let base = serve(vec![route(
            "/o/r.git/git-upload-pack",
            200,
            "Content-Type: application/x-git-upload-pack-result
",
            &tags::tests::ls_refs(&["refs/tags/astro@5.0.0", "refs/tags/react@4.0.0"]),
        )]);
        let source = UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/o/r.git")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        let error = latest_version(&client().unwrap(), &source)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "{base}/o/r.git has no release tag, only package tags like 'astro@5.0.0'; set latest.regex to pick one"
            )
        );
    }

    #[tokio::test]
    async fn package_tags_beside_only_prereleases_still_get_the_hint() {
        let base = serve(vec![route(
            "/o/r.git/git-upload-pack",
            200,
            "Content-Type: application/x-git-upload-pack-result
",
            &tags::tests::ls_refs(&["refs/tags/astro@5.0.0", "refs/tags/v2.0.0-beta.1"]),
        )]);
        let source = UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/o/r.git")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        let error = latest_version(&client().unwrap(), &source)
            .await
            .unwrap_err();
        assert!(
            matches!(error, VendorError::OnlyPackageTags { .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_git_tag_that_cannot_be_a_version_is_skipped() {
        let base = serve(vec![route(
            "/o/r.git/git-upload-pack",
            200,
            "Content-Type: application/x-git-upload-pack-result\r\n",
            &tags::tests::ls_refs(&["refs/tags/v1.0.0", "refs/tags/../../v9.0.0"]),
        )]);
        let source = UrlSource {
            url: "https://x.io".into(),
            version_url: Some(format!("{base}/o/r.git")),
            version_regex: None,
            version_selector: None,
            version_json_pointer: None,
            ..UrlSource::default()
        };
        assert_eq!(
            latest_version(&client().unwrap(), &source)
                .await
                .unwrap()
                .as_deref(),
            Some("v1.0.0")
        );
    }

    #[tokio::test]
    async fn fetch_reports_the_status_of_a_refusal() {
        let base = serve(vec![]);
        let error = fetch(&client().unwrap(), &format!("{base}/missing"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, VendorError::RequestFailed { status: 404, .. }),
            "{error}"
        );
    }

    #[tokio::test]
    async fn named_groups_and_find_lookups_come_with_the_version() {
        // GIMP publishes its versions and installer names as JSON. The folder listing is a
        // second page.
        let versions = br#"{"STABLE":[{"version":"3.2.8","windows":[{"filename":"gimp-3.2.8-setup-2.exe","sha256":"AB12"}]}]}"#;
        let listing = br#"<a href="blender-5.3.0-windows-x64.zip">x</a> <a href="blender-5.3.1-windows-x64.zip">y</a>"#;
        let (base, requests) = serve_counted(vec![
            route(
                "/versions.json",
                200,
                "Content-Type: application/json\r\n",
                versions,
            ),
            route("/v3.2/", 200, "Content-Type: text/html\r\n", listing),
        ]);
        let mut find = indexmap::IndexMap::new();
        find.insert(
            "file".to_owned(),
            Lookup {
                json: Some("STABLE/0/windows/0/filename".into()),
                ..Lookup::default()
            },
        );
        find.insert(
            "sha256".to_owned(),
            Lookup {
                json: Some("STABLE/0/windows/0/sha256".into()),
                ..Lookup::default()
            },
        );
        find.insert(
            "zip".to_owned(),
            Lookup {
                url: Some(format!("{base}/v{{version.2}}/")),
                regex: Some(r#"href="(blender-[\d.]+-windows-x64\.zip)""#.into()),
                ..Lookup::default()
            },
        );
        let source = UrlSource {
            url: "https://download.example/{file}".into(),
            version_url: Some(format!("{base}/versions.json")),
            version_json_pointer: Some("STABLE/0/version".into()),
            find,
            ..UrlSource::default()
        };

        let found = latest(&client().unwrap(), &source).await.unwrap().unwrap();
        assert_eq!(found.version, "3.2.8");
        assert_eq!(found.values["file"], "gimp-3.2.8-setup-2.exe");
        assert_eq!(found.values["zip"], "blender-5.3.1-windows-x64.zip");
        // The version page is read once, and the lookup without a URL reuses it.
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);

        let source = UrlSource {
            values: found.values,
            ..source
        };
        assert_eq!(
            source.download_url("{url}", "3.2.8"),
            "https://download.example/gimp-3.2.8-setup-2.exe"
        );
        assert!(source.is_url_download("{url}", "3.2.8"));
        assert!(!source.is_url_download("{url}.sig", "3.2.8"));
        assert_eq!(
            source.checksum(),
            Some(Checksum {
                algorithm: "sha256",
                hex: "ab12".into()
            })
        );
    }

    #[tokio::test]
    async fn a_regex_named_group_fills_a_placeholder() {
        // sqlite's download page, cut to one line.
        let page = b"PRODUCT,3.54.1,2026/sqlite-tools-win-x64-3540100.zip,4324601,ab";
        let base = serve(vec![route("/download.html", 200, "", page)]);
        let source = UrlSource {
            url: "https://www.sqlite.org/{path}".into(),
            version_url: Some(format!("{base}/download.html")),
            version_regex: Some(
                r"PRODUCT,(?<version>[\d.]+),(?<path>\d{4}/sqlite-tools-win-x64-\d+\.zip)".into(),
            ),
            ..UrlSource::default()
        };
        assert!(source.finds_values());
        let found = latest(&client().unwrap(), &source).await.unwrap().unwrap();
        assert_eq!(found.version, "3.54.1");
        assert_eq!(
            found.values["path"],
            "2026/sqlite-tools-win-x64-3540100.zip"
        );
    }

    #[tokio::test]
    async fn a_used_value_that_was_not_found_is_an_error() {
        // The optional group takes no part in the match, so `file` has no value.
        let base = serve(vec![route("/v", 200, "", b"v1.2.3")]);
        let source = UrlSource {
            url: "https://x.io/{file}".into(),
            version_url: Some(format!("{base}/v")),
            version_regex: Some(r"v(?<version>[\d.]+)(?<file>-x)?".into()),
            wanted: Some(vec!["file".to_owned()]),
            ..UrlSource::default()
        };
        let error = latest(&client().unwrap(), &source).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("found no value for 'file' at {base}/v")
        );
    }

    #[test]
    fn only_values_a_url_uses_are_wanted() {
        let source = UrlSource {
            url: "https://x.io/{path}".into(),
            version_regex: Some(r"(?<version>[\d.]+)-(?<path>\w+)-(?<ver>\d+)".into()),
            find: [
                ("sha256".to_owned(), Lookup::default()),
                ("unused".to_owned(), Lookup::default()),
                ("dir".to_owned(), Lookup::default()),
            ]
            .into_iter()
            .collect(),
            ..UrlSource::default()
        };
        assert_eq!(
            source.wanted_values(&["{url}/{dir}/a.zip".to_owned()]),
            ["path", "sha256", "dir"]
        );
        let unused = UrlSource {
            url: "https://x.io/a".into(),
            version_regex: Some(r"v(?<ver>[\d.]+)".into()),
            wanted: Some(Vec::new()),
            ..UrlSource::default()
        };
        assert!(!unused.finds_values());
    }

    #[tokio::test]
    async fn a_lookup_that_finds_nothing_names_its_value() {
        let base = serve(vec![route("/v", 200, "", b"1.2.3")]);
        let mut find = indexmap::IndexMap::new();
        find.insert(
            "file".to_owned(),
            Lookup {
                regex: Some("nothing-(here)".into()),
                ..Lookup::default()
            },
        );
        let source = UrlSource {
            url: "https://x.io/{file}".into(),
            version_url: Some(format!("{base}/v")),
            find,
            ..UrlSource::default()
        };
        let error = latest(&client().unwrap(), &source).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("found no value for 'file' at {base}/v")
        );
    }

    #[tokio::test]
    async fn a_download_is_checked_against_its_published_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"abc").unwrap();
        let sha256 = Checksum {
            algorithm: "sha256",
            hex: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        };
        verify(&path, &sha256, "a.txt").await.unwrap();
        let sha3 = Checksum {
            algorithm: "sha3_256",
            hex: "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532".into(),
        };
        verify(&path, &sha3, "a.txt").await.unwrap();

        let wrong = Checksum {
            algorithm: "sha256",
            hex: "00".into(),
        };
        let error = verify(&path, &wrong, "a.txt")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("a.txt does not match its published sha256: expected 00, got ba78"),
            "{error}"
        );
    }
}
