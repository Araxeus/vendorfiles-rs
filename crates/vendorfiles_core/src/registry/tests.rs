// `{target}`, `{ext}` and `{release}` are registry placeholders, read by our own
// expander rather than by `format!`.
#![expect(clippy::literal_string_with_formatting_args, reason = "placeholders")]

use super::Registry;
use crate::model::FileEntry;
use crate::ops::fetch::archive_name;
use crate::selection::pick_asset;
use crate::template::{is_http_url, replace_version, strip_release_prefix};
use crate::url_source::{UrlSource, fetch, latest};

const REGISTRY: &str = r#"
version: 1
programs:
  fd:
    aliases: [fdfind, fd-find]
    repository: https://github.com/sharkdp/fd
    asset: "{release}/fd-v{version}-{target}{ext}"
    member: "fd-v{version}-{target}/fd{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
      macos-aarch64: aarch64-apple-darwin
      linux-x86_64: x86_64-unknown-linux-gnu
  rg:
    repository: https://github.com/BurntSushi/ripgrep
    asset: "{release}/ripgrep-{version}-{target}{ext}"
    member: "ripgrep-{version}-{target}/rg{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
      macos-aarch64: aarch64-apple-darwin
      linux-x86_64: x86_64-unknown-linux-gnu
"#;

#[test]
fn a_newer_registry_says_to_update_even_with_unknown_fields() {
    let text = "version: 99
programs:
  x:
    newField: 1
    repository: https://github.com/a/b
";
    let error = Registry::parse(text).unwrap_err();
    assert!(
        matches!(
            error,
            crate::error::VendorError::RegistryTooNew { found: 99, .. }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn storing_the_cache_leaves_no_half_written_file() {
    // Written via a sibling and renamed, so an interrupted write cannot leave a corrupt copy
    // wearing a fresh timestamp - which nothing would re-fetch for a day.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("registry.yml");
    let tag = dir.path().join("registry.etag");

    super::store(dir.path(), &file, &tag, "version: 1\n", Some("\"abc\"")).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "version: 1\n");
    assert_eq!(std::fs::read_to_string(&tag).unwrap(), "\"abc\"");

    let leftovers: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
        .filter(|name| name.contains("writing"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging file left behind: {leftovers:?}"
    );

    // An absent `ETag` clears the old one rather than leaving a stale match behind.
    super::store(dir.path(), &file, &tag, "version: 1\n", None).await;
    assert!(!tag.exists());
}

#[test]
fn a_variant_fills_its_files_and_is_checked() {
    let registry = Registry::parse(
            r#"
version: 3
programs:
  nerd-font:
    repository: https://github.com/ryanoasis/nerd-fonts
    variants:
      example: JetBrainsMono
      flavors: { "": NerdFont, Mono: NerdFontMono }
    asset: "{release}/{variant}.tar.xz"
    member: ["{variant}{flavor}-*.ttf"]
    install: font
    targets: { linux-x86_64: x, windows-x86_64: x, macos-aarch64: x, macos-x86_64: x, linux-aarch64: x, windows-aarch64: x }
  plain:
    repository: https://github.com/a/b
    asset: "{release}/b"
    targets: { linux-x86_64: x, windows-x86_64: x, macos-aarch64: x, macos-x86_64: x, linux-aarch64: x, windows-aarch64: x }
"#,
        )
        .unwrap();
    let entry = registry.entry("nerd-font:FiraCode/Mono").unwrap().unwrap();
    assert_eq!(entry.name, "nerd-font");
    assert_eq!(entry.variant.as_deref(), Some("FiraCode/Mono"));
    let text = serde_json::to_string(&entry.files).unwrap();
    assert!(text.contains("{release}/FiraCode.tar.xz"), "{text}");
    assert!(text.contains("FiraCodeNerdFontMono-*.ttf"), "{text}");

    let message = |name: &str| registry.entry(name).unwrap_err().to_string();
    assert_eq!(
        message("nerd-font"),
        "'nerd-font' needs a variant, like 'nerd-font:JetBrainsMono'"
    );
    assert_eq!(
        message("nerd-font:FiraCode/Bold"),
        "'nerd-font' has no flavor 'Bold'. It takes 'FiraCode/Mono'"
    );
    assert!(message("nerd-font:../x").contains("does not name a variant"));
    assert_eq!(
        message("plain:x"),
        "'plain' has no variants, so 'plain:x' names nothing. Use 'plain'"
    );
}

#[test]
fn marking_the_cache_current_does_not_touch_its_contents() {
    // The old implementation rewrote the file to move its timestamp, risking the very
    // corruption it was trying to avoid.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("registry.yml");
    std::fs::write(&file, "version: 1\nprograms: {}\n").unwrap();
    let before = std::fs::metadata(&file).unwrap().modified().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    super::touch(&file).expect("touchable");

    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "version: 1\nprograms: {}\n"
    );
    assert!(std::fs::metadata(&file).unwrap().modified().unwrap() >= before);
}

#[tokio::test]
async fn a_fetched_registry_that_does_not_parse_leaves_the_last_good_copy_and_etag() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("registry.yml");
    let tag = dir.path().join("registry.etag");
    std::fs::write(&file, REGISTRY).unwrap();
    std::fs::write(&tag, "\"good\"").unwrap();

    let registry = super::accept(
        dir.path(),
        &file,
        &tag,
        "not: [a, registry",
        Some("\"bad\""),
    )
    .await
    .expect("the last good copy is used");
    assert!(registry.find("fd").is_some());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), REGISTRY);
    assert_eq!(std::fs::read_to_string(&tag).unwrap(), "\"good\"");

    // A registry that parses replaces both.
    super::accept(
        dir.path(),
        &file,
        &tag,
        "version: 1\nprograms: {}\n",
        Some("\"new\""),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "version: 1\nprograms: {}\n"
    );
    assert_eq!(std::fs::read_to_string(&tag).unwrap(), "\"new\"");
}

