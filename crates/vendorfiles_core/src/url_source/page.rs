//! Reading a version out of a page: its whole body, one element, a JSON value, or a regex match.

use indexmap::IndexMap;
use scraper::{Html, Selector};

/// The version in `text`.
///
/// Without a regex the trimmed text is the version. With one, it is the group named `version`,
/// else capture group 1, or the whole match when the regex has no groups. Either way a version is non-empty and holds no
/// whitespace, so an HTML page or a sentence is never mistaken for one.
#[must_use]
pub fn extract_version(text: &str, regex: Option<&fancy_regex::Regex>) -> Option<String> {
    let found = match regex {
        None => text,
        Some(re) => {
            let captures = re.captures(text).ok()??;
            captures.get(main_group(re))?.as_str()
        }
    }
    .trim();
    (!found.is_empty() && !found.contains(char::is_whitespace)).then(|| found.to_owned())
}

/// The group that holds a regex's answer: the one named `version` or `value`, else group 1, or
/// the whole match when the regex has no groups.
fn main_group(re: &fancy_regex::Regex) -> usize {
    re.capture_names()
        .position(|name| matches!(name, Some("version" | "value")))
        .unwrap_or_else(|| usize::from(re.captures_len() > 1))
}

/// The named groups of `regex`'s first match in `text`, other than `version` and `value`.
///
/// They fill placeholders of the same names, so each one must be a usable value.
#[must_use]
pub fn named_values(text: &str, regex: &fancy_regex::Regex) -> IndexMap<String, String> {
    let Ok(Some(captures)) = regex.captures(text) else {
        return IndexMap::new();
    };
    regex
        .capture_names()
        .flatten()
        .filter(|name| !matches!(*name, "version" | "value"))
        .filter_map(|name| {
            let value = captures.name(name)?.as_str().trim();
            is_usable_value(value).then(|| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

/// Whether a found value can fill a placeholder: non-empty, one line with no spaces, and no
/// `..` that could climb out of a folder.
#[must_use]
pub fn is_usable_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 2048
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
        && !value.split(['/', '\\']).any(|part| part == "..")
}

/// The texts a version or value is read from: the whole body, the matched element's text and
/// then its HTML, or the JSON values at a pointer.
#[must_use]
pub fn texts(body: &str, selector: Option<&VersionSelector>, pointer: Option<&str>) -> Vec<String> {
    if let Some(pointer) = pointer {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
            return Vec::new();
        };
        let pointer = absolute_pointer(pointer);
        let found = select(&json, &pointer);
        return match found.as_slice() {
            [serde_json::Value::Array(items)] => items.iter().filter_map(scalar).collect(),
            _ => found.into_iter().filter_map(scalar).collect(),
        };
    }
    let Some(selector) = selector else {
        return vec![body.to_owned()];
    };
    let page = Html::parse_document(body);
    let Some(element) = page.select(&selector.css).next() else {
        return Vec::new();
    };
    if let Some(name) = &selector.attribute {
        return element
            .value()
            .attrs()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| vec![value.to_owned()])
            .unwrap_or_default();
    }
    vec![element.text().collect::<String>(), element.html()]
}

/// A value read out of `texts`, as a `find` lookup reads it.
///
/// Without a regex it is the first text, trimmed. With one, every match in every text counts,
/// each giving its `value` group, group 1 or the whole match. The match whose numbers are
/// highest wins, so `gimp-3.2.8-setup-2.exe` beats `gimp-3.2.8-setup-1.exe` and
/// `gimp-3.2.8-setup.exe`. Among equals the first wins.
#[must_use]
pub fn find_value(texts: &[String], regex: Option<&fancy_regex::Regex>) -> Option<String> {
    let Some(re) = regex else {
        return texts
            .first()
            .map(|text| text.trim().to_owned())
            .filter(|value| is_usable_value(value));
    };
    let group = main_group(re);
    let mut best: Option<(Vec<u64>, String)> = None;
    for text in texts {
        for captures in re.captures_iter(text).flatten() {
            let Some(found) = captures.get(group) else {
                continue;
            };
            let value = found.as_str().trim();
            if !is_usable_value(value) {
                continue;
            }
            let rank = digit_runs(value);
            if best.as_ref().is_none_or(|(top, _)| rank > *top) {
                best = Some((rank, value.to_owned()));
            }
        }
    }
    best.map(|(_, value)| value)
}

/// The runs of digits in `text`, as numbers. A longer list outranks its own prefix.
fn digit_runs(text: &str) -> Vec<u64> {
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|run| !run.is_empty())
        .map(|run| run.parse().unwrap_or(u64::MAX))
        .collect()
}

