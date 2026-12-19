//! Configuration: `~/.config/one-place/config.toml`.
//!
//! ```toml
//! [ui]
//! theme = "dark"            # "light" | "dark" | "system" (default)
//! reduced_motion = false
//!
//! [sources.gitlab-work]     # instance name — arbitrary, `[a-z0-9_-]+`
//! plugin = "gitlab"         # registry id of the plugin crate
//! enabled = true           # default true; flipping this = swap in/out
//! base_url = "https://gitlab.example.com"   # plugin-specific keys below
//!
//! [sources.github]
//! plugin = "github"
//! enabled = false
//! ```
//!
//! Enabling, disabling, adding, removing, or reconfiguring an instance is
//! a supervisor restart of that instance — no app restart, no data loss:
//! items and triage stay and queries converge as tasks come and go. Only
//! secrets live outside this file (OS keychain).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("serialize: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("invalid instance name {name:?}: must match [a-zA-Z0-9_-]+ and be 64 bytes or fewer")]
    InvalidInstance { name: String },
    #[error("source {instance:?} must set `plugin`")]
    MissingPlugin { instance: String },
}

pub type Result<T> = std::result::Result<T, Error>;

const CONFIG_SUBDIR: &str = "one-place";
const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    /// "light" | "dark" | "system".
    pub theme: Option<String>,
    /// Disable non-essential animation.
    pub reduced_motion: Option<bool>,
    /// Show the left rail. Absent = show (first-run orientation);
    /// toggled via Cmd+B / the Cmd+K palette and persisted like the
    /// other ui prefs.
    pub sidebar_open: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceConfig {
    /// Registry id of the plugin (`github`, `gitlab`, `slack`,
    /// `graph-mail`, `mock`).
    pub plugin: String,
    /// Default true; false stops the instance without touching its data.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Plugin-specific option table, interpreted by the plugin alone.
    #[serde(flatten)]
    pub options: toml::Table,
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub ui: UiConfig,
    pub sources: BTreeMap<String, SourceConfig>,
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        let dir = dirs::config_dir()
            .ok_or_else(|| Error::Io(std::io::Error::other("no config dir on this platform")))?;
        Ok(dir.join(CONFIG_SUBDIR).join(CONFIG_FILE))
    }

    /// Load from the default path; a missing file is the empty config
    /// (first run), any other error is surfaced.
    pub fn load_default() -> Result<Self> {
        Self::load_from(Self::default_path()?)
    }

    pub fn load_from(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let config: Config = toml::from_str(&text)?;
                config.validate()?;
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, toml::to_string_pretty(self)?)?;
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        for (name, source) in &self.sources {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(Error::InvalidInstance { name: name.clone() });
            }
            if source.plugin.is_empty() {
                return Err(Error::MissingPlugin {
                    instance: name.clone(),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn parses_full_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one-place/config.toml");
        write(
            &path,
            r#"
[ui]
theme = "dark"
reduced_motion = true

[sources.gitlab-work]
plugin = "gitlab"
base_url = "https://gitlab.example.com"

[sources.github]
plugin = "github"
enabled = false
"#,
        );
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.ui.theme.as_deref(), Some("dark"));
        assert!(config.ui.reduced_motion.unwrap());
        assert_eq!(
            config.ui.sidebar_open, None,
            "pre-change configs without sidebar_open still load (key is optional on read)"
        );
        assert_eq!(config.sources.len(), 2);
        let gl = &config.sources["gitlab-work"];
        assert!(gl.enabled, "enabled defaults to true");
        assert!(gl.plugin == "gitlab");
        assert_eq!(
            gl.options.get("base_url").and_then(|v| v.as_str()),
            Some("https://gitlab.example.com")
        );
        assert!(!config.sources["github"].enabled);
    }

    #[test]
    fn missing_file_is_default_and_roundtrip_survives_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope/config.toml");
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config, Config::default());

        let mut config = Config::default();
        config.sources.insert(
            "slack-acme".into(),
            SourceConfig {
                plugin: "slack".into(),
                enabled: true,
                options: {
                    let mut t = toml::Table::new();
                    t.insert("poll_secs".into(), 30.into());
                    t
                },
            },
        );
        let path = dir.path().join("a/config.toml");
        config.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), config);
    }

    #[test]
    fn rejects_bad_instance_names_and_missing_plugin() {
        let mut config = Config::default();
        config.sources.insert(
            "bad name!".into(),
            SourceConfig {
                plugin: "x".into(),
                enabled: true,
                options: toml::Table::new(),
            },
        );
        assert!(matches!(
            config.validate(),
            Err(Error::InvalidInstance { .. })
        ));

        let mut config = Config::default();
        config.sources.insert(
            "ok-name".into(),
            SourceConfig {
                plugin: String::new(),
                enabled: true,
                options: toml::Table::new(),
            },
        );
        assert!(matches!(
            config.validate(),
            Err(Error::MissingPlugin { .. })
        ));
    }
}
