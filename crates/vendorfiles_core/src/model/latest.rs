//! `latest`: how a `url` dependency finds its newest version.

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{Result, VendorError};
use crate::template::is_http_url;
use crate::url_source::page::VersionSelector;
use crate::url_source::{Lookup, UrlSource, is_git_url};

/// Where a `url` dependency's latest version comes from, written as `latest`.
///
/// A string is the page's URL. The object form adds how to read the version out of the page:
/// `regex` picks it out of text, `selector` picks the element that holds it, and `json` points at
/// a JSON value. `find` reads other values beside the version, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Latest {
    pub url: Option<String>,
    pub regex: Option<String>,
    pub selector: Option<String>,
    pub json: Option<String>,
    pub find: IndexMap<String, Lookup>,
}

/// The fields `latest` takes in its object form.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LatestFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    json: Option<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    find: IndexMap<String, Lookup>,
}

/// Placeholders vendor fills itself, which a found value may not take the name of.
const RESERVED_VALUE_NAMES: [&str; 9] = [
    "version",
    "value",
    "tag",
    "url",
    "release",
    "vendorFolder",
    "target",
    "ext",
    "exe",
];

impl Latest {
    /// The keys the object form takes.
    pub const KEYS: [&'static str; 5] = ["url", "regex", "selector", "json", "find"];

    /// The keys a `find` lookup takes.
    pub const LOOKUP_KEYS: [&'static str; 4] = ["url", "regex", "selector", "json"];

    /// The `latest` a resolved source was read from, or `None` when it has none.
    #[must_use]
    pub fn of(source: &UrlSource) -> Option<Self> {
        let latest = Self {
            url: source.version_url.clone(),
            regex: source.version_regex.clone(),
            selector: source.version_selector.clone(),
            json: source.version_json_pointer.clone(),
            find: source.find.clone(),
        };
        (latest != Self::default()).then_some(latest)
    }

    /// Fills each unset key from `defaults`.
    ///
    /// `selector` and `json` are one choice, so a default fills them only when neither is set.
    /// `find` gains each default lookup it doesn't name.
    pub(super) fn fill_from(&mut self, defaults: &Self) {
        if self.url.is_none() {
            self.url.clone_from(&defaults.url);
        }
        if self.regex.is_none() {
            self.regex.clone_from(&defaults.regex);
        }
        if self.selector.is_none() && self.json.is_none() {
            self.selector.clone_from(&defaults.selector);
            self.json.clone_from(&defaults.json);
        }
        for (key, lookup) in &defaults.find {
            self.find
                .entry(key.clone())
                .or_insert_with(|| lookup.clone());
        }
    }

    /// Clears each key whose value `defaults` already supplies.
    pub(super) fn strip(&mut self, defaults: &Self) {
        if self.url == defaults.url {
            self.url = None;
        }
        if self.regex == defaults.regex {
            self.regex = None;
        }
        if self.selector == defaults.selector && self.json == defaults.json {
            self.selector = None;
            self.json = None;
        }
        self.find
            .retain(|key, lookup| defaults.find.get(key) != Some(lookup));
    }

    /// The source a `url` dependency downloads from, with this as where its version comes from.
    #[must_use]
    pub fn source(&self, url: String) -> UrlSource {
        UrlSource {
            url,
            version_url: self.url.clone(),
            version_regex: self.regex.clone().filter(|r| !r.is_empty()),
            version_selector: self.selector.clone(),
            version_json_pointer: self.json.clone(),
            find: self.find.clone(),
            ..UrlSource::default()
        }
    }
}

impl Serialize for Latest {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self {
                url: Some(url),
                regex: None,
                selector: None,
                json: None,
                find,
            } if find.is_empty() => url.serialize(serializer),
            Self {
                url,
                regex,
                selector,
                json,
                find,
            } => LatestFields {
                url: url.clone(),
                regex: regex.clone(),
                selector: selector.clone(),
                json: json.clone(),
                find: find.clone(),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Latest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Url(String),
            Fields(LatestFields),
        }

        Ok(match Form::deserialize(deserializer)? {
            Form::Url(url) => Self {
                url: Some(url),
                ..Self::default()
            },
            Form::Fields(fields) => Self {
                url: fields.url,
                regex: fields.regex,
                selector: fields.selector,
                json: fields.json,
                find: fields.find,
            },
        })
    }
}

/// Checks the `find` lookups of a `url` dependency's `latest`.
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "`{url}` is a config placeholder"
)]
pub(super) fn validate_find(name: &str, latest: &Latest, version_url: Option<&str>) -> Result<()> {
    // A named group fills a placeholder too, so it may not take one vendor fills.
    if let Some(group) = latest
        .regex
        .as_deref()
        .and_then(|regex| fancy_regex::Regex::new(regex).ok())
        .and_then(|regex| {
            regex
                .capture_names()
                .flatten()
                .find(|group| {
                    !matches!(*group, "version" | "value") && RESERVED_VALUE_NAMES.contains(group)
                })
                .map(str::to_owned)
        })
    {
        return Err(VendorError::InvalidVersionRegexGroup {
            name: name.to_owned(),
            group,
        });
    }
    for (key, lookup) in &latest.find {
        let refuse = |reason: &str| {
            Err(VendorError::InvalidFindKey {
                name: name.to_owned(),
                key: key.clone(),
                reason: reason.to_owned(),
            })
        };
        let identifier = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !identifier {
            return refuse("is not a placeholder name. Use letters, digits and _");
        }
        if RESERVED_VALUE_NAMES.contains(&key.as_str()) {
            return refuse("is a placeholder vendor fills itself");
        }
        if let Some(url) = &lookup.url
            && !is_http_url(url)
            && !url.starts_with("{url}")
        {
            return refuse("has a url that is not http(s) and does not start with {url}");
        }
        if lookup.url.is_none() && version_url.is_none_or(is_git_url) {
            return refuse("needs a url, because 'latest' reads no page it could search");
        }
        if lookup
            .regex
            .as_deref()
            .is_some_and(|regex| fancy_regex::Regex::new(regex).is_err())
        {
            return refuse("has a regex that is not valid");
        }
        if lookup
            .selector
            .as_deref()
            .is_some_and(|selector| VersionSelector::parse(selector).is_none())
        {
            return refuse("has a selector that is not valid");
        }
        if lookup.selector.is_some() && lookup.json.is_some() {
            return refuse("sets both selector and json; keep one");
        }
    }
    Ok(())
}