#[tokio::test]
async fn a_registry_that_does_not_parse_with_nothing_cached_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("registry.yml");
    let tag = dir.path().join("registry.etag");
    assert!(
        super::accept(dir.path(), &file, &tag, "not: [a", None)
            .await
            .is_err()
    );
    assert!(!file.exists());
}

#[test]
fn a_name_resolves_to_itself() {
    let registry = Registry::parse(REGISTRY).unwrap();
    let (canonical, _) = registry.find("fd").expect("fd is known");
    assert_eq!(canonical, "fd");
}

#[test]
fn an_alias_resolves_to_the_canonical_name() {
    // The whole point of the feature: `vendor add fdfind` keys the entry `fd`.
    let registry = Registry::parse(REGISTRY).unwrap();
    for alias in ["fdfind", "fd-find"] {
        let (canonical, _) = registry.find(alias).expect("alias is known");
        assert_eq!(canonical, "fd", "for {alias}");
    }
}

#[test]
fn an_unknown_name_is_a_miss_rather_than_an_error() {
    // `install` falls through to its GitHub search, so this must not be fatal.
    let registry = Registry::parse(REGISTRY).unwrap();
    assert!(registry.find("nothing-like-this").is_none());
    assert!(registry.entry("nothing-like-this").unwrap().is_none());
}

#[test]
fn a_registry_from_a_newer_vendor_is_refused_with_a_readable_reason() {
    let error = Registry::parse("version: 99\nprograms: {}\n").unwrap_err();
    let message = error.to_string();
    assert!(message.contains("99"), "{message}");
    assert!(
        message.contains(&super::schema::SUPPORTED_VERSION.to_string()),
        "{message}"
    );
}

#[test]
fn text_that_is_not_a_registry_is_refused() {
    assert!(Registry::parse("this is not: [a, registry").is_err());
    assert!(
        Registry::parse("programs: {}\n").is_err(),
        "version required"
    );
}

/// The registry this repository ships, which is what `vendor add` fetches.
fn shipped() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../registry.yml")
        .canonicalize()
        .expect("registry.yml sits at the repository root");
    std::fs::read_to_string(path).expect("readable")
}

