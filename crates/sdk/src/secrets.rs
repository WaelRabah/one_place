//! Secrets: the OS keychain behind a small trait, scoped per instance.
//!
//! Tokens never live in `config.toml` or the database. Every entry is
//! `service = "one-place"` and `account = "<instance>:<key>"`, so a
//! disabled instance keeps its token (re-enabling is silent) and a removed
//! instance's secrets can be swept by prefix.

use std::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("keychain unavailable: {0}")]
    Backend(String),
    #[error("secret not found: {account}")]
    NotFound { account: String },
}

/// Platform keychain access. The host constructs one implementation and the
/// supervisor hands each plugin a pre-scoped view.
pub trait SecretStore: Send + Sync {
    fn set(&self, instance: &str, key: &str, value: &str) -> Result<(), SecretError>;
    fn get(&self, instance: &str, key: &str) -> Result<Option<String>, SecretError>;
    fn delete(&self, instance: &str, key: &str) -> Result<(), SecretError>;
}

/// The `account` name a secret is stored under. Exposed as a function so
/// tests can assert the naming convention without a keychain.
pub fn account_name(instance: &str, key: &str) -> String {
    format!("{instance}:{key}")
}

/// macOS / Linux / Windows keychain via the `keyring` crate.
#[derive(Debug, Default)]
pub struct KeychainStore {
    _private: (),
}

impl KeychainStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for KeychainStore {
    fn set(&self, instance: &str, key: &str, value: &str) -> Result<(), SecretError> {
        keyring::Entry::new("one-place", &account_name(instance, key))
            .and_then(|e| e.set_password(value))
            .map_err(|e| SecretError::Backend(e.to_string()))
    }

    fn get(&self, instance: &str, key: &str) -> Result<Option<String>, SecretError> {
        match keyring::Entry::new("one-place", &account_name(instance, key)) {
            Ok(entry) => match entry.get_password() {
                Ok(value) => Ok(Some(value)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(SecretError::Backend(e.to_string())),
            },
            Err(e) => Err(SecretError::Backend(e.to_string())),
        }
    }

    fn delete(&self, instance: &str, key: &str) -> Result<(), SecretError> {
        match keyring::Entry::new("one-place", &account_name(instance, key)) {
            Ok(entry) => match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(SecretError::Backend(e.to_string())),
            },
            Err(e) => Err(SecretError::Backend(e.to_string())),
        }
    }
}

/// In-memory store for tests and embedded contexts. A footnote, not an
/// option, in production: tokens placed here vanish on restart, so the
/// host only ever constructs [`KeychainStore`].
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    cells: Mutex<std::collections::HashMap<String, String>>,
}

impl SecretStore for InMemorySecretStore {
    fn set(&self, instance: &str, key: &str, value: &str) -> Result<(), SecretError> {
        self.cells
            .lock()
            .expect("secret store poisoned")
            .insert(account_name(instance, key), value.to_owned());
        Ok(())
    }

    fn get(&self, instance: &str, key: &str) -> Result<Option<String>, SecretError> {
        Ok(self
            .cells
            .lock()
            .expect("secret store poisoned")
            .get(&account_name(instance, key))
            .cloned())
    }

    fn delete(&self, instance: &str, key: &str) -> Result<(), SecretError> {
        self.cells
            .lock()
            .expect("secret store poisoned")
            .remove(&account_name(instance, key));
        Ok(())
    }
}

/// The view handed to a plugin: fixed instance, full keys.
#[derive(Clone)]
pub struct ScopedSecretStore {
    store: std::sync::Arc<dyn SecretStore>,
    instance: String,
}

impl ScopedSecretStore {
    pub fn new(store: std::sync::Arc<dyn SecretStore>, instance: impl Into<String>) -> Self {
        Self {
            store,
            instance: instance.into(),
        }
    }

    pub fn set(&self, key: &str, value: &str) -> Result<(), SecretError> {
        self.store.set(&self.instance, key, value)
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        self.store.get(&self.instance, key)
    }

    pub fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.store.delete(&self.instance, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn scoped(instance: &str) -> ScopedSecretStore {
        ScopedSecretStore::new(
            Arc::new(InMemorySecretStore::default()) as Arc<dyn SecretStore>,
            instance,
        )
    }

    #[test]
    fn scoping_isolates_instances() {
        let gh = scoped("github-work");
        let gl = scoped("gitlab-work");
        gh.set("token", "gh-value").unwrap();
        gl.set("token", "gl-value").unwrap();
        assert_eq!(gh.get("token").unwrap().as_deref(), Some("gh-value"));
        assert_eq!(gl.get("token").unwrap().as_deref(), Some("gl-value"));
    }

    #[test]
    fn missing_secret_is_none_and_delete_is_idempotent() {
        let gh = scoped("github-work");
        assert_eq!(gh.get("token").unwrap(), None);
        gh.set("token", "x").unwrap();
        gh.delete("token").unwrap();
        gh.delete("token").unwrap(); // no error on missing
        assert_eq!(gh.get("token").unwrap(), None);
    }

    #[test]
    fn account_names_are_instance_scoped() {
        assert_eq!(account_name("gh", "token"), "gh:token");
    }
}
