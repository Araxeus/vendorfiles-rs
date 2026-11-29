//! String templating and URL helpers.
//!
//! `{version}`, `{version.<count>}`, `{version:<joiner>}`, `{tag}` and `{url}` substitution
//! replaces every occurrence. `{vendorFolder}` and
//! `{release}/` replace the **first** occurrence only, because the reference implementation uses
//! JavaScript's `String.prototype.replace` with a string pattern.

// `{version}`, `{tag}`, `{url}`, `{release}/` and `{vendorFolder}` are config placeholders, not format arguments.
// `expect` rather than `allow`: if the last placeholder literal ever leaves this module, the
// exemption should go with it.
#![expect(clippy::literal_string_with_formatting_args)]

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use crate::error::{Result, VendorError};
use crate::model::Repository;

static GITHUB_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https?://(?:www\.)?github\.com/[^/]+/[^/]+$").expect("valid regex")
});

static REPO_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"github\.com/([^/]+)/([^/]+)").expect("valid regex"));

static DOTTED_NUMBERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+(?:\.\d+)+").expect("valid regex"));

/// `{version}`, `{version.<count>}` with the count captured, or `{version:<joiner>}` with the
/// joiner captured.
static VERSION_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{version(?:\.(\d+)|:([^{}]*))?\}").expect("valid regex"));

static OWNER_REPO_SHORTHAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^/]+/[^/]+$").expect("valid regex"));

/// Whether `url` is a bare `https://github.com/owner/repo` URL.
#[must_use]
pub fn is_github_url(url: &str) -> bool {
    GITHUB_URL.is_match(url)
}

/// Whether `source` is in `owner/repo` shorthand.
#[must_use]
pub fn is_owner_repo_shorthand(source: &str) -> bool {
    OWNER_REPO_SHORTHAND.is_match(source)
}

/// Extracts the owner and repository name from any URL containing `github.com/owner/repo`.
///
/// # Errors
///
/// Returns [`VendorError::InvalidGitHubUrl`] when the URL contains no `github.com/owner/repo`.
pub fn owner_and_name_from_repo_url(url: &str) -> Result<Repository> {
    let caps = REPO_PATH
        .captures(url)
        .ok_or_else(|| VendorError::InvalidGitHubUrl(url.to_owned()))?;
    Ok(Repository {
        owner: caps[1].to_owned(),
        name: caps[2].to_owned(),
    })
}

/// Strips every leading occurrence of `prefix`.
#[must_use]
pub fn trim_start_matches_str<'a>(mut s: &'a str, prefix: &str) -> &'a str {
    if prefix.is_empty() {
        return s;
    }
    while let Some(rest) = s.strip_prefix(prefix) {
        s = rest;
    }
    s
}

/// Strips every trailing occurrence of `suffix`.
#[must_use]
pub fn trim_end_matches_str<'a>(mut s: &'a str, suffix: &str) -> &'a str {
    if suffix.is_empty() {
        return s;
    }
    while let Some(rest) = s.strip_suffix(suffix) {
        s = rest;
    }
    s
}

/// The value substituted for `{version}`: the first dotted run of numbers in the tag, like
/// `2.16.60.2` or `26.06`, or the tag with leading `v`s stripped.
#[must_use]
pub fn version_token(version: &str) -> &str {
    DOTTED_NUMBERS
        .find(version)
        .map_or_else(|| trim_start_matches_str(version, "v"), |m| m.as_str())
}

/// The value substituted for `{version:<joiner>}`: the parts of [`version_token`] joined with
/// `joiner`.
///
/// A part is a run of letters or digits, so `.`, `-` and `_` all separate parts. `26.06` with
/// an empty joiner gives `2606`, and `1.86.0` with `_` gives `1_86_0`.
#[must_use]
pub fn joined_version(version: &str, joiner: &str) -> String {
    version_token(version)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(joiner)
}

/// The value substituted for `{version.<count>}`: [`version_token`] up to the end of its
/// `count`th part, or all of it when it has fewer.
///
/// Parts are runs of letters or digits, as for [`joined_version`], and the separators between
/// them stay as written. `5.3.0` with a count of 2 gives `5.3`, the form a `Blender5.3/` folder
/// takes, and `10-1-0-26` gives `10-1`.
#[must_use]
pub fn leading_version(version: &str, count: usize) -> String {
    let token = version_token(version);
    let mut parts = 0;
    let mut in_part = false;
    for (at, c) in token.char_indices() {
        let alphanumeric = c.is_alphanumeric();
        if in_part && !alphanumeric {
            parts += 1;
            if parts == count.max(1) {
                return token[..at].to_owned();
            }
        }
        in_part = alphanumeric;
    }
    token.to_owned()
}