#[test]
fn the_shipped_registry_resolves_for_every_host_it_claims() {
    // The gate that makes pull requests against `registry.yml` safe to accept: a typo in a
    // macOS entry fails here even when the test runs on Linux.
    let registry = Registry::parse(&shipped()).expect("the shipped registry parses");
    let mut checked = 0;
    for name in registry.names() {
        let (canonical, program) = registry.find(name).expect("just listed");
        let on_github = program
            .repository
            .as_deref()
            .is_some_and(|repository| repository.starts_with("https://github.com/"));
        let on_the_web = program.url.as_deref().is_some_and(is_http_url);
        assert!(
            on_github || on_the_web,
            "{canonical}: needs a GitHub 'repository' or an http(s) 'url', found '{}'",
            program.link()
        );
        assert!(
            !program.targets.is_empty() || program.path.is_some(),
            "{canonical}: needs either 'targets' or a repository 'path'"
        );
        if program.path.is_some() {
            // Platform-independent: resolved once, with no host to choose.
            super::resolve::for_host(canonical, program, "any")
                .unwrap_or_else(|error| panic!("{canonical}: {error}"));
            checked += 1;
            continue;
        }
        for host in program.targets.keys() {
            let entry = super::resolve::example_for_host(canonical, program, host)
                .unwrap_or_else(|error| panic!("{canonical} for {host}: {error}"));
            let named = assets(&entry);
            assert!(
                !named.is_empty(),
                "{canonical} for {host}: names no asset to fetch"
            );
            for (asset, target) in named {
                // A `url` program's assets are URLs, which `for_host` already checked.
                assert!(
                    on_the_web || asset.starts_with("{release}/"),
                    "{canonical} for {host}: assets need the {{release}}/ prefix, found {asset}"
                );
                assert!(
                    !asset.contains("{target}") && !asset.contains("{ext}"),
                    "{canonical} for {host}: host placeholders should be expanded, found {asset}"
                );
                // An entry that names a member is extracted, so the asset has to be a
                // container the extractor reads. This is what catches a `.tar.xz`
                // release, which looks reasonable and cannot be opened. A URL often has no
                // extension at all, so a `url` program is left to the live members check.
                if !on_the_web && matches!(target, crate::model::FileTarget::ExtractMap(_)) {
                    const CONTAINERS: [&str; 18] = [
                        ".zip", ".tar", ".tgz", ".gz", ".txz", ".xz", ".tbz", ".tbz2", ".bz2",
                        ".tzst", ".zst", ".br", ".7z", ".rar", ".crx", ".xpi", ".deb", ".rpm",
                    ];
                    assert!(
                        CONTAINERS.iter().any(|ext| asset.ends_with(ext)),
                        "{canonical} for {host}: '{asset}' names a member, so it must be one of \
                         {CONTAINERS:?}"
                    );
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "the registry should not be empty");
}

/// Every asset a resolved entry names, with what it does with each.
///
/// A host may name more than one - an archive holding the program beside a loose file it reads
/// - so nothing here may stop at the first.
fn assets(entry: &super::Entry) -> Vec<(&String, &crate::model::FileTarget)> {
    entry
        .files
        .iter()
        .filter_map(|file| match file {
            FileEntry::Mapped(mapped) => Some(mapped.iter()),
            // Only a repository `path` resolves to one, and those never reach here.
            FileEntry::Simple(_) => None,
        })
        .flatten()
        .collect()
}

/// Every entry, checked against the release GitHub actually publishes.
///
/// Ignored by default because it needs the network. The offline gate above proves an entry is
/// *well formed*; only this proves the asset it names still exists. Run it with
/// `cargo test -p vendorfiles_core --lib registry -- --ignored --nocapture`, which is what the
/// `registry` workflow does whenever `registry.yml` changes.
///
/// This checks asset *names* only, for every host: reading inside each one would mean
/// downloading every asset for every platform, which is gigabytes. Members are checked by
/// [`the_shipped_registry_names_members_that_exist`] instead, on one platform per entry.
#[tokio::test]
#[ignore = "queries the GitHub API"]
async fn the_shipped_registry_names_assets_that_exist() {
    use crate::model::FileTarget;
    use crate::template::owner_and_name_from_repo_url;

    let text = shipped();
    let registry = Registry::parse(&text).expect("the shipped registry parses");
    let allowed = allowed_missing(&text);
    let unchanged = unchanged_since_base(&text);
    let github =
        crate::GitHubClient::new(crate::auth::resolve_token()).expect("a client, token or not");
    let mut problems: Vec<String> = Vec::new();
    let mut checked = 0_usize;

    for name in registry.names() {
        let (canonical, program) = registry.find(name).expect("just listed");
        if program.path.is_some() || unchanged.contains(canonical) {
            continue; // A repository file, not a release, or an entry the base already checked.
        }
        if program.url.is_some() {
            checked += url_assets_exist(&github, canonical, program, &mut problems).await;
            continue;
        }
        let repository = program.repository.as_deref().expect("a GitHub program");
        let repo = owner_and_name_from_repo_url(repository).expect("a GitHub URL");
        let release = match github
            .latest_release(&repo, program.release_regex.as_deref())
            .await
        {
            Ok(release) => release,
            Err(error) => {
                problems.push(format!("{canonical}: no usable release ({error})"));
                continue;
            }
        };
        let published: Vec<&str> = release.assets.iter().map(|a| a.name.as_str()).collect();

        for host in program.targets.keys() {
            if allowed.contains(&(
                canonical.to_owned(),
                release.tag_name.clone(),
                host.to_owned(),
            )) {
                println!(
                    "{canonical} for {host}: allowed missing in {}",
                    release.tag_name
                );
                continue;
            }
            let entry = match super::resolve::example_for_host(canonical, program, host) {
                Ok(entry) => entry,
                Err(error) => {
                    problems.push(format!("{canonical} for {host}: {error}"));
                    continue;
                }
            };
            for (asset, target) in assets(&entry) {
                // The same substitution the install path performs, so this checks the real
                // name.
                let wanted = strip_release_prefix(&replace_version(asset, &release.tag_name));
                match pick_asset(&published, |name| name, &wanted) {
                    Ok(_) => checked += 1,
                    Err(matches) if matches.is_empty() => problems.push(format!(
                        "{canonical} for {host}: '{wanted}' is not in {} - published: {}",
                        release.tag_name,
                        published.join(", ")
                    )),
                    Err(matches) => problems.push(format!(
                        "{canonical} for {host}: '{wanted}' matches {} assets in {}: {}",
                        matches.len(),
                        release.tag_name,
                        matches.join(", ")
                    )),
                }
                // A bare binary has no member to look inside, so nothing more to say about it.
                let _ = matches!(target, FileTarget::Rename(_));
            }
        }
    }

    assert!(
        problems.is_empty(),
        "{} asset(s) verified, {} problem(s):\n  {}",
        checked,
        problems.len(),
        problems.join("\n  ")
    );
    println!("verified {checked} asset names against live releases");
}

/// The version a `url` program resolves to, as an install would resolve it, with its source
/// holding the values found alongside.
async fn url_version(
    github: &crate::GitHubClient,
    canonical: &str,
    program: &super::schema::Program,
    problems: &mut Vec<String>,
) -> Option<(String, UrlSource)> {
    let mut source = program
        .latest
        .clone()
        .unwrap_or_default()
        .source(program.url.clone().unwrap_or_default());
    match latest(github.http(), &source).await {
        Ok(found) => {
            let found = found.unwrap_or_default();
            source.values = found.values;
            Some((found.version, source))
        }
        Err(error) => {
            problems.push(format!("{canonical}: no usable version ({error})"));
            None
        }
    }
}

/// Requests every asset of a `url` program on every host, and counts the ones that answer.
///
/// Each answer is dropped unread: a 2xx is the whole question.
async fn url_assets_exist(
    github: &crate::GitHubClient,
    canonical: &str,
    program: &super::schema::Program,
    problems: &mut Vec<String>,
) -> usize {
    let Some((version, source)) = url_version(github, canonical, program, problems).await else {
        return 0;
    };
    let mut checked = 0;
    for host in program.targets.keys() {
        let entry = match super::resolve::example_for_host(canonical, program, host) {
            Ok(entry) => entry,
            Err(error) => {
                problems.push(format!("{canonical} for {host}: {error}"));
                continue;
            }
        };
        for (asset, _) in assets(&entry) {
            let wanted = source.download_url(asset, &version);
            match fetch(github.http(), &wanted).await {
                Ok(_) => checked += 1,
                Err(error) => {
                    problems.push(format!("{canonical} for {host}: {wanted}: {error}"));
                }
            }
        }
    }
    checked
}

/// One archive an entry names, with the members it claims are inside it.
type Archive = (String, indexmap::IndexMap<String, String>);

/// Starts downloading one archive at `tag`, as an install would: a release asset of `repo`,
/// or a URL for a `url` program. Returns the name to save it under, with the response.
async fn fetch_archive(
    github: &crate::GitHubClient,
    program: &super::schema::Program,
    repo: Option<&crate::Repository>,
    source: &UrlSource,
    asset: &str,
    tag: &str,
) -> (String, crate::Result<reqwest::Response>) {
    if let Some(repo) = repo {
        let asset_name = strip_release_prefix(&replace_version(asset, tag));
        let release_regex = program.release_regex.as_deref();
        let asset_name = match github
            .release_asset_name(repo, &asset_name, tag, release_regex)
            .await
        {
            Ok(resolved) => resolved,
            Err(error) => return (asset_name, Err(error)),
        };
        let response = github
            .download_release_asset(repo, &asset_name, tag, program.release_regex.as_deref())
            .await;
        return (asset_name, response);
    }
    let url = source.download_url(asset, tag);
    // Named after where the URL lands, as the install path names it.
    let response = fetch(github.http(), &url).await;
    let landed = response.as_ref().map_or(url.as_str(), |r| r.url().as_str());
    (archive_name(landed), response)
}

/// The host whose assets hold archive members, preferring the platform running the test.
///
/// A host whose target is a bare binary has nothing to look inside - the asset *is* the file,
/// already checked by name - so keep looking rather than giving up on the entry, which may mix
/// bare binaries and archives across platforms. Returns the host and, for each of its assets
/// that is an archive, the members the entry claims are inside it.
fn member_bearing_host(
    canonical: &str,
    program: &super::schema::Program,
    local_host: &str,
    problems: &mut Vec<String>,
) -> Option<(String, Vec<Archive>)> {
    use crate::model::FileTarget;

    let mut hosts: Vec<&str> = program.targets.keys().map(String::as_str).collect();
    hosts.sort_by_key(|host| *host != local_host);

    for host in hosts {
        let entry = match super::resolve::example_for_host(canonical, program, host) {
            Ok(entry) => entry,
            Err(error) => {
                problems.push(format!("{canonical} for {host}: {error}"));
                continue;
            }
        };
        let archives: Vec<_> = assets(&entry)
            .into_iter()
            .filter_map(|(asset, target)| match target {
                FileTarget::ExtractMap(members) => Some((asset.clone(), members.clone())),
                _ => None,
            })
            .collect();
        if !archives.is_empty() {
            return Some((host.to_owned(), archives));
        }
    }
    None
}

/// The comment that keeps an entry's archive out of the member check.
const SKIP_ARCHIVE_CHECK: &str = "# ci: skip-archive-check";

/// The programs whose key follows a [`SKIP_ARCHIVE_CHECK`] comment.
fn archive_check_skipped(text: &str) -> std::collections::HashSet<String> {
    let mut skipped = std::collections::HashSet::new();
    let mut marked = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == SKIP_ARCHIVE_CHECK {
            marked = true;
        } else if !trimmed.starts_with('#') {
            if marked && let Some(name) = trimmed.strip_suffix(':') {
                skipped.insert(name.to_owned());
            }
            marked = false;
        }
    }
    skipped
}

/// The comment that excuses hosts one release has no assets for, as `<tag> <host>...`.
const ALLOW_MISSING: &str = "# ci: allow-missing ";

/// The `(program, tag, host)` triples an [`ALLOW_MISSING`] comment above a program's key excuses.
///
/// Each holds for its one release, so the checks cover the host again from the next one on.
fn allowed_missing(text: &str) -> std::collections::HashSet<(String, String, String)> {
    let mut allowed = std::collections::HashSet::new();
    let mut marked: Vec<(&str, &str)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(ALLOW_MISSING) {
            let mut words = rest.split_whitespace();
            let tag = words.next().expect("allow-missing names a tag");
            marked.extend(words.map(|host| (tag, host)));
        } else if !trimmed.starts_with('#') {
            if let Some(name) = trimmed.strip_suffix(':') {
                allowed.extend(
                    marked
                        .iter()
                        .map(|&(tag, host)| (name.to_owned(), tag.to_owned(), host.to_owned())),
                );
            }
            marked.clear();
        }
    }
    allowed
}

/// The programs the registry at `REGISTRY_BASE` already holds, unchanged.
///
/// The `registry` workflow sets it on a pull request that changes only `registry.yml`, so the
/// live checks spend API quota on that pull request's entries alone. Unset, nothing is skipped.
fn unchanged_since_base(text: &str) -> std::collections::HashSet<String> {
    let Some(base) = std::env::var_os("REGISTRY_BASE") else {
        return std::collections::HashSet::new();
    };
    let base = std::fs::read_to_string(base).expect("REGISTRY_BASE names a readable file");
    let unchanged = unchanged_programs(&base, text);
    println!(
        "REGISTRY_BASE set: skipping {} unchanged entries",
        unchanged.len()
    );
    unchanged
}

/// The program keys `head` holds with the same value as `base`.
fn unchanged_programs(base: &str, head: &str) -> std::collections::HashSet<String> {
    let programs = |text: &str| {
        let document: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).expect("YAML");
        match document.get("programs") {
            Some(serde_yaml_ng::Value::Mapping(programs)) => programs.clone(),
            _ => panic!("a registry has a programs map"),
        }
    };
    let base = programs(base);
    programs(head)
        .into_iter()
        .filter(|(name, entry)| base.get(name) == Some(entry))
        .filter_map(|(name, _)| name.as_str().map(str::to_owned))
        .collect()
}

