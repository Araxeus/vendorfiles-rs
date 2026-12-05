use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::json;

use super::{InstallOptions, Mode};
use crate::config::Workspace;
use crate::error::VendorError;
use crate::github::GitHubClient;
use crate::lockfile::read_lockfile;
use crate::model::{Dependency, RawDependency};
use crate::ops::Session;
use crate::ops::SyncOptions;
use crate::ops::clear::clear_previous;
use crate::ops::fetch::archive_name;
use crate::progress::Reporter;
use crate::test_server::{Route, route, serve, serve_counted};

const REPOSITORY: &str = "https://github.com/a/b";

async fn session(dir: &Path, config: &str) -> Session {
    std::fs::write(dir.join("vendor.json"), config).unwrap();
    let workspace = Workspace::load(dir.to_str()).await.unwrap();
    let github = GitHubClient::new(None).unwrap();
    Session::with_reporter(github, workspace, Reporter::new(false))
}

/// A session on the config already in `dir`.
async fn session_at(dir: &Path) -> Session {
    let workspace = Workspace::load(dir.to_str()).await.unwrap();
    let github = GitHubClient::new(None).unwrap();
    Session::with_reporter(github, workspace, Reporter::new(false))
}

fn dependency(name: &str, version: &str, file: &str) -> Dependency {
    RawDependency {
        version: Some(version.to_owned()),
        repository: Some(REPOSITORY.to_owned()),
        files: serde_json::from_value(serde_json::json!([file])).unwrap(),
        ..RawDependency::default()
    }
    .resolve(name)
    .unwrap()
}

/// Commits `dependency` at `version` as an install that downloaded its files would.
async fn commit(session: &mut Session, dependency: Dependency, version: &str) {
    let progress = Arc::new(session.progress.dependency(&dependency.name));
    let options = InstallOptions {
        force: true,
        ..InstallOptions::default()
    };
    let prepared = session
        .prepare(dependency, options, version.to_owned(), progress)
        .await;
    session.commit(prepared).await.unwrap();
}

/// Lays out `first` as installed at `v1` with `LICENSE`.
fn installed(dir: &Path) {
    let folder = dir.join("vendor/first");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("LICENSE"), "text").unwrap();
    let lock = format!(
        r#"{{"first":{{"repository":"{REPOSITORY}","version":"v1","files":{{"LICENSE":"LICENSE"}}}}}}"#
    );
    std::fs::write(folder.join("vendor-lock.json"), lock).unwrap();
}

async fn stale_at(session: &Session, dependency: Dependency, version: &str) -> bool {
    let progress = Arc::new(session.progress.dependency(&dependency.name));
    session
        .prepare(
            dependency,
            InstallOptions::default(),
            version.to_owned(),
            progress,
        )
        .await
        .needs_update
}

async fn stale(session: &Session, dependency: Dependency) -> bool {
    let progress = Arc::new(session.progress.dependency(&dependency.name));
    session
        .prepare(
            dependency,
            InstallOptions::default(),
            "v1".to_owned(),
            progress,
        )
        .await
        .needs_update
}

fn first_config(extra: &str) -> String {
    format!(
        r#"{{"vendorDependencies":{{"first":{{
                "repository":"{REPOSITORY}","version":"v1","files":["LICENSE"]{extra}
            }}}}}}"#
    )
}

#[tokio::test]
async fn an_installed_dependency_is_not_stale() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let session = session(dir.path(), &first_config("")).await;

    assert!(!stale(&session, dependency("first", "v1", "LICENSE")).await);
}

#[tokio::test]
async fn another_repository_at_the_same_tag_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let config = first_config("").replace(REPOSITORY, "https://github.com/fork/b");
    let session = session(dir.path(), &config).await;
    let mut fork = dependency("first", "v1", "LICENSE");
    fork.repository = "https://github.com/fork/b".to_owned();
    assert!(stale(&session, fork).await);

    let mut slashed = dependency("first", "v1", "LICENSE");
    slashed.repository = format!("{REPOSITORY}/");
    let session = super::tests::session(dir.path(), &first_config("")).await;
    assert!(!stale(&session, slashed).await);
}

#[tokio::test]
async fn files_the_lockfile_does_not_record_are_stale() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let session = session(dir.path(), &first_config("")).await;

    assert!(stale(&session, dependency("first", "v1", "README.md")).await);
}

#[tokio::test]
async fn an_install_the_config_does_not_describe_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let config = first_config("").replace("LICENSE", "README.md");
    let session = session(dir.path(), &config).await;

    assert!(stale(&session, dependency("first", "v1", "LICENSE")).await);
}