/// A parsed `latest.selector`: a CSS selector, and the attribute to read when it ends in
/// `::attr(name)`, as Scrapy writes it.
#[derive(Debug)]
pub struct VersionSelector {
    css: Selector,
    attribute: Option<String>,
}

impl VersionSelector {
    /// Parses `text`, or `None` when it is not a valid selector.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (css, attribute) = match text
            .strip_suffix(')')
            .and_then(|rest| rest.rsplit_once("::attr("))
        {
            Some((css, name)) => {
                let name = name.trim();
                if name.is_empty() || name.contains(char::is_whitespace) {
                    return None;
                }
                (css, Some(name.to_owned()))
            }
            None => (text, None),
        };
        let css = Selector::parse(css).ok()?;
        Some(Self { css, attribute })
    }
}

/// The version in a page body, per `latest.selector` and `latest.regex`.
///
/// With a selector, the first matching element's text is searched. A regex that finds nothing
/// there also tries the element's HTML, which reaches versions kept in attributes, like
/// `<a href="/dl/v1.2.3">`. A selector ending in `::attr(name)` reads that attribute instead.
#[must_use]
pub fn find_version(
    body: &str,
    selector: Option<&VersionSelector>,
    regex: Option<&fancy_regex::Regex>,
) -> Option<String> {
    let Some(selector) = selector else {
        return extract_version(body, regex);
    };
    let page = Html::parse_document(body);
    let element = page.select(&selector.css).next()?;

    // The HTML parser lowercases attribute names, so `Version` is matched in any case.
    if let Some(name) = &selector.attribute {
        let (_, value) = element
            .value()
            .attrs()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        return extract_version(value, regex);
    }
    let text = element.text().collect::<String>();
    extract_version(&text, regex)
        .or_else(|| regex.and_then(|_| extract_version(&element.html(), regex)))
}

/// The version at `pointer` in a JSON body, per `latest.json` and `latest.regex`.
///
/// A string or number there is read like a page's text. An array is a list of versions, and the
/// latest one wins, ranked like the tags of a `.git` `latest`. There `latest.regex` says
/// which versions count, and a capture group in it says which part of each one is the version.
///
/// A `*` segment stands for every item of an array or value of an object, so `/*/version`
/// gathers each entry's version into one list.
#[must_use]
pub fn find_json_version(
    body: &str,
    pointer: &str,
    regex: Option<&fancy_regex::Regex>,
) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;

    let pointer = absolute_pointer(pointer);
    let found = select(&json, &pointer);
    let list = match found.as_slice() {
        [serde_json::Value::Array(items)] => items.iter().collect(),
        [single] if !pointer.split('/').any(|segment| segment == "*") => {
            return extract_version(&scalar(single)?, regex);
        }
        _ => found,
    };
    let captured = regex.filter(|re| re.captures_len() > 1);
    let versions: Vec<String> = list
        .into_iter()
        .filter_map(scalar)
        .filter_map(|entry| match captured {
            Some(_) => extract_version(&entry, captured),
            None => Some(entry),
        })
        .filter(|version| super::is_plausible_version(version))
        .collect();
    super::tags::latest_tag(&versions, if captured.is_some() { None } else { regex })
}

/// `pointer` with its leading `/`, which is optional, so `latest_version` reads that top-level key.
fn absolute_pointer(pointer: &str) -> String {
    if pointer.is_empty() || pointer.starts_with('/') {
        pointer.to_owned()
    } else {
        format!("/{pointer}")
    }
}