#[test]
fn only_entries_that_differ_from_the_base_are_rechecked() {
    let base = "programs:
  fd:
    repository: a
  rg:
    repository: b
";
    // A comment or a reordered key changes no value, so `rg` stays unchanged.
    let head = "programs:
  # Comment.
  rg:
    repository: b
  fd:
    repository: c
  bat:
    repository: d
";
    let unchanged = unchanged_programs(base, head);
    assert_eq!(unchanged, ["rg".to_owned()].into());
}

#[test]
fn the_skip_comment_names_the_entry_below_it() {
    let text = "programs:
  # Large.
  # ci: skip-archive-check
  # More.
  llvm:
                        description: x
  zig:
";
    let skipped = archive_check_skipped(text);
    assert_eq!(skipped.into_iter().collect::<Vec<_>>(), ["llvm"]);
}

#[test]
fn the_allow_missing_comment_excuses_its_hosts_for_one_release() {
    let text = "programs:
  # ci: allow-missing v1.2.0 macos-x86_64 macos-aarch64
  # More.
  tool:
    description: x
  other:
";
    let excused = |tag: &str, host: &str| ("tool".to_owned(), tag.to_owned(), host.to_owned());
    assert_eq!(
        allowed_missing(text),
        [
            excused("v1.2.0", "macos-x86_64"),
            excused("v1.2.0", "macos-aarch64"),
        ]
        .into()
    );
}

