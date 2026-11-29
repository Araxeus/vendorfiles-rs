//! `vendor init` - create a config file.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Input, Select};
use vendorfiles_core::config::starter::{add_to_package_json, starter};
use vendorfiles_core::config::{self, CONFIG_FILE_NAMES, PACKAGE_JSON};
use vendorfiles_core::{ConfigFormat, fsx, ui};

/// The config files `vendor init` offers to create, in the order it lists them.
const OFFERED: [&str; 3] = ["vendor.yml", "vendor.toml", "vendor.json"];

/// Files that mark a project whose tooling prefers TOML.
const TOML_PROJECTS: [&str; 2] = ["Cargo.toml", "pyproject.toml"];

/// Files that mark a project whose package manager already owns `./vendor`.
const VENDOR_FOLDER_TAKEN: [&str; 3] = ["go.mod", "composer.json", "Gemfile"];

/// Where a new config goes, and which file it is when that is already decided.
pub(super) struct Target {
    pub folder: PathBuf,
    pub name: Option<&'static str>,
}

impl Target {
    /// Works out the target from what the user typed, or the folder the config search starts
    /// in when they typed nothing.
    ///
    /// `given` is a format word (`toml`), a config file path, or a folder.
    pub fn resolve(given: Option<&str>) -> Result<Self> {
        let format = given.and_then(named_by_format);
        let start = fsx::normalize(&config::search_start(given.filter(|_| format.is_none())));
        let file_name = start
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();

        let (folder, name) = if let Some(name) = config_name(file_name) {
            let folder = start
                .parent()
                .map_or_else(|| start.clone(), Path::to_path_buf);
            (folder, Some(name))
        } else if start.is_file() || has_config_extension(file_name) {
            bail!(
                "{} is not a config file name. Use one of {}",
                start.display(),
                CONFIG_FILE_NAMES.join(", ")
            );
        } else {
            (start, None)
        };
        Ok(Self {
            folder,
            name: format.or(name),
        })
    }

    /// Fails when the folder already has a config, or when `package.json` is asked for and
    /// there is none to add to.
    pub async fn check(&self) -> Result<()> {
        if let Some(existing) = config::config_in(&self.folder).await {
            bail!("a config already exists at {}", existing.display());
        }
        if self.name == Some(PACKAGE_JSON) && !self.folder.join(PACKAGE_JSON).is_file() {
            bail!("there is no package.json in {}", self.folder.display());
        }
        Ok(())
    }

    /// The config file to create when nobody chooses one: TOML in a Rust or Python project,
    /// YAML everywhere else.
    pub fn default_name(&self) -> &'static str {
        if TOML_PROJECTS
            .iter()
            .any(|marker| self.folder.join(marker).is_file())
        {
            "vendor.toml"
        } else {
            "vendor.yml"
        }
    }

    /// The `vendorFolder` to write when nobody chooses one. Go, PHP and Ruby keep their own
    /// dependencies in `./vendor`.
    pub fn default_vendor_folder(&self) -> &'static str {
        if VENDOR_FOLDER_TAKEN
            .iter()
            .any(|marker| self.folder.join(marker).is_file())
        {
            "./vendorfiles"
        } else {
            "./vendor"
        }
    }

    /// Writes the config and says so. `package.json` gains the vendor keys; any other name
    /// becomes a new file.
    pub async fn create(&self, name: &str, vendor_folder: &str) -> Result<PathBuf> {
        tokio::fs::create_dir_all(&self.folder)
            .await
            .with_context(|| format!("Could not create {}", self.folder.display()))?;
        let path = self.folder.join(name);
        let text = if name == PACKAGE_JSON {
            let text = tokio::fs::read_to_string(&path)
                .await
                .with_context(|| format!("Could not read {}", path.display()))?;
            add_to_package_json(&text, vendor_folder)?
        } else {
            starter(ConfigFormat::from_path(&path), vendor_folder)
        };
        fsx::write_atomic(&path, &text)
            .await
            .with_context(|| format!("Could not write {}", path.display()))?;
        if name == PACKAGE_JSON {
            ui::success(format!("Added vendor keys to {}", path.display()));
        } else {
            ui::success(format!("Created {}", path.display()));
        }
        Ok(path)
    }
}

