use super::{Aliases, FileEntry, FileTarget, HashVersionFile, RawDependency, flatten_files};

fn dep(json: &str) -> RawDependency {
    serde_json::from_str(json).expect("valid dependency")
}

#[test]
fn alias_reads_a_string_or_a_list() {
    assert_eq!(
        dep(r#"{"alias": "rg"}"#).alias,
        Some(Aliases(vec!["rg".into()]))
    );
    assert_eq!(
        dep(r#"{"alias": ["rg", "grep2"]}"#).alias,
        Some(Aliases(vec!["rg".into(), "grep2".into()]))
    );
}

#[test]
fn alias_writes_one_name_as_a_string_and_several_as_a_list() {
    let one = RawDependency {
        alias: Some(Aliases(vec!["rg".into()])),
        ..RawDependency::default()
    };
    assert_eq!(
        one.config_value().unwrap()["alias"],
        serde_json::json!("rg")
    );
    let many = RawDependency {
        alias: Some(Aliases(vec!["a".into(), "b".into()])),
        ..RawDependency::default()
    };
    assert_eq!(
        many.config_value().unwrap()["alias"],
        serde_json::json!(["a", "b"])
    );
}

#[test]
fn resolve_carries_the_aliases() {
    let entry = dep(r#"{"repository": "https://github.com/a/b", "files": ["x"], "alias": "bee"}"#);
    assert_eq!(entry.resolve("b").unwrap().aliases, ["bee"]);
}

#[test]
fn files_accepts_a_bare_string() {
    let d = dep(r#"{"files": "a/b.txt"}"#);
    assert_eq!(
        d.files.as_deref(),
        Some(&[FileEntry::Simple("a/b.txt".to_owned())][..])
    );
}

#[test]
fn file_shorthands_match_arrays_and_produce_the_same_lock() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../../../vendorfiles.schema.json")).unwrap();
    let validator = jsonschema::draft202012::new(&schema).unwrap();
    for files in [
        serde_json::json!("LICENSE"),
        serde_json::json!({"LICENSE": "../licenses/COLORIS_LICENSE"}),
        serde_json::json!({
            "LICENSE": "COPYING",
            "{release}/a.zip": ["one"],
            "{release}/b.zip": {"in": "out"}
        }),
    ] {
        let raw = serde_json::json!({
            "repository": "https://github.com/a/b", "files": files,
            "hashVersionFile": true
        });
        let single: RawDependency = serde_json::from_value(raw.clone()).unwrap();
        let mut wrapped = raw.clone();
        wrapped["files"] = serde_json::json!([files]);
        let array: RawDependency = serde_json::from_value(wrapped.clone()).unwrap();
        single.validate("b").unwrap();
        assert_eq!(single.files, array.files);
        let single = single.resolve("b").unwrap();
        let array = array.resolve("b").unwrap();
        assert_eq!(
            single.hash_version_target().unwrap(),
            Some("LICENSE".into())
        );
        assert_eq!(
            crate::lockfile::config_files_to_lock_files(&single.files, "v1"),
            crate::lockfile::config_files_to_lock_files(&array.files, "v1")
        );
        for entry in [raw, wrapped] {
            assert!(validator.is_valid(&serde_json::json!({"vendorDependencies": {"b": entry}})));
            for key in ["default", "defaultVendorOptions"] {
                assert!(validator.is_valid(&serde_json::json!({
                    "vendorDependencies": {}, key: {"files": entry["files"]}
                })));
            }
        }
    }
}

#[test]
fn schema_and_validation_reject_malformed_file_selections() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../../../vendorfiles.schema.json")).unwrap();
    let validator = jsonschema::draft202012::new(&schema).unwrap();
    for files in [
        "null",
        "true",
        "42",
        "[]",
        "[null]",
        "[[\"LICENSE\"]]",
        r#"{"LICENSE": null}"#,
        r#"{"LICENSE": false}"#,
        r#"{"LICENSE": 42}"#,
        r#"{"LICENSE": "COPYING", "bad": 42}"#,
        r#"{"{release}/a.zip": ["one", {"two": "out"}]}"#,
        r#"{"{release}/a.zip": {"one": ["out"]}}"#,
    ] {
        let value: serde_json::Value = serde_json::from_str(files).unwrap();
        for selection in [value.clone(), serde_json::json!([value])] {
            let entry = serde_json::json!({
                "repository": "https://github.com/a/b", "files": selection
            });
            let raw: RawDependency = serde_json::from_value(entry.clone()).unwrap();
            assert!(raw.validate("b").is_err(), "accepted {selection}");
            assert!(
                !validator.is_valid(&serde_json::json!({"vendorDependencies": {"b": entry}})),
                "schema accepted {selection}"
            );
            // Defaults use the same schema, without the required dependency fields.
            assert!(
                !validator.is_valid(&serde_json::json!({
                    "vendorDependencies": {}, "default": {"files": selection}
                })),
                "defaults schema accepted {selection}"
            );
        }
    }
}

#[test]
fn empty_mappings_and_archive_selections_remain_valid() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../../../vendorfiles.schema.json")).unwrap();
    let validator = jsonschema::draft202012::new(&schema).unwrap();
    for files in [
        serde_json::json!({}),
        serde_json::json!({"{release}/a.zip": []}),
        serde_json::json!({"{release}/a.zip": {}}),
    ] {
        for selection in [files.clone(), serde_json::json!([files])] {
            let entry = serde_json::json!({
                "repository": "https://github.com/a/b", "files": selection
            });
            let raw: RawDependency = serde_json::from_value(entry.clone()).unwrap();
            raw.validate("b").unwrap();
            let locked = crate::lockfile::config_files_to_lock_files(&raw.files.unwrap(), "v1");
            assert_eq!(crate::lockfile::flat_files(&locked), Vec::<String>::new());
            assert!(validator.is_valid(&serde_json::json!({"vendorDependencies": {"b": entry}})));
        }
    }
}

#[test]
fn mapping_defaults_work_in_every_config_format() {
    use crate::config::ConfigFormat;
    for (format, text) in [
        (
            ConfigFormat::Json,
            r#"{"files":{"zeta":"COPYING","alpha":"a"}}"#,
        ),
        (ConfigFormat::Yml, "files:\n  zeta: COPYING\n  alpha: a\n"),
        (
            ConfigFormat::Toml,
            "files = { zeta = 'COPYING', alpha = 'a' }\n",
        ),
    ] {
        let value = format.parse(text, std::path::Path::new("vendor")).unwrap();
        let defaults: super::DefaultOptions = serde_json::from_value(value.clone()).unwrap();
        let direct: RawDependency = serde_json::from_value(value).unwrap();
        let mut inherited = RawDependency::default();
        inherited.apply_defaults(&defaults);
        assert_eq!(inherited.files, direct.files);
        assert_eq!(
            flatten_files(inherited.files.as_ref().unwrap())[0].output,
            FileTarget::Rename("COPYING".into())
        );
        let flat = flatten_files(inherited.files.as_ref().unwrap());
        assert_eq!(
            flat.iter()
                .map(|file| file.input.as_str())
                .collect::<Vec<_>>(),
            ["zeta", "alpha"]
        );
        inherited.repository = Some("https://github.com/a/b".into());
        inherited.hash_version_file = Some(HashVersionFile::Flag(true));
        assert_eq!(
            inherited
                .resolve("b")
                .unwrap()
                .hash_version_target()
                .unwrap(),
            Some("zeta".into())
        );
        let mut explicit = dep(r#"{"files":"README.md"}"#);
        explicit.apply_defaults(&defaults);
        assert_eq!(explicit.files, dep(r#"{"files":["README.md"]}"#).files);
    }
}

#[test]
fn file_targets_discriminate_by_shape() {
    let d = dep(r#"{"files": [{"x": "y", "a.zip": ["one"], "b.zip": {"in": "out"}}]}"#);
    let FileEntry::Mapped(map) = &d.files.as_ref().unwrap()[0] else {
        panic!("expected a mapped entry");
    };
    assert_eq!(map["x"], FileTarget::Rename("y".to_owned()));
    assert_eq!(
        map["a.zip"],
        FileTarget::ExtractList(vec!["one".to_owned()])
    );
    let FileTarget::ExtractMap(inner) = &map["b.zip"] else {
        panic!("expected an extract map");
    };
    assert_eq!(inner["in"], "out");
}

#[test]
fn flatten_preserves_declaration_order() {
    let d = dep(r#"{"files": ["a/one.txt", {"b": "c", "d": "e"}]}"#);
    let flat = flatten_files(d.files.as_ref().unwrap());
    let inputs: Vec<_> = flat.iter().map(|f| f.input.as_str()).collect();
    assert_eq!(inputs, ["a/one.txt", "b", "d"]);
    assert_eq!(flat[0].output, FileTarget::Rename("one.txt".to_owned()));
}

#[test]
fn a_single_file_keeps_its_name_inside_a_folder_destination() {
    let d = dep(
        r#"{"files": [{"a/LICENSE": "docs/", "b/README": "./", "COPYING": ".", "x": "y"},
                {"t.zip": {"t/rg.exe": "bin/", "t/a": "./", "t/*.txt": "./", "t/doc/": "doc/"}}]}"#,
    );
    let flat = flatten_files(d.files.as_ref().unwrap());
    let renamed: Vec<_> = flat[..4]
        .iter()
        .map(|spec| match &spec.output {
            FileTarget::Rename(output) => output.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(renamed, ["docs/LICENSE", "README", "COPYING", "y"]);
    let FileTarget::ExtractMap(members) = &flat[4].output else {
        panic!("expected an extract map");
    };
    assert_eq!(members["t/rg.exe"], "bin/rg.exe");
    assert_eq!(members["t/a"], "a");
    assert_eq!(members["t/*.txt"], "./");
    assert_eq!(members["t/doc/"], "doc/");
}

#[test]
fn wrong_types_degrade_to_absent_rather_than_failing_to_parse() {
    let d = dep(r#"{"repository": 42, "files": {"LICENSE": 42}}"#);
    assert!(d.repository.is_none());
    assert!(d.files.is_none());
}

#[test]
fn locked_and_hash_version_file_follow_javascript_truthiness() {
    for locked in [r#""yes""#, r#""true""#, "1", "[]"] {
        let d = dep(&format!(r#"{{"locked": {locked}}}"#));
        assert_eq!(d.locked, Some(true), "{locked}");
    }
    for unlocked in [r#""""#, "0", "false"] {
        let d = dep(&format!(r#"{{"locked": {unlocked}}}"#));
        assert_eq!(d.locked, Some(false), "{unlocked}");
    }
    let hashed = |value: &str| dep(&format!(r#"{{"hashVersionFile": {value}}}"#)).hash_version_file;
    assert_eq!(hashed("1"), Some(HashVersionFile::Flag(true)));
    assert_eq!(hashed(r#""""#), Some(HashVersionFile::Flag(false)));
    assert_eq!(
        hashed(r#""a.txt""#),
        Some(HashVersionFile::Path("a.txt".to_owned()))
    );
}

#[test]
fn bin_takes_one_path_or_a_list_and_refuses_anything_else() {
    let parse = |bin: &str| {
        serde_json::from_str::<RawDependency>(&format!(r#"{{"bin":{bin}}}"#)).map(|d| d.bin)
    };
    assert_eq!(parse(r#""a/go""#).unwrap(), Some(vec!["a/go".to_owned()]));
    assert_eq!(
        parse(r#"["a/go","a/gofmt"]"#).unwrap(),
        Some(vec!["a/go".to_owned(), "a/gofmt".to_owned()])
    );
    assert!(parse("true").is_err());
}

#[test]
fn a_file_listed_twice_is_refused_unless_both_are_member_maps() {
    let files = |files: &str| {
        dep(&format!(
            r#"{{"repository": "https://github.com/a/b", "files": {files}}}"#
        ))
        .validate("x")
    };
    for repeated in [
        r#"["LICENSE", {"LICENSE": "COPYING"}]"#,
        r#"[{"{release}/a.zip": ["x"]}, {"{release}/a.zip": {"y": "z"}}]"#,
    ] {
        let error = files(repeated).unwrap_err().to_string();
        assert!(error.contains("appears more than once"), "{error}");
    }
    files(r#"[{"{release}/a.zip": {"x": "x"}}, {"{release}/a.zip": {"y": "z"}}]"#).unwrap();
}

#[test]
fn validate_reports_invalid_keys() {
    let d = dep(r#"{"files": ["a"]}"#);
    assert_eq!(
        d.validate("Foo").unwrap_err().to_string(),
        "config key 'vendorDependencies.Foo.repository' is not a valid github url"
    );

    let d = dep(r#"{"repository": "https://github.com/a/b", "files": []}"#);
    assert_eq!(
        d.validate("Foo").unwrap_err().to_string(),
        "config key 'vendorDependencies.Foo.files' is not a valid file path, mapping, or array"
    );

    let d = dep(r#"{"repository": "https://github.com/a/b", "files": ["x"], "releaseRegex": "("}"#);
    assert_eq!(
        d.validate("Foo").unwrap_err().to_string(),
        "config key 'vendorDependencies.Foo.releaseRegex' must be a valid regex string"
    );
}

fn err(json: &str) -> String {
    dep(json).validate("Foo").unwrap_err().to_string()
}

#[test]
fn url_mode_validates_its_own_keys() {
    assert_eq!(
        err(
            r#"{"repository":"https://github.com/a/b","url":"https://x.io","files":[{"{url}":"a"}]}"#
        ),
        "vendorDependencies.Foo sets both 'repository' and 'url'; keep one"
    );
    assert_eq!(
        err(r#"{"url":"x.io","files":[{"{url}":"a"}]}"#),
        "config key 'vendorDependencies.Foo.url' is not a valid http(s) url"
    );
    assert_eq!(
        err(r#"{"url":"https://x.io","latest":"x","files":[{"{url}":"a"}]}"#),
        "config key 'vendorDependencies.Foo.latest' does not name a valid http(s) url"
    );
    assert_eq!(
        err(r#"{"url":"https://x.io","latest":{"regex":"("},"files":[{"{url}":"a"}]}"#),
        "config key 'vendorDependencies.Foo.latest.regex' must be a valid regex string"
    );
    assert_eq!(
        err(
            r#"{"url":"https://x.io","latest":{"url":"https://x.io/v","selector":"h2["},"files":[{"{url}":"a"}]}"#
        ),
        "config key 'vendorDependencies.Foo.latest.selector' must be a valid CSS selector, optionally ending in ::attr(name)"
    );
    assert_eq!(
        err(
            r#"{"url":"https://x.io","latest":{"url":"https://x.io/r.git","selector":"h2"},"files":[{"{url}":"a"}]}"#
        ),
        "config key 'vendorDependencies.Foo.latest.selector' needs a 'latest.url' that isn't a .git URL"
    );
    assert_eq!(
        err(r#"{"url":"https://x.io","latest":{"selector":"h2"},"files":[{"{url}":"a"}]}"#),
        "config key 'vendorDependencies.Foo.latest.selector' needs a 'latest.url' that isn't a .git URL"
    );
    assert_eq!(
        err(
            r#"{"url":"https://x.io","latest":{"url":"https://x.io/r.git","json":"/v"},"files":[{"{url}":"a"}]}"#
        ),
        "config key 'vendorDependencies.Foo.latest.json' needs a 'latest.url' that isn't a .git URL"
    );
    assert_eq!(
        err(
            r#"{"url":"https://x.io","latest":{"url":"https://x.io/v","selector":"h2","json":"/v"},"files":[{"{url}":"a"}]}"#
        ),
        "config keys 'vendorDependencies.Foo.latest.selector' and 'latest.json' can't both be set; keep one"
    );
    assert_eq!(
        err(r#"{"url":"https://x.io","latest":{"regex":"v(.+)"},"files":[{"{url}":"a"}]}"#),
        "config key 'vendorDependencies.Foo.latest.regex' needs a 'latest.url' to read"
    );
    assert_eq!(
        err(
            r#"{"url":"https://x.io/v{version}","version":"1.0.0","latest":"{url}","files":[{"{url}":"a"}]}"#
        ),
        "config key 'vendorDependencies.Foo.latest' can't hold {version} or {tag}, since it is what finds the version"
    );
    assert_eq!(
        err(r#"{"url":"https://x.io","hashVersionFile":true,"files":[{"{url}":"a"}]}"#),
        "config key 'vendorDependencies.Foo.hashVersionFile' only applies to a 'repository' dependency"
    );
    assert_eq!(
        err(r#"{"url":"https://x.io","files":["{url}/download"]}"#),
        r#"'{url}/download' in vendorDependencies.Foo.files needs an output name, like { "{url}/download": "file" }"#
    );
    assert_eq!(
        err(r#"{"url":"https://x.io","files":[{"{release}/a.zip":"a"}]}"#),
        "'{release}/a.zip' in vendorDependencies.Foo.files is not a URL"
    );
    assert_eq!(
        err(r#"{"url":"https://x.io/v{version}","files":[{"{url}":"a"}]}"#),
        "vendorDependencies.Foo uses {version} or {tag} but sets neither 'version' nor 'latest'"
    );
}

#[test]
fn an_installer_runs_exactly_one_file_and_its_key_is_checked() {
    let base = r#""repository":"https://github.com/a/b","install":"installer""#;
    dep(&format!(r#"{{{base},"files":"{{release}}/setup.exe"}}"#))
        .validate("Foo")
        .unwrap();
    dep(r#"{"repository":"https://github.com/a/b","files":"setup.exe","install":true}"#)
        .validate("Foo")
        .unwrap();
    // One member out of an archive is one file too.
    dep(&format!(
        r#"{{{base},"files":{{"{{release}}/a.zip":["setup.exe"]}}}}"#
    ))
    .validate("Foo")
    .unwrap();
    assert_eq!(
        err(&format!(r#"{{{base},"files":["a.exe","b.exe"]}}"#)),
        "vendorDependencies.Foo runs an installer, so its files must name exactly one file to run (they name 2)"
    );
    assert_eq!(
        err(&format!(
            r#"{{{base},"files":{{"{{release}}/a.zip":{{"*.exe":"./"}}}}}}"#
        )),
        "vendorDependencies.Foo runs an installer, so its files must name the one file to run, not the folder or pattern '*.exe'"
    );
    assert_eq!(
        err(r#"{"repository":"https://github.com/a/b","files":"a","install":{"silent":true}}"#),
        "config key 'vendorDependencies.Foo.install' must be true, false, 'installer', 'font', 'package', an installer type (nsis, inno, msi, msix, exe), or { type, args, scope, relaunch }"
    );
    assert_eq!(
        err(r#"{"repository":"https://github.com/a/b","files":"a","install":1}"#),
        "config key 'vendorDependencies.Foo.install' must be true, false, 'installer', 'font', 'package', an installer type (nsis, inno, msi, msix, exe), or { type, args, scope, relaunch }"
    );
}

#[test]
fn a_named_group_no_url_uses_needs_no_values() {
    // A config written before values existed may name its version group.
    let entry = dep(
        r#"{"url":"https://x.io/v{version}","latest":{"url":"https://x.io/v","regex":"v(?<ver>[0-9.]+)"},"files":[{"{url}":"a"}]}"#,
    );
    entry.validate("Foo").unwrap();
    let super::Source::Url(source) = entry.resolve("Foo").unwrap().source else {
        panic!("a url dependency");
    };
    assert_eq!(source.wanted.as_deref(), Some(&[][..]));
    assert!(!source.finds_values());

    assert_eq!(
        err(
            r#"{"url":"https://x.io/{tag}","latest":{"url":"https://x.io/v","regex":"(?<tag>v1)"},"files":[{"{url}":"a"}]}"#
        ),
        "config key 'vendorDependencies.Foo.latest.regex' names a group 'tag', which is a placeholder vendor fills itself"
    );
}

#[test]
fn find_lookups_are_checked_and_written_back() {
    let with_find = |find: &str, latest_url: &str| {
        format!(
            r#"{{"url":"https://x.io/{{file}}","latest":{{"url":"{latest_url}","find":{find}}},"files":[{{"{{url}}":"a"}}]}}"#
        )
    };
    let page = "https://x.io/v.json";
    dep(&with_find(r#"{"file":{"json":"/file"}}"#, page))
        .validate("Foo")
        .unwrap();
    let cases = [
        (
            r#"{"my-file":{"json":"/f"}}"#,
            page,
            "'vendorDependencies.Foo.latest.find.my-file' is not a placeholder name. Use letters, digits and _",
        ),
        (
            r#"{"tag":{"json":"/f"}}"#,
            page,
            "'vendorDependencies.Foo.latest.find.tag' is a placeholder vendor fills itself",
        ),
        (
            r#"{"file":{"regex":"("}}"#,
            page,
            "'vendorDependencies.Foo.latest.find.file' has a regex that is not valid",
        ),
        (
            r#"{"file":{"selector":"a","json":"/f"}}"#,
            page,
            "'vendorDependencies.Foo.latest.find.file' sets both selector and json; keep one",
        ),
        (
            r#"{"file":{"json":"/f"}}"#,
            "https://x.io/r.git",
            "'vendorDependencies.Foo.latest.find.file' needs a url, because 'latest' reads no page it could search",
        ),
        (
            r#"{"file":{"url":"ftp://x.io","json":"/f"}}"#,
            page,
            "'vendorDependencies.Foo.latest.find.file' has a url that is not http(s) and does not start with {url}",
        ),
    ];
    for (find, latest_url, message) in cases {
        assert_eq!(
            err(&with_find(find, latest_url)),
            format!("config key {message}")
        );
    }

    // An entry with `find` writes back as the object form, with `find` kept.
    let entry = dep(&with_find(r#"{"file":{"json":"/file"}}"#, page));
    let written = entry.config_value().unwrap();
    assert_eq!(written["latest"]["find"]["file"]["json"], "/file");
    assert_eq!(written["latest"]["url"], page);
}

#[test]
fn a_font_dependency_takes_no_shortcut() {
    let fonts = dep(
        r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font","shortcut":"a.ttf"}"#,
    );
    assert!(matches!(
        fonts.validate("Foo"),
        Err(crate::error::VendorError::ShortcutWithFonts { .. })
    ));
}

#[test]
fn a_font_dependency_lands_in_the_user_font_folder() {
    let fonts =
        dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font"}"#);
    fonts.validate("Foo").unwrap();
    assert_eq!(fonts.folder_key(), Some(crate::fonts::FONT_FOLDER));
    assert!(fonts.resolve("Foo").unwrap().placement.is_fonts());
    let config = crate::model::VendorConfig::default();
    assert_eq!(
        crate::config::dependency_folder(
            &config,
            std::path::Path::new("/p/vendor.json"),
            fonts.folder_key(),
            "Foo"
        ),
        crate::fonts::user_folder().join("Foo")
    );
    assert_eq!(
        err(
            r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font","bin":["a.ttf"]}"#
        ),
        "vendorDependencies.Foo.bin: 'a.ttf' has nothing to link, because fonts are not commands"
    );
}

#[test]
fn github_mode_refuses_url_only_keys() {
    assert_eq!(
        err(r#"{"repository":"https://github.com/a/b","latest":"https://x.io","files":["a"]}"#),
        "config key 'vendorDependencies.Foo.latest' only applies to a 'url' dependency"
    );
    assert_eq!(
        err(r#"{"repository":"https://github.com/a/b","latest":{"selector":"h2"},"files":["a"]}"#),
        "config key 'vendorDependencies.Foo.latest' only applies to a 'url' dependency"
    );
    assert_eq!(
        err(r#"{"repository":"https://github.com/a/b","latest":{"json":"/v"},"files":["a"]}"#),
        "config key 'vendorDependencies.Foo.latest' only applies to a 'url' dependency"
    );
}

#[test]
fn valid_url_dependencies_pass() {
    for ok in [
        r#"{"url":"https://x.io/v{version}","latest":"https://x.io/latest","files":[{"{url}":"tool.exe"}]}"#,
        r#"{"url":"https://x.io/v{tag}","version":"v1.0.0","files":[{"{url}/a.zip":["a"]}]}"#,
        r#"{"url":"https://x.io","files":[{"https://cdn.x.io/b.js":"b.js","{url}/c.zip":{"c":"d"}}]}"#,
        r#"{"url":"https://x.io/tool.exe","files":{"{url}":"tool.exe"}}"#,
        r#"{"url":"https://x.io/a.user.js","latest":{"url":"{url}","regex":"@version +([0-9.]+)"},"files":{"{url}":"a.js"}}"#,
        r##"{"url":"https://x.io/v{tag}","latest":{"url":"https://x.io/changes","selector":"#latest"},"files":[{"{url}":"t"}]}"##,
        r#"{"url":"https://x.io/{version}","latest":{"url":"https://x.io/index.json","json":"versions"},"files":[{"{url}":"t"}]}"#,
        r#"{"url":"https://x.io/{version}","latest":{"url":"https://x.io/list.json","json":""},"files":[{"{url}":"t"}]}"#,
    ] {
        dep(ok).validate("Foo").unwrap();
    }
}

#[test]
fn short_url_files_mean_the_url_download() {
    for (short, full) in [
        (r#""tool.exe""#, r#"[{"{url}":"tool.exe"}]"#),
        (r#"["tool.exe"]"#, r#"[{"{url}":"tool.exe"}]"#),
        (
            r#"{"bin/a.dll":"a.dll"}"#,
            r#"[{"{url}":{"bin/a.dll":"a.dll"}}]"#,
        ),
    ] {
        let url = r#""url":"https://x.io/v{version}","version":"1.0.0""#;
        let short = dep(&format!(r#"{{{url},"files":{short}}}"#));
        let full = dep(&format!(r#"{{{url},"files":{full}}}"#));
        short.validate("Foo").unwrap();
        assert_eq!(
            short.resolve("Foo").unwrap().files,
            full.resolve("Foo").unwrap().files
        );

        let mut loaded = short.clone();
        loaded.apply_defaults(&super::DefaultOptions::default());
        assert_eq!(loaded.files, full.files, "{short:?}");
    }
}

#[test]
fn short_url_files_refuse_what_they_cannot_mean() {
    let err = |files: &str| {
        dep(&format!(r#"{{"url":"https://x.io","files":{files}}}"#))
            .validate("Foo")
            .unwrap_err()
            .to_string()
    };
    let short = "vendorDependencies.Foo.files names no URL";
    assert!(err(r#"["a","b"]"#).starts_with(short));
    assert!(err(r#"{"a.zip":["a"]}"#).starts_with(short));
    assert_eq!(
        err(r#"["a",{"{url}":"b"}]"#),
        "'a' in vendorDependencies.Foo.files is not a URL"
    );
}

#[test]
fn url_files_are_written_short_when_they_read_back_the_same() {
    let written = |files: &str, url: Option<&str>| {
        let files: Vec<FileEntry> = serde_json::from_str(files).unwrap();
        super::files_config_value(&files, url).to_string()
    };
    let url = Some("https://x.io");
    assert_eq!(written(r#"[{"{url}":"a"}]"#, url), r#""a""#);
    assert_eq!(written(r#"[{"{url}":{"m":"a"}}]"#, url), r#"{"m":"a"}"#);
    for full in [
        r#"[{"{url}":["m"]}]"#,
        r#"[{"{url}/a.js":"a"}]"#,
        r#"[{"{url}":"a","https://cdn.x.io/b":"b"}]"#,
        r#"[{"{url}":{"https://y.io/m":"a"}}]"#,
    ] {
        assert_eq!(written(full, url), full);
    }
    assert_eq!(written(r#"[{"{url}":"a"}]"#, None), r#"[{"{url}":"a"}]"#);

    let entry = dep(r#"{"url":"https://x.io","files":[{"{url}":"a"}]}"#);
    assert_eq!(entry.config_value().unwrap()["files"], "a");
}

#[test]
fn an_empty_version_regex_is_unset() {
    let d = dep(r#"{"url":"https://x.io","latest":{"regex":""},"files":[{"{url}":"a"}]}"#);
    let super::Source::Url(source) = d.resolve("tool").unwrap().source else {
        panic!("a url dependency")
    };
    assert_eq!(source.version_regex, None);
}

#[test]
fn defaults_fill_only_the_matching_mode() {
    let defaults: super::DefaultOptions = serde_json::from_str(
            r#"{"repository":"https://github.com/a/b","releaseRegex":"^v","hashVersionFile":true,"latest":"https://x.io/v"}"#,
        )
        .unwrap();
    let mut url_dep = dep(r#"{"url":"https://x.io","files":[{"{url}":"a"}]}"#);
    url_dep.apply_defaults(&defaults);
    assert!(
        url_dep.repository.is_none()
            && url_dep.release_regex.is_none()
            && url_dep.hash_version_file.is_none()
    );
    assert_eq!(
        url_dep
            .latest
            .as_ref()
            .and_then(|latest| latest.url.as_deref()),
        Some("https://x.io/v")
    );
    url_dep.validate("Foo").unwrap();

    let mut gh_dep = dep(r#"{"files":["a"]}"#);
    gh_dep.apply_defaults(&defaults);
    assert!(gh_dep.latest.is_none());
    assert_eq!(gh_dep.repository.as_deref(), Some("https://github.com/a/b"));
}

#[test]
fn default_latest_fills_key_by_key() {
    let defaults: super::DefaultOptions =
        serde_json::from_str(r#"{"latest":{"regex":"v(.+)","selector":"h2"}}"#).unwrap();

    let mut d = dep(
        r#"{"url":"https://x.io/{version}","latest":"https://x.io/changes","files":[{"{url}":"a"}]}"#,
    );
    d.apply_defaults(&defaults);
    let latest = d.latest.clone().unwrap();
    assert_eq!(latest.url.as_deref(), Some("https://x.io/changes"));
    assert_eq!(latest.regex.as_deref(), Some("v(.+)"));
    assert_eq!(latest.selector.as_deref(), Some("h2"));
    d.validate("Foo").unwrap();

    d.strip_defaults(&defaults);
    assert_eq!(
        d.latest,
        Some(super::Latest {
            url: Some("https://x.io/changes".into()),
            ..super::Latest::default()
        })
    );

    let mut d = dep(
        r#"{"url":"https://x.io/{version}","latest":{"url":"https://x.io/v.json","json":"/v"},"files":[{"{url}":"a"}]}"#,
    );
    d.apply_defaults(&defaults);
    let latest = d.latest.clone().unwrap();
    assert_eq!(latest.selector, None);
    assert_eq!(latest.json.as_deref(), Some("/v"));
    d.validate("Foo").unwrap();
}

#[test]
fn default_find_adds_the_lookups_a_dependency_lacks() {
    let defaults: super::DefaultOptions =
        serde_json::from_str(r#"{"latest":{"find":{"file":{"json":"/a"},"sum":{"json":"/s"}}}}"#)
            .unwrap();
    let mut d = dep(
        r#"{"url":"https://x.io/{file}","latest":{"url":"https://x.io/v.json","find":{"file":{"json":"/b"}}},"files":[{"{url}":"a"}]}"#,
    );
    d.apply_defaults(&defaults);
    let find = &d.latest.as_ref().unwrap().find;
    assert_eq!(find["file"].json.as_deref(), Some("/b"));
    assert_eq!(find["sum"].json.as_deref(), Some("/s"));

    d.strip_defaults(&defaults);
    let find = &d.latest.as_ref().unwrap().find;
    assert_eq!(find.keys().collect::<Vec<_>>(), ["file"]);
}

#[test]
fn default_vendor_folder_skips_fonts() {
    let defaults: super::DefaultOptions =
        serde_json::from_str(r#"{"vendorFolder":"./third_party"}"#).unwrap();
    let mut d =
        dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font"}"#);
    d.apply_defaults(&defaults);
    assert_eq!(d.vendor_folder, None);
    assert_eq!(d.folder_key(), Some(crate::fonts::FONT_FOLDER));
    d.validate("Foo").unwrap();

    let mut d = dep(
        r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":"font","vendorFolder":"./third_party"}"#,
    );
    d.strip_defaults(&defaults);
    assert_eq!(d.vendor_folder.as_deref(), Some("./third_party"));
}

#[test]
fn default_install_fills_and_false_opts_out() {
    let fonts: super::DefaultOptions =
        serde_json::from_str(r#"{"install":"font","vendorFolder":"./third_party"}"#).unwrap();
    let mut d = dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"]}"#);
    d.apply_defaults(&fonts);
    assert!(d.installs_fonts());
    assert_eq!(d.vendor_folder, None);
    d.validate("Foo").unwrap();
    d.strip_defaults(&fonts);
    assert_eq!(d.install, None);

    let mut d = dep(r#"{"repository":"https://github.com/a/b","files":["a.ttf"],"install":false}"#);
    d.apply_defaults(&fonts);
    assert!(!d.installs_fonts());
    assert_eq!(d.vendor_folder.as_deref(), Some("./third_party"));
    d.strip_defaults(&fonts);
    assert_eq!(d.install, Some(serde_json::json!(false)));

    // Without a default, `false` says nothing and isn't written.
    d.strip_defaults(&super::DefaultOptions::default());
    assert_eq!(d.install, None);
}

#[test]
fn hash_version_target_resolves_true_to_the_first_file() {
    let d = dep(
        r#"{"repository":"https://github.com/a/b","files":["dist/x.js","y"],"hashVersionFile":true}"#,
    );
    let resolved = d.resolve("b").unwrap();
    assert_eq!(
        resolved.hash_version_target().unwrap().as_deref(),
        Some("dist/x.js")
    );

    let d = dep(
        r#"{"repository":"https://github.com/a/b","files":[{"k":"v"}],"hashVersionFile":true}"#,
    );
    let resolved = d.resolve("b").unwrap();
    assert_eq!(
        resolved.hash_version_target().unwrap().as_deref(),
        Some("k")
    );
}

#[test]
fn hash_version_flag_false_means_track_releases() {
    let d = dep(r#"{"repository":"https://github.com/a/b","files":["x"],"hashVersionFile":false}"#);
    assert_eq!(d.hash_version_file, Some(HashVersionFile::Flag(false)));
    assert!(
        d.resolve("b")
            .unwrap()
            .hash_version_target()
            .unwrap()
            .is_none()
    );
}

#[test]
fn defaults_only_fill_absent_fields() {
    let mut d = dep(r#"{"version": "v1"}"#);
    let defaults: super::DefaultOptions = serde_json::from_str(
        r#"{"repository": "https://github.com/a/b", "version": "v9", "hashVersionFile": true}"#,
    )
    .unwrap();
    d.apply_defaults(&defaults);
    assert_eq!(d.version.as_deref(), Some("v1"));
    assert_eq!(d.repository.as_deref(), Some("https://github.com/a/b"));
    assert_eq!(d.hash_version_file, Some(HashVersionFile::Flag(true)));
}

fn validated(json: &str) -> crate::error::Result<()> {
    dep(json).validate("d")
}

#[test]
fn folders_and_patterns_are_valid_files() {
    validated(r#"{"repository": "https://github.com/a/b", "files": ["docs/*.md", "fonts/"]}"#)
        .unwrap();
    validated(r#"{"repository": "https://github.com/a/b", "files": {"*.md": "docs/"}}"#).unwrap();
}

#[test]
fn malformed_selections_are_refused() {
    for json in [
        r#"{"repository": "https://github.com/a/b", "files": ["a/[b*"]}"#,
        r#"{"repository": "https://github.com/a/b", "files": [{"a/": ["x"]}]}"#,
        r#"{"repository": "https://github.com/a/b", "files": [{"a/*": {"x": "y"}}]}"#,
        r#"{"repository": "https://github.com/a/b", "files": [{"{release}/a.zip": {"x/*": {"x/a": "a"}}}]}"#,
        r#"{"url": "https://x.io/a.zip", "files": {"bin/[*": "bin/"}}"#,
    ] {
        assert!(validated(json).is_err(), "{json}");
    }
}

#[test]
fn a_folder_inside_a_release_is_refused() {
    assert!(
        validated(r#"{"repository": "https://github.com/a/b", "files": ["{release}/dist/"]}"#)
            .is_err()
    );
}

#[test]
fn a_release_asset_pattern_needs_a_name_and_a_valid_glob() {
    let repo = r#""repository": "https://github.com/a/b""#;
    let unnamed = validated(&format!(
        r#"{{{repo}, "files": ["{{release}}/tool-*.exe"]}}"#
    ));
    assert_eq!(
        unnamed.unwrap_err().to_string(),
        "'{release}/tool-*.exe' in vendorDependencies.d is a release asset pattern, so it needs a name to save the asset as"
    );
    assert!(
        validated(&format!(
            r#"{{{repo}, "files": {{"{{release}}/tool-[*.exe": "tool.exe"}}}}"#
        ))
        .is_err()
    );
    for files in [
        r#"{"{release}/tool-*-x64.exe": "tool.exe"}"#,
        r#"{"{release}/tool-{version}-*.zip": ["bin/tool"]}"#,
    ] {
        validated(&format!(r#"{{{repo}, "files": {files}}}"#)).unwrap();
    }
}

#[test]
fn hash_version_file_true_needs_a_single_first_file() {
    for json in [
        r#"{"repository": "https://github.com/a/b", "files": ["fonts/"], "hashVersionFile": true}"#,
        r#"{"repository": "https://github.com/a/b", "files": ["*.md"], "hashVersionFile": true}"#,
    ] {
        assert!(validated(json).is_err(), "{json}");
    }
    validated(
            r#"{"repository": "https://github.com/a/b", "files": ["*.md"], "hashVersionFile": "README.md"}"#,
        )
        .unwrap();
}

#[test]
fn url_filename_shorthand_preserves_templates_and_query_strings() {
    let input = "{url}/go{version}.windows-amd64.msi?mirror=1";
    let raw: RawDependency = serde_json::from_value(serde_json::json!({
        "url":"https://dl.google.com/go", "version":"1.24.1", "files":input
    }))
    .unwrap();
    let resolved = raw.validate_and_resolve("go").unwrap();
    assert_eq!(
        super::files_config_value(&resolved.files, raw.url.as_deref()),
        serde_json::json!(input)
    );
    let lock = crate::lockfile::config_files_to_lock_files(&resolved.files, "1.24.1");
    assert_eq!(
        crate::lockfile::flat_files(&lock),
        ["go1.24.1.windows-amd64.msi"]
    );
}