/// Whether an archive holding `held` has `member`, or for a folder or pattern, any file of it.
///
/// Resolved the way installation resolves it - `join_normalized` under the directory the
/// archive was unpacked into - rather than compared as raw spellings. That is what makes
/// `./bin/tool` and `/bin/tool` both land on `bin/tool`, exactly as they do on disk, so the gate
/// cannot fail an entry that installs perfectly well. A stand-in root is enough: both sides go
/// through the same one.
fn is_held(member: &str, tag: &str, held: &[String]) -> Result<bool, String> {
    if let Some(selection) = crate::selection::Selection::of(member, None, tag) {
        let selection = selection.map_err(|error| format!("{error:?}"))?;
        return Ok(held.iter().any(|held| selection.matches(held)));
    }
    let root = std::path::Path::new("extracted");
    let expected = crate::fsx::join_normalized(root, &[&replace_version(member, tag)]);
    Ok(held
        .iter()
        .any(|held| crate::fsx::join_normalized(root, &[held]) == expected))
}

/// Every path inside the archive `response` downloads.
async fn held_members(
    response: reqwest::Response,
    asset_name: &str,
) -> Result<Vec<String>, String> {
    // Saved under the asset's own name, as the install path does: a lone `.gz` or `.xz` extracts
    // to its name minus the suffix, so a random temporary name would list the wrong member.
    let temporary = tempfile::Builder::new()
        .prefix("vendorfiles-check-")
        .tempdir()
        .expect("a temporary directory");
    let downloaded = temporary.path().join(asset_name);
    crate::fsx::stream_to_file(response, &downloaded, None)
        .await
        .map_err(|error| error.to_string())?;
    crate::archive::members(&downloaded)
        .map_err(|error| format!("cannot read {asset_name}: {error}"))
}