/// `vendor init [format/path]`.
pub(super) async fn init(given: Option<&str>, folder: Option<&str>, ask: bool) -> Result<()> {
    let target = Target::resolve(given)?;
    target.check().await?;

    let name = match target.name {
        Some(name) => name,
        None if ask => {
            let mut choices = OFFERED.to_vec();
            if config::unclaimed_package_json(&target.folder)
                .await
                .is_some()
            {
                choices.push(PACKAGE_JSON);
            }
            let default = target.default_name();
            let picked = prompt(move || {
                Select::with_theme(&ColorfulTheme::default())
                    .with_prompt("Config file")
                    .items(&choices)
                    .default(choices.iter().position(|c| *c == default).unwrap_or(0))
                    .interact_opt()
                    .map(|index| index.map(|index| choices[index]))
            })
            .await?;
            let Some(name) = picked else {
                return Ok(());
            };
            name
        }
        None => target.default_name(),
    };

    let vendor_folder = match folder {
        Some(folder) => folder.to_owned(),
        None if ask => {
            let default = target.default_vendor_folder().to_owned();
            prompt(move || {
                Input::<String>::with_theme(&ColorfulTheme::default())
                    .with_prompt("Vendor folder")
                    .default(default)
                    .interact_text()
            })
            .await?
        }
        None => target.default_vendor_folder().to_owned(),
    };

    target.create(name, &vendor_folder).await?;
    Ok(())
}

/// Offers to create the config `install` could not find, in the folder `config` names or the
/// one the search started in. Returns whether one was created.
pub(super) async fn offer(config: Option<&str>) -> Result<bool> {
    let Ok(target) = Target::resolve(config) else {
        return Ok(false);
    };
    if target.check().await.is_err() {
        return Ok(false);
    }
    let mut choices = vec![target.name.unwrap_or_else(|| target.default_name())];
    if target.name.is_none()
        && config::unclaimed_package_json(&target.folder)
            .await
            .is_some()
    {
        choices.push(PACKAGE_JSON);
    }
    let mut labels: Vec<String> = choices
        .iter()
        .map(|name| {
            if *name == PACKAGE_JSON {
                "Add vendor keys to package.json".to_owned()
            } else {
                format!("Create {name}")
            }
        })
        .collect();
    labels.push("Cancel".to_owned());

    // A long path wraps, and a wrapped prompt leaves a stale line behind when it redraws.
    let here = std::env::current_dir().is_ok_and(|cwd| fsx::normalize(&cwd) == target.folder);
    let question = if here {
        "No vendor config in this folder".to_owned()
    } else {
        format!("No vendor config in {}", target.folder.display())
    };
    let picked = prompt(move || {
        Select::with_theme(&ColorfulTheme::default())
            .with_prompt(question)
            .items(&labels)
            .default(0)
            .interact_opt()
    })
    .await?;
    let Some(name) = picked.and_then(|index| choices.get(index).copied()) else {
        return Ok(false);
    };
    target.create(name, target.default_vendor_folder()).await?;
    Ok(true)
}

/// Whether to ask questions: a person is at the terminal, and `--plain` did not ask for plain
/// lines.
pub(super) fn can_ask(plain: bool) -> bool {
    !plain && std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Runs a blocking prompt off the async runtime.
pub(super) async fn prompt<T: Send + 'static>(
    ask: impl FnOnce() -> dialoguer::Result<T> + Send + 'static,
) -> Result<T> {
    Ok(tokio::task::spawn_blocking(ask).await??)
}

/// The config file a format word names: `toml` names `vendor.toml`.
fn named_by_format(word: &str) -> Option<&'static str> {
    CONFIG_FILE_NAMES
        .into_iter()
        .find(|name| name.strip_prefix("vendor.") == Some(word))
}

/// `file_name` when it is one of the names the config search looks for.
fn config_name(file_name: &str) -> Option<&'static str> {
    CONFIG_FILE_NAMES
        .into_iter()
        .find(|name| *name == file_name)
}

fn has_config_extension(file_name: &str) -> bool {
    Path::new(file_name)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| named_by_format(extension).is_some())
}

#[cfg(test)]
mod tests {
    use super::{config_name, has_config_extension, named_by_format};

    #[test]
    fn format_words_name_their_vendor_file() {
        assert_eq!(named_by_format("toml"), Some("vendor.toml"));
        assert_eq!(named_by_format("yaml"), Some("vendor.yaml"));
        assert_eq!(named_by_format("json5"), Some("vendor.json5"));
        assert_eq!(named_by_format("package.json"), None);
        assert_eq!(named_by_format("tools"), None);
    }

    #[test]
    fn only_searched_names_are_config_names() {
        assert_eq!(config_name("package.json"), Some("package.json"));
        assert_eq!(config_name("vendor.yml"), Some("vendor.yml"));
        assert_eq!(config_name("deps.toml"), None);
        assert!(has_config_extension("deps.toml"));
        assert!(!has_config_extension("tools"));
    }
}