#[tokio::test]
async fn an_interrupted_install_is_stale_and_cleared_by_the_next() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let session = session(dir.path(), &first_config("")).await;
    let forced = || InstallOptions {
        force: true,
        ..InstallOptions::default()
    };
    let progress = Arc::new(session.progress.dependency("first"));
    let mut interrupted = session
        .prepare(
            dependency("first", "v2", "README.md"),
            forced(),
            "v2".to_owned(),
            progress,
        )
        .await;
    // The old file goes and new ones land, one under the old name, then the run stops.
    clear_previous(&mut interrupted).await.unwrap();
    std::fs::write(dir.path().join("vendor/first/LICENSE"), "half").unwrap();
    std::fs::write(dir.path().join("vendor/first/README.md"), "half").unwrap();
    assert!(stale(&session, dependency("first", "v1", "LICENSE")).await);

    let progress = Arc::new(session.progress.dependency("first"));
    let mut next = session
        .prepare(
            dependency("first", "v1", "LICENSE"),
            forced(),
            "v1".to_owned(),
            progress,
        )
        .await;
    clear_previous(&mut next).await.unwrap();

    assert!(!dir.path().join("vendor/first/README.md").exists());
}

#[tokio::test]
async fn a_reinstall_keeps_its_place_in_the_lockfile() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let lockfile = dir.path().join("vendor/first/vendor-lock.json");
    let lock = std::fs::read_to_string(&lockfile).unwrap();
    let second =
        format!(r#","second":{{"repository":"{REPOSITORY}","version":"v1","files":{{}}}}}}"#);
    std::fs::write(
        &lockfile,
        lock.trim_end().strip_suffix('}').unwrap().to_owned() + &second,
    )
    .unwrap();
    let mut session = session(dir.path(), &first_config("")).await;
    let progress = Arc::new(session.progress.dependency("first"));
    let options = InstallOptions {
        force: true,
        ..InstallOptions::default()
    };
    let mut prepared = session
        .prepare(
            dependency("first", "v1", "LICENSE"),
            options,
            "v2".to_owned(),
            progress,
        )
        .await;

    clear_previous(&mut prepared).await.unwrap();
    session.commit(prepared).await.unwrap();

    let names: Vec<_> = read_lockfile(&lockfile)
        .await
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(names, ["first", "second"]);
}

#[tokio::test]
async fn uninstalling_an_entry_never_installed_leaves_another_entrys_file() {
    let dir = tempfile::tempdir().unwrap();
    let shared = dir.path().join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("LICENSE"), "first's").unwrap();
    let lock = json!({ "first": {
        "repository": REPOSITORY, "version": "v1", "files": { "LICENSE": "LICENSE" },
    }});
    std::fs::write(shared.join("vendor-lock.json"), lock.to_string()).unwrap();
    let entry = json!({
        "repository": REPOSITORY, "version": "v1", "files": ["LICENSE"],
        "vendorFolder": "./shared",
    });
    let config = json!({ "vendorDependencies": { "first": entry, "second": entry } });
    let mut session = session(dir.path(), &config.to_string()).await;

    session.uninstall("second", false).await.unwrap();

    assert!(shared.join("LICENSE").exists());
}

#[tokio::test]
async fn pruning_a_shared_lockfile_keeps_other_configs_entries() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let shared = dir.path().join("shared");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    let entry = json!({
        "repository": REPOSITORY, "version": "v1", "files": ["LICENSE"],
        "vendorFolder": "../shared",
    });
    let config = json!({ "vendorDependencies": { "first": entry } });
    let session = session(&project, &config.to_string()).await;
    let ours = session.workspace.file.display_path();
    let lock = json!({
        "other": { "repository": REPOSITORY, "version": "v1", "files": {} },
        "gone": { "repository": REPOSITORY, "version": "v1", "files": {}, "config": ours },
    });
    std::fs::write(shared.join("vendor-lock.json"), lock.to_string()).unwrap();

    session.prune_lockfiles().await.unwrap();

    let names: Vec<_> = read_lockfile(&shared.join("vendor-lock.json"))
        .await
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(names, ["other"]);
}

