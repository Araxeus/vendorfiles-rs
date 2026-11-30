//! The text of a new config: a fresh file in any format, or vendor keys added to `package.json`.

use jsonc_parser::cst::{CstInputValue, CstRootNode};

use crate::config::format::{ConfigFormat, json5_options};
use crate::error::{Result, VendorError};

/// Where editors fetch the config schema from: the one tagged with this build's release, so a
/// config is checked against the keys this binary knows.
pub const SCHEMA_URL: &str = concat!(
    "https://raw.githubusercontent.com/Araxeus/vendorfiles-rs/refs/tags/v",
    env!("CARGO_PKG_VERSION"),
    "/vendorfiles.schema.json"
);

/// A new config file that writes dependencies to `vendor_folder` and lists none yet.
///
/// Each format carries the schema the way its editors look for it.
#[must_use]
pub fn starter(format: ConfigFormat, vendor_folder: &str) -> String {
    match format {
        ConfigFormat::Json => {
            let value = serde_json::json!({
                "$schema": SCHEMA_URL,
                "vendorConfig": { "vendorFolder": vendor_folder },
                "vendorDependencies": {},
            });
            let body = serde_json::to_string_pretty(&value).unwrap_or_default();
            format!("{body}\n")
        }
        ConfigFormat::Yml => {
            let value = serde_json::json!({
                "vendorConfig": { "vendorFolder": vendor_folder },
                "vendorDependencies": {},
            });
            format!(
                "# yaml-language-server: $schema={SCHEMA_URL}\n{}",
                super::yaml_emit::to_string(&value, 2)
            )
        }
        ConfigFormat::Toml => {
            let mut config = toml_edit::Table::new();
            config.insert("vendorFolder", toml_edit::value(vendor_folder));
            config
                .decor_mut()
                .set_prefix(format!("#:schema {SCHEMA_URL}\n\n"));
            let mut dependencies = toml_edit::Table::new();
            dependencies.decor_mut().set_prefix("\n");
            let mut doc = toml_edit::DocumentMut::new();
            doc.insert("vendorConfig", toml_edit::Item::Table(config));
            doc.insert("vendorDependencies", toml_edit::Item::Table(dependencies));
            doc.to_string()
        }
    }
}

/// Adds `vendorConfig` and an empty `vendorDependencies` to the end of a `package.json`,
/// leaving the rest of its text as it was.
///
/// # Errors
///
/// Returns [`VendorError::SerializeConfig`] when the text does not parse or its root is not an
/// object.
pub fn add_to_package_json(text: &str, vendor_folder: &str) -> Result<String> {
    let unwritable = |message: String| VendorError::SerializeConfig {
        path: "package.json".to_owned(),
        message,
    };
    let root = CstRootNode::parse(text, &json5_options()).map_err(|e| unwritable(e.to_string()))?;
    let object = root
        .object_value()
        .ok_or_else(|| unwritable("its root is not an object".to_owned()))?;
    object.append(
        "vendorConfig",
        CstInputValue::Object(vec![(
            "vendorFolder".to_owned(),
            CstInputValue::String(vendor_folder.to_owned()),
        )]),
    );
    object.append("vendorDependencies", CstInputValue::Object(Vec::new()));
    Ok(root.to_string())
}

#[cfg(test)]
mod tests {
    use super::{SCHEMA_URL, add_to_package_json, starter};
    use crate::config::{ConfigDocument, ConfigFormat};
    use crate::model::RawDependency;
    use std::path::Path;

    #[test]
    fn each_format_starts_with_its_schema_and_folder() {
        assert_eq!(
            starter(ConfigFormat::Yml, "./vendor"),
            format!(
                "# yaml-language-server: $schema={SCHEMA_URL}\nvendorConfig:\n  vendorFolder: ./vendor\nvendorDependencies: {{}}\n"
            )
        );
        assert_eq!(
            starter(ConfigFormat::Toml, "./vendor"),
            format!(
                "#:schema {SCHEMA_URL}\n\n[vendorConfig]\nvendorFolder = \"./vendor\"\n\n[vendorDependencies]\n"
            )
        );
        assert_eq!(
            starter(ConfigFormat::Json, "./vendor"),
            format!(
                "{{\n  \"$schema\": \"{SCHEMA_URL}\",\n  \"vendorConfig\": {{\n    \"vendorFolder\": \"./vendor\"\n  }},\n  \"vendorDependencies\": {{}}\n}}\n"
            )
        );
    }

    #[test]
    fn a_folder_that_needs_quoting_is_quoted() {
        let yml = starter(ConfigFormat::Yml, "a: b");
        let parsed = ConfigFormat::Yml
            .parse(&yml, Path::new("vendor.yml"))
            .unwrap();
        assert_eq!(parsed["vendorConfig"]["vendorFolder"], "a: b");
    }

    #[test]
    fn every_starter_takes_a_first_dependency() {
        let dependency: RawDependency = serde_json::from_value(serde_json::json!({
            "repository": "https://github.com/a/b",
            "files": ["x"],
        }))
        .unwrap();
        for format in [ConfigFormat::Json, ConfigFormat::Yml, ConfigFormat::Toml] {
            let text = starter(format, "./vendor");
            let path = Path::new("vendor");
            let mut doc = ConfigDocument::parse(format, &text, path).unwrap();
            doc.upsert_dependency("b", &dependency).unwrap();
            let parsed = format.parse(&doc.render(), path).unwrap();
            assert_eq!(
                parsed["vendorDependencies"]["b"]["repository"],
                "https://github.com/a/b",
                "{format:?}:\n{}",
                doc.render()
            );
            assert_eq!(parsed["vendorConfig"]["vendorFolder"], "./vendor");
        }
    }

    #[test]
    fn package_json_gains_the_keys_and_keeps_its_own() {
        let text = "{\n  \"name\": \"app\",\n  \"version\": \"1.0.0\"\n}\n";
        let edited = add_to_package_json(text, "./vendor").unwrap();
        assert!(edited.starts_with("{\n  \"name\": \"app\",\n  \"version\": \"1.0.0\",\n"));
        let parsed = ConfigFormat::Json
            .parse(&edited, Path::new("package.json"))
            .unwrap();
        assert_eq!(parsed["vendorConfig"]["vendorFolder"], "./vendor");
        assert_eq!(parsed["vendorDependencies"], serde_json::json!({}));
    }
}