/// Replaces every version placeholder in `path`.
///
/// `{version}` takes the version's numbers, `{version.<count>}` its first parts,
/// `{version:<joiner>}` its parts rejoined, and `{tag}` the version unchanged.
#[must_use]
pub fn replace_version(path: &str, version: &str) -> String {
    VERSION_PLACEHOLDER
        .replace_all(path, |caps: &regex::Captures<'_>| {
            if let Some(count) = caps.get(1) {
                return leading_version(version, count.as_str().parse().unwrap_or(usize::MAX));
            }
            caps.get(2).map_or_else(
                || version_token(version).to_owned(),
                |joiner| joined_version(version, joiner.as_str()),
            )
        })
        .replace("{tag}", version)
}

/// Replaces each `{name}` placeholder in `text` with the value found under that name.
#[must_use]
pub fn replace_values(text: &str, values: &indexmap::IndexMap<String, String>) -> String {
    values.iter().fold(text.to_owned(), |text, (name, value)| {
        text.replace(&format!("{{{name}}}"), value)
    })
}

/// Replaces every `{url}` placeholder in `input`.
#[must_use]
pub fn expand_url(input: &str, url: &str) -> String {
    input.replace("{url}", url)
}

/// Whether `s` is an `http://` or `https://` URL.
#[must_use]
pub fn is_http_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// A link a person can open for `url`: the URL itself, or its site when it still holds a
/// placeholder like `{version}`.
#[must_use]
pub fn browsable_url(url: &str) -> Cow<'_, str> {
    if !url.contains('{') {
        return Cow::Borrowed(url);
    }
    reqwest::Url::parse(url).map_or(Cow::Borrowed(url), |parsed| {
        Cow::Owned(format!("{}/", parsed.origin().ascii_serialization()))
    })
}

/// Whether `s` holds a `{version}`, `{version.<count>}`, `{version:<joiner>}` or `{tag}`
/// placeholder.
#[must_use]
pub fn uses_version(s: &str) -> bool {
    VERSION_PLACEHOLDER.is_match(s) || s.contains("{tag}")
}

/// Replaces the first `{vendorFolder}` placeholder in `path`.
#[must_use]
pub fn replace_vendor_folder(path: &str, vendor_folder: &str) -> String {
    path.replacen("{vendorFolder}", vendor_folder, 1)
}

/// Strips the leading `{release}/` marker, if present.
#[must_use]
pub fn strip_release_prefix(path: &str) -> String {
    path.replacen("{release}/", "", 1)
}

/// Whether `path` refers to a GitHub release asset rather than a repository file.
#[must_use]
pub fn is_release_path(path: &str) -> bool {
    path.starts_with("{release}/")
}