#[tokio::test]
async fn a_delete_that_fails_leaves_the_other_dependencies_installed() {
    let base = serve(vec![
        route("/1/f.txt", 200, "", b"one"),
        route("/2/f.txt", 200, "", b"two"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let entry = |version: &str| {
        json!({
            "url": format!("{base}/{{version}}/f.txt"), "version": version,
            "files": [{ "{url}": "f.txt" }],
        })
    };
    let config = |version: &str| {
        json!({ "vendorDependencies": { "a": entry(version), "b": entry(version) } }).to_string()
    };
    let mut first = session(dir.path(), &config("1")).await;
    sync(&mut first, false, false).await.unwrap();
    // A folder where b's file was cannot be deleted as a file.
    let held = dir.path().join("vendor/b/f.txt");
    std::fs::remove_file(&held).unwrap();
    std::fs::create_dir_all(held.join("x")).unwrap();

    let mut second = session(dir.path(), &config("2")).await;
    let error = sync(&mut second, false, false).await.unwrap_err();

    assert!(matches!(error, VendorError::DeleteFailed { .. }), "{error}");
    assert_eq!(
        std::fs::read(dir.path().join("vendor/a/f.txt")).unwrap(),
        b"two"
    );
}

#[tokio::test]
async fn a_lock_entry_the_config_does_not_list_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let session = session(dir.path(), r#"{"vendorDependencies":{}}"#).await;

    assert!(stale(&session, dependency("first", "v1", "LICENSE")).await);
}

#[tokio::test]
async fn a_name_field_does_not_change_where_files_are_looked_for() {
    let dir = tempfile::tempdir().unwrap();
    installed(dir.path());
    let config = first_config(r#","name":"other""#);
    let session = session(dir.path(), &config).await;
    let dependency = session.workspace.dependencies["first"]
        .resolve("first")
        .unwrap();

    assert!(!stale(&session, dependency).await);
}

#[tokio::test]
async fn a_new_entry_is_saved_when_it_starts_at_the_installed_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path(), r#"{"vendorDependencies":{}}"#).await;

    commit(&mut session, dependency("second", "v1", "LICENSE"), "v1").await;

    let saved = Workspace::load(dir.path().to_str()).await.unwrap();
    assert_eq!(saved.dependencies["second"].version.as_deref(), Some("v1"));
}

#[tokio::test]
async fn a_new_entry_keeps_its_bin() {
    // Without it, the next sync reads no `bin` and takes the links away again.
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path(), r#"{"vendorDependencies":{}}"#).await;
    let mut dependency = dependency("tree", "v1", "LICENSE");
    dependency.placement = crate::model::Placement::Files {
        bin: vec!["libexec/tree/bin/tree".to_owned()],
        shortcuts: Vec::new(),
    };

    commit(&mut session, dependency, "v1").await;

    let saved = Workspace::load(dir.path().to_str()).await.unwrap();
    assert_eq!(
        saved.dependencies["tree"].bin.as_deref(),
        Some(&["libexec/tree/bin/tree".to_owned()][..])
    );
}

#[tokio::test]
async fn changed_files_are_saved_and_the_rest_of_the_entry_kept() {
    let dir = tempfile::tempdir().unwrap();
    let config = first_config(r#", /* note */ "custom": 1"#);
    let mut session = session(dir.path(), &config).await;

    commit(&mut session, dependency("first", "v1", "README.md"), "v2").await;

    let text = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    let expected = config
        .replace("LICENSE", "README.md")
        .replace("\"v1\"", "\"v2\"");
    assert_eq!(text, expected);
}

#[tokio::test]
async fn an_entry_without_a_repository_gets_the_installed_one() {
    let dir = tempfile::tempdir().unwrap();
    let config = r#"{"vendorDependencies":{"first":{"version":"v1","files":["LICENSE"]}}}"#;
    let mut session = session(dir.path(), config).await;

    commit(&mut session, dependency("first", "v1", "LICENSE"), "v1").await;

    let saved = Workspace::load(dir.path().to_str()).await.unwrap();
    let first = &saved.dependencies["first"];
    assert_eq!(first.repository.as_deref(), Some(REPOSITORY));
}

#[tokio::test]
async fn a_second_install_in_one_run_is_saved_too() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path(), &first_config("")).await;

    commit(&mut session, dependency("first", "v1", "LICENSE"), "v2").await;
    commit(&mut session, dependency("first", "v1", "LICENSE"), "v1").await;

    let saved = Workspace::load(dir.path().to_str()).await.unwrap();
    assert_eq!(saved.dependencies["first"].version.as_deref(), Some("v1"));
}

#[tokio::test]
async fn the_config_is_saved_before_the_lockfile() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path(), &first_config("")).await;
    // A folder in the lockfile's place makes writing it fail.
    std::fs::create_dir_all(dir.path().join("vendor/first/vendor-lock.json")).unwrap();

    let dependency = dependency("first", "v1", "LICENSE");
    let progress = Arc::new(session.progress.dependency("first"));
    let options = InstallOptions {
        force: true,
        ..InstallOptions::default()
    };
    let prepared = session
        .prepare(dependency, options, "v2".to_owned(), progress)
        .await;

    assert!(session.commit(prepared).await.is_err());
    let saved = Workspace::load(dir.path().to_str()).await.unwrap();
    assert_eq!(saved.dependencies["first"].version.as_deref(), Some("v2"));
}