/// One platform per entry, checked all the way into the archive.
///
/// Verifying every host would mean downloading every asset for every platform - gigabytes. One
/// is enough to catch the mistake that actually happens: a `member` path that does not match
/// how the archive is laid out. Both `microsoft/edit` and `sinelaw/fresh` nest their binary on
/// one platform and not another, and each was found by hand.
///
/// Ignored by default; the `registry` workflow runs it when `registry.yml` changes and weekly
/// thereafter.
#[tokio::test]
#[ignore = "downloads release assets"]
async fn the_shipped_registry_names_members_that_exist() {
    use crate::template::owner_and_name_from_repo_url;

    let text = shipped();
    let registry = Registry::parse(&text).expect("the shipped registry parses");
    let skipped = archive_check_skipped(&text);
    let allowed = allowed_missing(&text);
    let unchanged = unchanged_since_base(&text);
    let github =
        crate::GitHubClient::new(crate::auth::resolve_token()).expect("a client, token or not");
    let mut problems: Vec<String> = Vec::new();
    let mut checked = 0_usize;
    // Whatever machine is running this, not a fixed platform: the point is to exercise the
    // layout this host would really install.
    let local_host = super::resolve::host();

    for name in registry.names() {
        let (canonical, program) = registry.find(name).expect("just listed");
        if program.path.is_some() || skipped.contains(canonical) || unchanged.contains(canonical) {
            // A repository file, an archive too large to download each run, or an entry the
            // base already checked.
            continue;
        }
        let Some((host, archives)) =
            member_bearing_host(canonical, program, &local_host, &mut problems)
        else {
            continue; // Bare binaries on every platform: no archive to look inside.
        };

        // A GitHub program's repository, or `None` for a `url` program.
        let repo = program
            .repository
            .as_deref()
            .map(|repository| owner_and_name_from_repo_url(repository).expect("a GitHub URL"));
        let mut source = UrlSource::default();
        let tag = match &repo {
            Some(repo) => match github
                .latest_release(repo, program.release_regex.as_deref())
                .await
            {
                Ok(release) => release.tag_name.clone(),
                Err(error) => {
                    problems.push(format!("{canonical}: no usable release ({error})"));
                    continue;
                }
            },
            None => match url_version(&github, canonical, program, &mut problems).await {
                Some((version, found)) => {
                    source = found;
                    version
                }
                None => continue,
            },
        };

        if allowed.contains(&(canonical.to_owned(), tag.clone(), host.clone())) {
            continue;
        }

        for (asset, wanted_members) in archives {
            let (asset_name, response) =
                fetch_archive(&github, program, repo.as_ref(), &source, &asset, &tag).await;
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    problems.push(format!("{canonical} for {host}: {asset_name}: {error}"));
                    continue;
                }
            };
            let held = match held_members(response, &asset_name).await {
                Ok(held) => held,
                Err(error) => {
                    problems.push(format!("{canonical} for {host}: {error}"));
                    continue;
                }
            };

            for member in wanted_members.keys() {
                let expected = replace_version(member, &tag);
                let found = match is_held(member, &tag, &held) {
                    Ok(found) => found,
                    Err(error) => {
                        problems.push(format!("{canonical} for {host}: {error}"));
                        continue;
                    }
                };
                if found {
                    checked += 1;
                } else {
                    problems.push(format!(
                        "{canonical} for {host}: '{expected}' is not in {asset_name} - holds: {}",
                        held.join(", ")
                    ));
                }
            }
        }
    }

    assert!(
        problems.is_empty(),
        "{} member(s) verified, {} problem(s):\n  {}",
        checked,
        problems.len(),
        problems.join("\n  ")
    );
    println!("verified {checked} archive member(s) on one platform each");
}

