//! Login flows and the per-instance [`PluginContext`] handed to `run`.

use std::sync::Arc;

use serde::de::DeserializeOwned;

use crate::cursor::Cursor;
use crate::secrets::{ScopedSecretStore, SecretStore};

/// How a plugin asks the user to log in. Exactly one of these is in flight
/// per instance at a time; the answer comes back as
/// [`crate::ControlMsg::AuthAnswer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPrompt {
    /// The user pastes a secret (PAT, bot token, app password). `label`
    /// names the secret in a human sentence ("Paste your GitHub personal
    /// access token"). `secret_key` is the key it will be stored under.
    PasteSecret { label: String, secret_key: String },
    /// Open a URL in the browser; the host runs an ephemeral loopback
    /// server and returns the redirect as `AuthAnswer::Redirect`.
    /// Plugins doing OAuth2 PKCE embed their `state` in the URL themselves.
    AuthorizeUrl { url: String },
    /// Device-code flow: show `code`, user enters it at `url`.
    DeviceCode { code: String, url: String },
}

/// Everything a plugin needs at runtime, scoped to one instance.
#[derive(Clone)]
pub struct PluginContext {
    /// The configured instance name (`github-work`, `slack-acme`, …).
    pub instance: String,
    /// Raw `[sources.<instance>]` table. Plugins deserialize their own
    /// typed options struct from this (`options::parse::<T>()`); the host
    /// never interprets plugin keys. GitHub/GitLab read `base_url` here for
    /// self-hosted.
    pub options: Options,
    /// Keychain-backed secret access, pre-scoped to this instance.
    pub secrets: ScopedSecretStore,
    /// Shared HTTP client (rustls, no cookies, shared connection pool).
    pub http: reqwest::Client,
    /// Loopback redirect server config for OAuth-style flows.
    pub loopback: LoopbackConfig,
    /// The instance's saved sync position, loaded by the supervisor when
    /// the task starts. Plugins keep it in memory and send updates with
    /// each batch; the host persists only what arrives on the wire.
    pub cursor: Cursor,
}

/// A `[sources.X]` table as raw values, with typed extraction.
#[derive(Debug, Clone, Default)]
pub struct Options {
    raw: serde_json::Map<String, serde_json::Value>,
}

impl Options {
    pub fn from_map(raw: serde_json::Map<String, serde_json::Value>) -> Self {
        Self { raw }
    }

    pub fn from_toml(table: &toml::Table) -> Self {
        let raw = serde_json::to_value(table)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        Self { raw }
    }

    /// Deserialize this plugin's typed options struct.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, OptionsError> {
        let value = serde_json::Value::Object(self.raw.clone());
        serde_json::from_value(value).map_err(|e| OptionsError {
            message: e.to_string(),
        })
    }

    /// A single raw value lookup.
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.raw.get(key)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid plugin options: {message}")]
pub struct OptionsError {
    pub message: String,
}

/// Where the host will stand up the ephemeral loopback redirect server.
#[derive(Debug, Clone)]
pub struct LoopbackConfig {
    /// `None` = pick an ephemeral port.
    pub port: Option<u16>,
    /// Redirect path the provider is configured with.
    pub redirect_path: String,
}

impl Default for LoopbackConfig {
    fn default() -> Self {
        Self {
            port: None,
            redirect_path: "/callback".into(),
        }
    }
}

impl LoopbackConfig {
    /// The `redirect_uri` an OAuth plugin should register: a loopback URI
    /// per RFC 8252. The port is what the host *will bind*; when `port` is
    /// ephemeral the host rewrites this via the bound port before handing
    /// the context to the plugin.
    pub fn redirect_uri(&self) -> String {
        let port = self
            .port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "0".into());
        format!("http://localhost:{port}{}", self.redirect_path)
    }
}

impl PluginContext {
    /// Build a context for tests or embedders that don't need secrets or
    /// a custom HTTP client.
    pub fn new(instance: impl Into<String>) -> Self {
        Self {
            instance: instance.into(),
            options: Options::default(),
            secrets: ScopedSecretStore::new(
                Arc::new(crate::secrets::InMemorySecretStore::default()) as Arc<dyn SecretStore>,
                String::new(),
            ),
            http: reqwest::Client::new(),
            loopback: LoopbackConfig::default(),
            cursor: Cursor::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse_typed_struct() {
        let mut raw = serde_json::Map::new();
        raw.insert("base_url".into(), "https://ghe.acme.io".into());
        raw.insert("page_size".into(), 30.into());
        let mut table = toml::Table::new();
        table.insert("base_url".into(), "https://ghe.acme.io".into());
        table.insert("page_size".into(), 30.into());

        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct Gh {
            base_url: String,
            page_size: u32,
        }
        let gh: Gh = Options::from_toml(&table).parse().unwrap();
        assert_eq!(gh.base_url, "https://ghe.acme.io");
        assert_eq!(gh.page_size, 30);

        let missing: Result<Gh, _> = Options::from_map(
            std::iter::once(("page_size".to_owned(), serde_json::json!(1))).collect(),
        )
        .parse();
        assert!(missing.is_err());
        let _ = raw;
    }

    #[test]
    fn loopback_uri_defaults_to_ephemeral() {
        assert_eq!(
            LoopbackConfig::default().redirect_uri(),
            "http://localhost:0/callback"
        );
        let fixed = LoopbackConfig {
            port: Some(47321),
            redirect_path: "/done".into(),
        };
        assert_eq!(fixed.redirect_uri(), "http://localhost:47321/done");
    }
}