/// The values `pointer` reaches in `json`, where a `*` segment reaches every child.
fn select<'a>(json: &'a serde_json::Value, pointer: &str) -> Vec<&'a serde_json::Value> {
    let mut found = vec![json];
    for segment in pointer.split('/').skip(1) {
        found = found
            .into_iter()
            .flat_map(|value| -> Vec<&serde_json::Value> {
                match (segment, value) {
                    ("*", serde_json::Value::Array(items)) => items.iter().collect(),
                    ("*", serde_json::Value::Object(map)) => map.values().collect(),
                    _ => value.pointer(&format!("/{segment}")).into_iter().collect(),
                }
            })
            .collect();
    }
    found
}

/// A JSON string or number as text.
fn scalar(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        VersionSelector, extract_version, find_json_version, find_value, find_version,
        named_values, texts,
    };

    fn re(text: &str) -> fancy_regex::Regex {
        fancy_regex::Regex::new(text).unwrap()
    }

    #[test]
    fn named_groups_become_values_and_a_version_group_is_the_version() {
        // sqlite's download page, one line of its machine-readable block.
        let line = "PRODUCT,3.54.1,2026/sqlite-tools-win-x64-3540100.zip,4324601,555635de";
        let regex = re(
            r"PRODUCT,(?<version>[\d.]+),(?<path>\d{4}/sqlite-tools-win-x64-\d+\.zip),\d+,(?<sha3_256>\w+)",
        );
        assert_eq!(
            extract_version(line, Some(&regex)).as_deref(),
            Some("3.54.1")
        );
        let values = named_values(line, &regex);
        assert_eq!(values["path"], "2026/sqlite-tools-win-x64-3540100.zip");
        assert_eq!(values["sha3_256"], "555635de");
        assert!(!values.contains_key("version"));
    }

    #[test]
    fn a_value_with_spaces_or_a_parent_folder_is_not_used() {
        let regex = re(r"v=(?<a>[^;]*);");
        assert!(named_values("v=../x;", &regex).is_empty());
        assert!(named_values("v=a b;", &regex).is_empty());
        assert_eq!(named_values("v=a..b;", &regex)["a"], "a..b");
    }

    #[test]
    fn the_match_with_the_highest_numbers_wins() {
        let listing = vec![
            r#"<a href="gimp-3.2.8-setup.exe">"#.to_owned(),
            r#"<a href="gimp-3.2.8-setup-2.exe"> <a href="gimp-3.2.8-setup-1.exe">"#.to_owned(),
            r#"<a href="gimp-3.2.6-setup-9.exe">"#.to_owned(),
        ];
        assert_eq!(
            find_value(
                &listing,
                Some(&re(r#"href="(gimp-[^"]+-setup[^"]*\.exe)""#))
            )
            .as_deref(),
            Some("gimp-3.2.8-setup-2.exe")
        );
        assert_eq!(
            find_value(&[" plain ".to_owned()], None).as_deref(),
            Some("plain")
        );
    }

    #[test]
    fn texts_come_from_json_a_selector_or_the_body() {
        let json = r#"{"STABLE":[{"windows":[{"filename":"gimp-3.2.8-setup.exe"}]}]}"#;
        assert_eq!(
            texts(json, None, Some("STABLE/0/windows/0/filename")),
            ["gimp-3.2.8-setup.exe"]
        );
        assert_eq!(texts(r#"{"v":["1","2"]}"#, None, Some("/v")), ["1", "2"]);
        let page = r#"<p id="f" data-x="y">a.zip</p>"#;
        assert_eq!(
            texts(page, Some(&VersionSelector::parse("#f").unwrap()), None)[0],
            "a.zip"
        );
        assert_eq!(
            texts(
                page,
                Some(&VersionSelector::parse("#f::attr(data-x)").unwrap()),
                None
            ),
            ["y"]
        );
        assert_eq!(texts("body", None, None), ["body"]);
    }

    #[test]
    fn a_plain_body_is_the_version() {
        assert_eq!(
            extract_version("  v1.2.3\n", None).as_deref(),
            Some("v1.2.3")
        );
    }

    #[test]
    fn a_page_without_a_regex_is_not_a_version() {
        assert_eq!(
            extract_version("<html>\n<body>404</body>\n</html>", None),
            None
        );
        assert_eq!(extract_version("1.2.3 (stable)", None), None);
        assert_eq!(extract_version("   ", None), None);
    }

    #[test]
    fn a_regex_takes_group_one_or_the_whole_match() {
        let grouped = fancy_regex::Regex::new(r"v(\d+\.\d+\.\d+)").unwrap();
        assert_eq!(
            extract_version("Release v3.4.5 notes", Some(&grouped)).as_deref(),
            Some("3.4.5")
        );
        let bare = fancy_regex::Regex::new(r"\d+\.\d+").unwrap();
        assert_eq!(
            extract_version("build 7.1 ok", Some(&bare)).as_deref(),
            Some("7.1")
        );
        assert_eq!(extract_version("nothing here", Some(&bare)), None);
    }

    fn sel(css: &str) -> VersionSelector {
        VersionSelector::parse(css).unwrap()
    }

    #[test]
    fn a_selector_picks_the_first_matching_element_text() {
        let page = r#"<ul class="rel"><li><h2>v1.2.3</h2></li><li><h2>v1.2.2</h2></li></ul>"#;
        assert_eq!(
            find_version(page, Some(&sel("ul.rel > li h2")), None).as_deref(),
            Some("v1.2.3")
        );
        assert_eq!(
            find_version(page, Some(&sel("li:nth-child(2) h2")), None).as_deref(),
            Some("v1.2.2")
        );
        assert_eq!(find_version(page, Some(&sel("h3")), None), None);
    }

    #[test]
    fn a_regex_reads_the_selected_text_then_its_html() {
        let page =
            r#"<h2>v1.2.3 <small>stable</small></h2><a class="dl" href="/dl/v4.5.6">Download</a>"#;
        let re = fancy_regex::Regex::new(r"v(\d+\.\d+\.\d+)").unwrap();
        assert_eq!(find_version(page, Some(&sel("h2")), None), None);
        assert_eq!(
            find_version(page, Some(&sel("h2")), Some(&re)).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            find_version(page, Some(&sel("a.dl")), Some(&re)).as_deref(),
            Some("4.5.6")
        );
    }

    #[test]
    fn attr_reads_an_attribute_of_the_selected_element() {
        let manifest = r#"<?xml version="1.0" encoding="utf-8"?>
<PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011">
  <Metadata>
    <Identity Language="en-US" Id="github-vscode-theme" Version="6.3.5" Publisher="GitHub" />
    <DisplayName>GitHub Theme 7.0.0</DisplayName>
  </Metadata>
</PackageManifest>"#;
        assert_eq!(
            find_version(manifest, Some(&sel("Identity::attr(Version)")), None).as_deref(),
            Some("6.3.5")
        );
        assert_eq!(
            find_version(manifest, Some(&sel("Identity::attr(Missing)")), None),
            None
        );
        let page = r#"<a class="dl" href="/download/v4.5.6/tool.zip">Download</a>"#;
        let re = fancy_regex::Regex::new(r"v(\d+\.\d+\.\d+)").unwrap();
        assert_eq!(
            find_version(page, Some(&sel("a.dl::attr(href)")), Some(&re)).as_deref(),
            Some("4.5.6")
        );
    }

    #[test]
    fn a_selector_parses_with_or_without_attr() {
        assert!(VersionSelector::parse("Identity::attr(Version)").is_some());
        assert!(VersionSelector::parse(" meta[name=v]::attr( content ) ").is_some());
        assert!(VersionSelector::parse("h2").is_some());
        for bad in [
            "::attr(Version)",
            "h2::attr()",
            "h2::attr(a b)",
            "h2[",
            "h2::attr(x",
        ] {
            assert!(VersionSelector::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_pointer_reads_one_json_value() {
        let search = r#"{"totalHits":1,"data":[{"id":"pkg","version":"23.1.5","versions":[{"version":"8.0.0"}]}]}"#;
        assert_eq!(
            find_json_version(search, "/data/0/version", None).as_deref(),
            Some("23.1.5")
        );
        assert_eq!(
            find_json_version(r#"{"v":"Release v1.2.3"}"#, "/v", None),
            None
        );
        let re = fancy_regex::Regex::new(r"v(\d+\.\d+\.\d+)").unwrap();
        assert_eq!(
            find_json_version(r#"{"v":"Release v1.2.3"}"#, "/v", Some(&re)).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(
            find_json_version(r#"{"build":42}"#, "/build", None).as_deref(),
            Some("42")
        );
        assert_eq!(
            find_json_version(search, "data/0/version", None).as_deref(),
            Some("23.1.5")
        );
        assert_eq!(
            find_json_version(r#"{"latest_version":"3.2.1"}"#, "latest_version", None).as_deref(),
            Some("3.2.1")
        );
    }

    #[test]
    fn a_pointer_to_a_list_picks_the_latest_stable_version() {
        let index =
            r#"{"versions":["8.0.0","18.1.3","18.1.3.2","23.1.5","24.0.0-preview.1","9.0.0"]}"#;
        assert_eq!(
            find_json_version(index, "/versions", None).as_deref(),
            Some("23.1.5")
        );
        assert_eq!(
            find_json_version(r#"["v1.9.0","v1.10.0"]"#, "", None).as_deref(),
            Some("v1.10.0")
        );
        let re = fancy_regex::Regex::new(r"^18\.").unwrap();
        assert_eq!(
            find_json_version(index, "/versions", Some(&re)).as_deref(),
            Some("18.1.3.2")
        );
    }

    #[test]
    fn a_capture_group_takes_the_version_out_of_each_entry() {
        // python-build-standalone names every Python line in one release.
        let release = r#"{"assets":[
            {"name":"cpython-3.14.10+20261124-x86_64-pc-windows-msvc-install_only.tar.gz"},
            {"name":"cpython-3.15.2+20261124-x86_64-pc-windows-msvc-install_only.tar.gz"},
            {"name":"cpython-3.15.2+20261124-x86_64-unknown-linux-gnu-install_only.tar.gz"},
            {"name":"cpython-3.16.0a2+20261124-x86_64-pc-windows-msvc-install_only.tar.gz"}
        ]}"#;
        let re = fancy_regex::Regex::new(
            r"^cpython-(\d+\.\d+\.\d+\+\d+)-x86_64-pc-windows-msvc-install_only\.tar\.gz$",
        )
        .unwrap();
        assert_eq!(
            find_json_version(release, "/assets/*/name", Some(&re)).as_deref(),
            Some("3.15.2+20261124")
        );
    }

    #[test]
    fn a_wildcard_gathers_a_version_from_every_entry() {
        let zig = r#"{"master":{"version":"0.18.0-dev.1+abc"},"0.17.1":{"version":"0.17.1"},"0.9.1":{"version":"0.9.1"}}"#;
        assert_eq!(
            find_json_version(zig, "/*/version", None).as_deref(),
            Some("0.17.1")
        );
        let go = r#"[{"version":"go1.26.11"},{"version":"go1.27.4"},{"version":"go1.28rc1"}]"#;
        assert_eq!(
            find_json_version(go, "/*/version", None).as_deref(),
            Some("go1.27.4")
        );
        let nested = r#"{"releases":[{"v":"1.0.0"},{"v":"1.1.0"},{"nope":true}]}"#;
        assert_eq!(
            find_json_version(nested, "/releases/*/v", None).as_deref(),
            Some("1.1.0")
        );
        assert_eq!(
            find_json_version(r#"{"only":{"version":"2.0.0"}}"#, "/*/version", None).as_deref(),
            Some("2.0.0")
        );
    }

    #[test]
    fn a_pointer_that_finds_nothing_usable_is_a_miss() {
        assert_eq!(find_json_version("<html></html>", "/v", None), None);
        assert_eq!(find_json_version(r#"{"v":"1.0"}"#, "/w", None), None);
        assert_eq!(find_json_version(r#"{"v":{"x":"1.0"}}"#, "/v", None), None);
        assert_eq!(
            find_json_version(r#"{"v":{"x":"1.0"}}"#, "/v/*/y", None),
            None
        );
        assert_eq!(
            find_json_version(r#"{"v":["../x","{}"]}"#, "/v", None),
            None
        );
    }
}