/// The final component of a path, with the platform's separator rules - matching Node's
/// `path.basename`, which the reference uses to derive default output names.
#[must_use]
pub fn basename(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        basename, browsable_url, expand_url, is_github_url, is_http_url, is_owner_repo_shorthand,
        joined_version, owner_and_name_from_repo_url, replace_version, strip_release_prefix,
        trim_end_matches_str, trim_start_matches_str, uses_version, version_token,
    };

    #[test]
    fn tag_is_the_version_unchanged() {
        assert_eq!(
            replace_version("raw/tag/{tag}/a.js", "v1.2.3-beta"),
            "raw/tag/v1.2.3-beta/a.js"
        );
        assert_eq!(
            replace_version("{version}-{tag}", "v1.2.3.4"),
            "1.2.3.4-v1.2.3.4"
        );
    }

    #[test]
    fn a_url_with_placeholders_links_to_its_site() {
        assert_eq!(
            browsable_url("https://x.io/dl/v{version}/a.zip"),
            "https://x.io/"
        );
        assert_eq!(
            browsable_url("https://github.com/a/b"),
            "https://github.com/a/b"
        );
        assert_eq!(browsable_url("not a url {tag}"), "not a url {tag}");
    }

    #[test]
    fn url_expands_everywhere() {
        assert_eq!(
            expand_url("{url}/a/{url}", "https://x.io"),
            "https://x.io/a/https://x.io"
        );
    }

    #[test]
    fn http_urls_and_version_placeholders_are_recognised() {
        assert!(is_http_url("https://x.io/a"));
        assert!(is_http_url("http://127.0.0.1:9/a"));
        assert!(!is_http_url("{release}/a.zip"));
        assert!(!is_http_url("ftp://x.io"));
        assert!(uses_version("v{version}.zip") && uses_version("{tag}") && !uses_version("{url}"));
    }

    #[test]
    fn github_url_matching_mirrors_the_reference_regex() {
        assert!(is_github_url("https://github.com/a/b"));
        assert!(is_github_url("http://www.github.com/a/b"));
        assert!(!is_github_url("https://github.com/a/b/c"));
        assert!(!is_github_url("https://gitlab.com/a/b"));
        assert!(!is_github_url("github.com/a/b"));
    }

    #[test]
    fn owner_and_name_are_extracted_from_any_github_url() {
        let repo = owner_and_name_from_repo_url("https://www.github.com/junegunn/fzf").unwrap();
        assert_eq!(repo.owner, "junegunn");
        assert_eq!(repo.name, "fzf");
        assert_eq!(
            owner_and_name_from_repo_url("nope")
                .unwrap_err()
                .to_string(),
            "Invalid GitHub URL: nope"
        );
    }

    #[test]
    fn a_count_keeps_the_leading_parts_of_the_version() {
        // Blender's folders hold `major.minor`, and GIMP's `v` and the same.
        assert_eq!(
            replace_version("Blender{version.2}/blender-{version}.zip", "v5.3.0"),
            "Blender5.3/blender-5.3.0.zip"
        );
        assert_eq!(replace_version("{version.1}", "26.06"), "26");
        // More parts than the version has gives all of them, and zero counts as one.
        assert_eq!(replace_version("{version.9}", "1.2"), "1.2");
        assert_eq!(replace_version("{version.0}", "1.2"), "1");
        assert!(uses_version("v{version.2}/"));
        // A joiner may hold a dot, which keeps `{version:.}` a joiner.
        assert_eq!(replace_version("{version:.}", "10-1"), "10.1");
        // Parts are counted as `{version:<joiner>}` counts them, and keep their separators.
        assert_eq!(replace_version("{version.2}", "10-1-0-26"), "10-1");
    }

    #[test]
    fn version_token_takes_the_first_dotted_run_of_numbers() {
        assert_eq!(version_token("v1.2.3"), "1.2.3");
        assert_eq!(version_token("1.2.3-alpha.1"), "1.2.3");
        assert_eq!(version_token("release-2.0.0-rc"), "2.0.0");
        assert_eq!(version_token("v2.16.60.2"), "2.16.60.2");
        assert_eq!(version_token("26.06"), "26.06");
        assert_eq!(version_token("jq-1.7"), "1.7");
        assert_eq!(version_token("curl-8_10_0"), "curl-8_10_0");
        assert_eq!(version_token("vvnightly"), "nightly");
        assert_eq!(version_token(""), "");
    }

    #[test]
    fn a_joiner_rejoins_the_version_parts() {
        assert_eq!(joined_version("10-1-0-26", "_"), "10_1_0_26");
        assert_eq!(joined_version("26.06", ""), "2606");
        assert_eq!(joined_version("v1.86.0", "_"), "1_86_0");
        assert_eq!(joined_version("3.12", ""), "312");
        assert_eq!(
            replace_version("7z{version:}-x64.exe", "26.06"),
            "7z2606-x64.exe"
        );
        assert_eq!(
            replace_version("boost_{version:_}.tar.gz/{version}", "boost-1.86.0"),
            "boost_1_86_0.tar.gz/1.86.0"
        );
        assert!(uses_version("python{version:}.zip"));
        assert!(!uses_version("{versions}"));
    }

    #[test]
    fn every_version_placeholder_is_replaced() {
        assert_eq!(
            replace_version("a-{version}/b-{version}.zip", "v1.2.3"),
            "a-1.2.3/b-1.2.3.zip"
        );
    }

    #[test]
    fn only_the_first_release_prefix_is_stripped() {
        assert_eq!(
            strip_release_prefix("{release}/x-{release}/y"),
            "x-{release}/y"
        );
    }

    #[test]
    fn trims_repeat_until_exhausted() {
        assert_eq!(trim_start_matches_str("vvv1.0", "v"), "1.0");
        assert_eq!(trim_end_matches_str("a...", "."), "a");
        assert_eq!(trim_start_matches_str("abc", ""), "abc");
    }

    #[test]
    fn basename_matches_node() {
        assert_eq!(basename("dist/coloris.min.js"), "coloris.min.js");
        assert_eq!(basename("LICENSE"), "LICENSE");
        assert_eq!(basename(""), "");
    }

    #[test]
    fn owner_repo_shorthand_is_recognised() {
        assert!(is_owner_repo_shorthand("Araxeus/vendorfiles"));
        assert!(!is_owner_repo_shorthand("vendorfiles"));
        assert!(!is_owner_repo_shorthand("a/b/c"));
    }
}