#[tokio::test]
async fn a_version_bump_rewrites_only_the_version() {
    for files in [
        r#"["LICENSE"]"#,
        r#""LICENSE""#,
        r#"{"LICENSE":"COPYING"}"#,
        r#"[{"LICENSE":"COPYING"}]"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = format!(
            r#"{{"vendorDependencies":{{"first":{{ /* keep */
                "repository":"{REPOSITORY}","version":"v1","files":{files}
            }}}}}}"#
        );
        let mut session = session(dir.path(), &config).await;

        let dependency = session.workspace.dependencies["first"]
            .resolve("first")
            .unwrap();
        commit(&mut session, dependency, "v2").await;

        let text = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
        assert_eq!(text, config.replace(r#""v1""#, r#""v2""#));
        let locked = read_lockfile(&dir.path().join("vendor/first/vendor-lock.json"))
            .await
            .unwrap();
        assert_eq!(locked["first"].version, "v2");
    }
}

async fn sync(
    session: &mut Session,
    should_update: bool,
    show_outdated_only: bool,
) -> crate::error::Result<()> {
    session
        .sync(SyncOptions {
            should_update,
            mode: if show_outdated_only {
                Mode::Outdated
            } else {
                Mode::Install
            },
            ..SyncOptions::default()
        })
        .await
}

fn tool_config(dependency: &serde_json::Value) -> String {
    json!({ "vendorDependencies": { "tool": dependency } }).to_string()
}