#[test]
fn the_shipped_registry_has_no_duplicate_names_or_aliases() {
    // Two entries claiming one alias would make `vendor add` depend on file order.
    let registry = Registry::parse(&shipped()).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for name in registry.names() {
        let (canonical, program) = registry.find(name).unwrap();
        assert!(
            seen.insert(canonical.to_owned()),
            "duplicate name {canonical}"
        );
        for alias in &program.aliases {
            assert!(
                seen.insert(alias.clone()),
                "{canonical}: alias '{alias}' is already taken"
            );
        }
    }
}

#[test]
fn bin_installer_and_folder_members_need_version_3() {
    for (key, said) in [
        ("bin: [bin/t]", "bin"),
        ("install: installer", "installer"),
        ("member: 't/'", "folder"),
    ] {
        let text = format!(
            r"
version: 2
programs:
  t:
    repository: https://github.com/e/t
    asset: '{{release}}/t.zip'
    {key}
    targets:
      linux-x86_64: x
"
        );
        let error = Registry::parse(&text).expect_err(key);
        assert!(error.to_string().contains(said), "{key}: {error}");
        assert!(
            Registry::parse(&text.replace("version: 2", "version: 3")).is_ok(),
            "{key}"
        );
    }
}

#[test]
fn a_url_program_needs_version_3() {
    // Builds before version 3 refuse `url` as an unknown field, so a file still saying
    // version 2 would break them without telling them to update.
    let text = |version: u32| {
        format!(
            "version: {version}\nprograms:\n  tool:\n    url: https://x.io\n    targets: {{}}\n"
        )
    };
    let error = Registry::parse(&text(2)).unwrap_err();
    assert!(error.to_string().contains("version: 3"), "{error}");
    assert!(Registry::parse(&text(3)).is_ok());
}

#[test]
fn a_version_1_registry_still_parses() {
    // A cached copy from before descriptions existed has to keep working.
    let registry = Registry::parse(REGISTRY).unwrap();
    assert!(registry.find("fd").is_some());
}

#[test]
fn every_shipped_entry_says_what_it_does_in_one_short_line() {
    // `vendor search` prints it in a table and matches against it, and the README lists it.
    const LONGEST: usize = 72;
    let registry = Registry::parse(&shipped()).unwrap();
    for (name, program) in registry.programs() {
        let description = program
            .description
            .as_deref()
            .unwrap_or_else(|| panic!("{name}: needs a description"));
        assert!(
            !description.trim().is_empty() && !description.contains('\n'),
            "{name}: the description should be one non-empty line"
        );
        assert!(
            description.chars().count() <= LONGEST,
            "{name}: keep the description within {LONGEST} characters"
        );
    }
}

#[test]
fn names_are_listed_in_file_order() {
    let registry = Registry::parse(REGISTRY).unwrap();
    assert_eq!(registry.names().collect::<Vec<_>>(), ["fd", "rg"]);
}