fn zip_bytes(members: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes) in members {
        writer
            .start_file::<_, ()>(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn gz_bytes(content: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(content).unwrap();
    encoder.finish().unwrap()
}

#[tokio::test]
async fn an_archive_is_named_after_where_its_url_lands() {
    // A lone `.gz` extracts to its own name minus the suffix, so the name has to come from
    // the redirect target, not from `/latest`.
    let base = serve(vec![
        route("/latest", 302, "Location: /files/tool.gz\r\n", b""),
        Route {
            path: "/files/tool.gz",
            status: 200,
            headers: "",
            body: gz_bytes(b"tool bytes"),
        },
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(
        dir.path(),
        &tool_config(&json!({
            "url": base, "version": "1", "files": [{ "{url}/latest": { "tool": "tool" } }],
        })),
    )
    .await;
    sync(&mut session, false, false).await.unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("vendor/tool/tool")).unwrap(),
        b"tool bytes"
    );
}

#[tokio::test]
async fn an_archive_may_be_named_like_the_extraction_folder() {
    let base = serve(vec![Route {
        path: "/extracted",
        status: 200,
        headers: "",
        body: zip_bytes(&[("tool", b"tool bytes")]),
    }]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(
        dir.path(),
        &tool_config(&json!({
            "url": base, "version": "1", "files": [{ "{url}/extracted": ["tool"] }],
        })),
    )
    .await;
    sync(&mut session, false, false).await.unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("vendor/tool/tool")).unwrap(),
        b"tool bytes"
    );
}

#[test]
fn an_archive_is_named_after_the_last_segment_of_its_url() {
    assert_eq!(
        archive_name("https://x.io/a/tool.tar.gz?x=1#f"),
        "tool.tar.gz"
    );
    assert_eq!(archive_name("https://x.io/dl/v1:2.zip"), "v1_2.zip");
    assert_eq!(archive_name("https://x.io/"), "download");
    // Windows device names save nowhere, so they get an underscore.
    assert_eq!(archive_name("https://x.io/aux.zip"), "aux_.zip");
    assert_eq!(archive_name("https://x.io/NUL"), "NUL_");
    assert_eq!(archive_name("https://x.io/com1.tar.gz"), "com1_.tar.gz");
    assert_eq!(archive_name("https://x.io/console.zip"), "console.zip");
    assert_eq!(archive_name("https://x.io/CONIN$"), "CONIN$_");
    assert_eq!(archive_name("https://x.io"), "download");
}

#[tokio::test]
async fn a_named_sync_installs_only_the_names() {
    let base = serve(vec![
        route("/one", 200, "", b"one bytes"),
        route("/two", 200, "", b"two bytes"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let entry = |file: &str| json!({ "url": base, "version": "1", "files": [{ format!("{{url}}/{file}"): file }] });
    let config = json!({ "vendorDependencies": { "one": entry("one"), "two": entry("two") } });
    let mut session = session(dir.path(), &config.to_string()).await;

    session
        .sync(SyncOptions {
            only: vec!["two".to_owned()],
            ..SyncOptions::default()
        })
        .await
        .unwrap();

    assert!(!dir.path().join("vendor/one/one").exists());
    assert_eq!(
        std::fs::read(dir.path().join("vendor/two/two")).unwrap(),
        b"two bytes"
    );
}

#[tokio::test]
async fn a_url_dependency_installs_and_records_its_version() {
    let base = serve(vec![
        route("/latest", 200, "", b"v1.2.3\n"),
        route("/dl/v1.2.3", 302, "Location: /cdn/tool\r\n", b""),
        route("/cdn/tool", 200, "", b"tool bytes"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(
        dir.path(),
        &tool_config(&json!({
            "url": format!("{base}/dl/{{tag}}"),
            "latest": format!("{base}/latest"),
            "files": [{ "{url}": "tool.bin" }],
        })),
    )
    .await;
    sync(&mut session, true, false).await.unwrap();

    assert_eq!(
        std::fs::read(dir.path().join("vendor/tool/tool.bin")).unwrap(),
        b"tool bytes"
    );
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("vendor.json")).unwrap())
            .unwrap();
    let entry = &written["vendorDependencies"]["tool"];
    assert_eq!(entry["version"], "v1.2.3", "{written}");
    assert!(entry.get("repository").is_none(), "{written}");

    let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json"))
        .await
        .unwrap();
    let entry = &lock["tool"];
    assert_eq!(
        entry.url.as_deref(),
        Some(format!("{base}/dl/{{tag}}").as_str())
    );
    assert_eq!(entry.repository, None);
}

#[tokio::test]
async fn an_archive_url_extracts_the_named_members() {
    let archive = zip_bytes(&[("bin/tool", b"tool bytes"), ("README", b"readme")]);
    let base = serve(vec![Route {
        path: "/a.zip?x=1",
        status: 200,
        headers: "",
        body: archive,
    }]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(
        dir.path(),
        &tool_config(&json!({
            "url": base, "version": "1",
            "files": [{ "{url}/a.zip?x=1": { "bin/tool": "tool" } }],
        })),
    )
    .await;
    sync(&mut session, false, false).await.unwrap();

    let folder = dir.path().join("vendor/tool");
    assert_eq!(std::fs::read(folder.join("tool")).unwrap(), b"tool bytes");
    assert!(!folder.join("README").exists());
}

#[tokio::test]
async fn a_refused_link_leaves_the_install_and_the_other_file_alone() {
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let command = format!("tree/bin/tool{exe}");
    let archive = zip_bytes(&[(command.as_str(), b"tool bytes")]);
    let base = serve(vec![Route {
        path: "/a.zip",
        status: 200,
        headers: "",
        body: archive,
    }]);
    let dir = tempfile::tempdir().unwrap();
    let files = json!([{ "{url}/a.zip": { "tree/": "libexec/tool/" } }]);
    let plain = tool_config(&json!({ "url": base, "version": "1", "files": files }));
    let mut session = session(dir.path(), &plain).await;
    sync(&mut session, false, false).await.unwrap();
    let folder = dir.path().join("vendor/tool");
    let installed = folder.join(command.replacen("tree/", "libexec/tool/", 1));
    assert!(installed.is_file());

    // Someone else's file holds the name the link needs.
    let link = if cfg!(windows) { "tool.exe" } else { "tool" };
    std::fs::write(folder.join(link), "mine").unwrap();
    let linked = tool_config(&json!({
        "url": base, "version": "1", "files": files,
        "bin": [format!("libexec/tool/bin/tool{exe}")],
    }));
    let mut session = super::tests::session(dir.path(), &linked).await;
    let error = sync(&mut session, false, false)
        .await
        .expect_err("in the way");
    assert!(error.to_string().contains("in the way"), "{error}");
    assert!(installed.is_file(), "the working install is untouched");
    let lock = read_lockfile(&folder.join("vendor-lock.json"))
        .await
        .unwrap();
    assert_eq!(
        lock["tool"].bin,
        Vec::<String>::new(),
        "the refused link is not recorded"
    );

    // Doing what the error says leaves the other file where it was.
    let mut session = super::tests::session(dir.path(), &plain).await;
    sync(&mut session, false, false).await.unwrap();
    assert_eq!(std::fs::read_to_string(folder.join(link)).unwrap(), "mine");

    // So does uninstalling while the config still names the link.
    let mut session = super::tests::session(dir.path(), &linked).await;
    session.uninstall("tool", false).await.unwrap();
    assert_eq!(std::fs::read_to_string(folder.join(link)).unwrap(), "mine");
}

#[tokio::test]
async fn a_link_on_a_pattern_output_fails_before_anything_is_written() {
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let archive = zip_bytes(&[
        (format!("dist/tool{exe}").as_str(), b"dist"),
        (format!("x/tool{exe}").as_str(), b"tool"),
    ]);
    let base = serve(vec![Route {
        path: "/a.zip",
        status: 200,
        headers: "",
        body: archive,
    }]);
    let dir = tempfile::tempdir().unwrap();
    let config = tool_config(&json!({
        "url": base, "version": "1",
        "files": [{ "{url}/a.zip": {
            "dist/*": "./",
            format!("x/tool{exe}"): format!("libexec/x/tool{exe}"),
        } }],
        "bin": [format!("libexec/x/tool{exe}")],
    }));
    let mut session = session(dir.path(), &config).await;

    let error = sync(&mut session, false, false).await.unwrap_err();
    assert!(
        error.to_string().contains("would replace the file"),
        "{error}"
    );
    assert!(!dir.path().join("vendor/tool").exists());
}

#[tokio::test]
async fn bin_links_a_command_out_of_its_tree_and_uninstall_removes_both() {
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let command = format!("tree/bin/tool{exe}");
    let archive = zip_bytes(&[
        (command.as_str(), b"tool bytes"),
        ("tree/lib/data", b"data"),
    ]);
    let base = serve(vec![Route {
        path: "/a.zip",
        status: 200,
        headers: "",
        body: archive,
    }]);
    let dir = tempfile::tempdir().unwrap();
    let config = tool_config(&json!({
        "url": base, "version": "1",
        "files": [{ "{url}/a.zip": { "tree/": "libexec/tool/" } }],
        "bin": [format!("libexec/tool/bin/tool{exe}")],
    }));
    let mut session = session(dir.path(), &config).await;
    sync(&mut session, false, false).await.unwrap();

    let folder = dir.path().join("vendor/tool");
    assert_eq!(
        std::fs::read(folder.join(format!("libexec/tool/bin/tool{exe}"))).unwrap(),
        b"tool bytes"
    );
    let links: Vec<String> = if cfg!(windows) {
        vec!["tool.exe".to_owned()]
    } else {
        vec!["tool".to_owned()]
    };
    for link in &links {
        assert!(
            std::fs::symlink_metadata(folder.join(link)).is_ok(),
            "{link} was written"
        );
    }
    let lock = read_lockfile(&folder.join("vendor-lock.json"))
        .await
        .unwrap();
    assert_eq!(lock["tool"].bin, links);

    // A link removed by hand makes the dependency stale, and the next sync puts it back.
    let dependency = RawDependency {
        url: Some(base.clone()),
        version: Some("1".to_owned()),
        files: serde_json::from_value(json!([{ "{url}/a.zip": { "tree/": "libexec/tool/" } }]))
            .unwrap(),
        bin: Some(vec![format!("libexec/tool/bin/tool{exe}")]),
        ..RawDependency::default()
    }
    .resolve("tool")
    .unwrap();
    assert!(!stale_at(&session, dependency.clone(), "1").await);
    std::fs::remove_file(folder.join(&links[0])).unwrap();
    assert!(stale_at(&session, dependency, "1").await);
    sync(&mut session, false, false).await.unwrap();
    assert!(std::fs::symlink_metadata(folder.join(&links[0])).is_ok());

    let mut session = super::tests::session(dir.path(), &config).await;
    session.uninstall("tool", false).await.unwrap();
    for link in &links {
        assert!(
            std::fs::symlink_metadata(folder.join(link)).is_err(),
            "{link}"
        );
    }
    assert!(
        !folder.join("libexec").exists(),
        "the emptied tree folder goes too"
    );
}

#[tokio::test]
async fn a_missing_file_fails_naming_it_and_writes_nothing() {
    let base = serve(vec![]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(
        dir.path(),
        &tool_config(&json!({
            "url": base, "version": "1", "files": [{ "{url}/gone.js": "gone.js" }],
        })),
    )
    .await;
    let error = sync(&mut session, false, false).await.unwrap_err();

    let VendorError::FileDownloadFailed { file, source, .. } = &error else {
        panic!("{error}")
    };
    assert_eq!(file, "{url}/gone.js");
    assert!(
        matches!(**source, VendorError::RequestFailed { status: 404, .. }),
        "{source}"
    );
    assert!(!dir.path().join("vendor/tool/gone.js").exists());
    let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json")).await;
    assert!(lock.map_or(true, |l| l.get("tool").is_none_or(|entry| entry.pending)));
}

#[tokio::test]
async fn a_changed_url_downloads_again() {
    let (base, hits) = serve_counted(vec![
        route("/v1/f.txt", 200, "", b"one"),
        route("/v2/f.txt", 200, "", b"two"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let config = |path: &str| {
        tool_config(&json!({
            "url": format!("{base}/{path}"), "files": [{ "{url}": "f.txt" }],
        }))
    };
    let mut first = session(dir.path(), &config("v1/f.txt")).await;
    sync(&mut first, false, false).await.unwrap();
    let mut second = session(dir.path(), &config("v2/f.txt")).await;
    sync(&mut second, false, false).await.unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read(dir.path().join("vendor/tool/f.txt")).unwrap(),
        b"two"
    );
}

#[tokio::test]
async fn a_config_only_bump_downloads_nothing_and_leaves_the_lockfile() {
    let (base, hits) = serve_counted(vec![
        route("/1/f.txt", 200, "", b"one"),
        route("/2/f.txt", 200, "", b"two"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(
        dir.path(),
        &tool_config(&json!({
            "version": "1",
            "url": format!("{base}/{{version}}/f.txt"),
            "files": [{ "{url}": "f.txt" }],
        })),
    )
    .await;
    sync(&mut session, false, false).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let tool = session.workspace.dependencies["tool"]
        .resolve("tool")
        .unwrap();
    let bumped = session
        .install(
            tool,
            InstallOptions {
                should_update: true,
                new_version: Some("2".to_owned()),
                mode: Mode::ConfigOnly,
                ..InstallOptions::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(bumped.as_deref(), Some("2"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let written = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    assert!(written.contains(r#""version":"2""#), "{written}");
    let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json"))
        .await
        .unwrap();
    assert_eq!(lock["tool"].version, "1");

    // The next plain sync sees the config ahead of the lockfile and installs.
    let mut machine = session_at(dir.path()).await;
    sync(&mut machine, false, false).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read(dir.path().join("vendor/tool/f.txt")).unwrap(),
        b"two"
    );
}

#[tokio::test]
async fn an_unversioned_url_dependency_installs_once() {
    let (base, hits) = serve_counted(vec![route("/f.txt", 200, "", b"data")]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(
        dir.path(),
        &tool_config(&json!({
            "url": format!("{base}/f.txt"), "files": [{ "{url}": "f.txt" }],
        })),
    )
    .await;
    sync(&mut session, true, false).await.unwrap();
    sync(&mut session, true, false).await.unwrap();
    sync(&mut session, true, true).await.unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let written = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    assert!(!written.contains("\"version\""), "{written}");
}

/// The sha256 of `bytes`, in lowercase hex.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// A tool whose latest page names its file and publishes its digest, as GIMP's does.
fn found_tool(base: &str) -> serde_json::Value {
    json!({
        "url": format!("{base}/dl/{{file}}"),
        "latest": {
            "url": format!("{base}/latest.json"),
            "json": "version",
            "find": { "file": { "json": "file" }, "sha256": { "json": "sha256" } },
        },
        "files": [{ "{url}": "tool.bin" }],
    })
}

#[tokio::test]
async fn found_values_pick_the_download_and_stay_in_the_lock() {
    let page = format!(
        r#"{{"version":"1.2.3","file":"tool-1.2.3-2.bin","sha256":"{}"}}"#,
        sha256_hex(b"tool bytes")
    );
    let (base, requests) = serve_counted(vec![
        route("/latest.json", 200, "", page.as_bytes()),
        route("/dl/tool-1.2.3-2.bin", 200, "", b"tool bytes"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut first = session(dir.path(), &tool_config(&found_tool(&base))).await;
    sync(&mut first, true, false).await.unwrap();

    assert_eq!(
        std::fs::read(dir.path().join("vendor/tool/tool.bin")).unwrap(),
        b"tool bytes"
    );
    let lock = read_lockfile(&dir.path().join("vendor/tool/vendor-lock.json"))
        .await
        .unwrap();
    assert_eq!(lock["tool"].version, "1.2.3");
    assert_eq!(lock["tool"].values["file"], "tool-1.2.3-2.bin");
    // One lookup for the version and its values, then the download.
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);

    // A plain sync at the recorded version takes the values from the lock, asking nothing.
    std::fs::remove_file(dir.path().join("vendor/tool/tool.bin")).unwrap();
    let config = std::fs::read_to_string(dir.path().join("vendor.json")).unwrap();
    let mut again = session(dir.path(), &config).await;
    sync(&mut again, false, false).await.unwrap();
    assert!(dir.path().join("vendor/tool/tool.bin").exists());
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_download_that_misses_its_published_digest_is_removed() {
    let page = format!(
        r#"{{"version":"1.2.3","file":"tool.bin","sha256":"{}"}}"#,
        sha256_hex(b"other bytes")
    );
    let base = serve(vec![
        route("/latest.json", 200, "", page.as_bytes()),
        route("/dl/tool.bin", 200, "", b"tool bytes"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut session = session(dir.path(), &tool_config(&found_tool(&base))).await;
    let error = sync(&mut session, true, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("does not match its published sha256"),
        "{error}"
    );
    assert!(!dir.path().join("vendor/tool/tool.bin").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_member_that_resolves_outside_the_extraction_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret");
    std::fs::write(&secret, "host file").unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("tool"), "host tool").unwrap();

    let extracted = dir.path().join("extracted");
    std::fs::create_dir(&extracted).unwrap();
    std::os::unix::fs::symlink(&secret, extracted.join("LICENSE")).unwrap();
    // A folder on the way that is a link leads out as well.
    std::os::unix::fs::symlink(&outside, extracted.join("bin")).unwrap();

    let folder = dir.path().join("vendor");
    for member in ["LICENSE", "bin/tool"] {
        let pairs = [(member.to_owned(), member.to_owned())];
        let error = crate::ops::place::place_members(&extracted, &pairs, "1", &folder)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("outside the extracted archive"),
            "{error}"
        );
        assert!(!folder.join(member).exists(), "{member}");
    }
    assert!(outside.join("tool").exists());
}

#[tokio::test]
async fn concurrent_removals_preserve_both_config_edits() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = session(
        dir.path(),
        r#"{"vendorDependencies":{"alpha":{},"beta":{}}}"#,
    )
    .await;
    let mut second = session_at(dir.path()).await;
    let (a, b) = tokio::join!(
        first.uninstall("alpha", true),
        second.uninstall("beta", true)
    );
    a.unwrap();
    b.unwrap();
    assert!(
        Workspace::load(dir.path().to_str())
            .await
            .unwrap()
            .dependencies
            .is_empty()
    );
}

#[tokio::test]
async fn different_configs_lock_the_same_output_across_directory_creation() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let first = session(&a, "{}").await;
    let second = session(&b, "{}").await;
    let dest = dir.path().join("shared");
    let held = first.workspace.lock_folders([dest.clone()]).await.unwrap();
    std::fs::create_dir(&dest).unwrap();
    std::fs::write(dest.join("vendor-lock.json"), "{}").unwrap();
    let waiting = second.workspace.lock_folders([dest]);
    tokio::pin!(waiting);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut waiting)
            .await
            .is_err()
    );
    drop(held);
    waiting.await.unwrap();
}

#[tokio::test]
async fn uninstall_preserves_files_and_config_with_an_unreadable_lock() {
    for shared in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = json!({"vendorConfig":{"singleLockfile":shared},"vendorDependencies":{"alpha":{"files":["x.txt"]}}});
        let mut session = session(dir.path(), &cfg.to_string()).await;
        let folder = dir.path().join("vendor/alpha");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("x.txt");
        std::fs::write(&file, "keep").unwrap();
        std::fs::write(folder.join("vendor-lock.json"), "{").unwrap();
        assert!(session.plan_uninstall("alpha", false).await.is_err());
        assert!(session.uninstall("alpha", false).await.is_err());
        assert!(file.exists());
        assert!(
            session_at(dir.path())
                .await
                .workspace
                .dependencies
                .contains_key("alpha")
        );
    }
}
