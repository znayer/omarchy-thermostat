//! XDG configuration persistence (`config.toml`) and system keyring secret storage.

use crate::domain::TempUnitPreference;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::RwLock;
use thiserror::Error;

/// System keyring service identifier.
pub const KEYRING_SERVICE: &str = "omarchy-thermostat";
/// Default local OAuth callback port (`http://127.0.0.1:8484/callback`).
pub const DEFAULT_OAUTH_PORT: u16 = 8484;

const KEY_CLIENT_SECRET: &str = "client_secret";
const KEY_ACCESS_TOKEN: &str = "access_token";
const KEY_REFRESH_TOKEN: &str = "refresh_token";
const KEY_TOKEN_EXPIRY: &str = "token_expiry";

/// Errors from reading/writing `config.toml` or accessing the system keyring.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Could not determine XDG config directory")]
    NoConfigDir,

    #[error("Failed to read or write config file: {0}")]
    Io(#[from] std::io::Error),

    #[error("Failed to parse config.toml: {0}")]
    TomlDeserialize(#[from] toml::de::Error),

    #[error("Failed to serialize config.toml: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    #[error(
        "Can’t open your system keyring. Unlock it (GNOME Keyring or KWallet), then try again."
    )]
    KeyringUnavailable,
}

/// Keeps the technical cause in the log and out of the user's face.
fn keyring_error(cause: impl std::fmt::Display) -> ConfigError {
    tracing::warn!("system keyring unavailable: {cause}");
    ConfigError::KeyringUnavailable
}

/// Non-secret user preferences and SDM identifiers stored at `~/.config/omarchy-thermostat/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub project_id: Option<String>,
    pub client_id: Option<String>,
    pub oauth_port: u16,
    pub temperature_unit: TempUnitPreference,
    pub auto_exit_eco_on_temp_adjust: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            project_id: None,
            client_id: None,
            oauth_port: DEFAULT_OAUTH_PORT,
            temperature_unit: TempUnitPreference::Auto,
            auto_exit_eco_on_temp_adjust: false,
        }
    }
}

impl AppConfig {
    /// Returns the default XDG config file path (`$XDG_CONFIG_HOME/omarchy-thermostat/config.toml`).
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        let base = directories::BaseDirs::new().ok_or(ConfigError::NoConfigDir)?;
        Ok(base
            .config_dir()
            .join("omarchy-thermostat")
            .join("config.toml"))
    }

    /// Loads config from the default XDG path, returning defaults if the file does not exist yet.
    pub fn load_default() -> Result<Self, ConfigError> {
        let path = Self::default_path()?;
        Self::load_from_path(&path)
    }

    /// Loads config from a specific path, returning defaults if the file does not exist yet.
    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(path)?;
        let mut cfg: Self = toml::from_str(&content)?;
        cfg.sanitize();
        Ok(cfg)
    }

    /// Saves config atomically to the default XDG path.
    pub fn save_default(&self) -> Result<(), ConfigError> {
        let path = Self::default_path()?;
        self.save_to_path(&path)
    }

    /// Saves config atomically via temp file + rename in the same directory.
    pub fn save_to_path(&self, path: &Path) -> Result<(), ConfigError> {
        let mut sanitized = self.clone();
        sanitized.sanitize();

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let serialized = toml::to_string_pretty(&sanitized)?;
        let tmp_name = format!(
            ".{}.tmp.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config.toml"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);

        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(serialized.as_bytes())?;
            file.sync_all()?;
        }

        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Restores a missing port and trims empty identifiers.
    pub fn sanitize(&mut self) {
        if self.oauth_port == 0 {
            self.oauth_port = DEFAULT_OAUTH_PORT;
        }
        self.project_id = trim_opt(self.project_id.take());
        self.client_id = trim_opt(self.client_id.take());
    }

    /// Redirect URI formatted for Google Cloud Console OAuth Web Client configuration.
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.oauth_port)
    }
}

fn trim_opt(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Sensitive OAuth credentials & tokens stored exclusively in the system keyring.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct StoredSecrets {
    pub client_secret: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub token_expiry: Option<DateTime<Utc>>,
}

impl StoredSecrets {
    /// True if all credentials needed to authenticate or refresh against SDM exist.
    pub fn is_authenticated(&self) -> bool {
        self.client_secret.is_some()
            && (self.refresh_token.is_some() || self.access_token.is_some())
    }
}

/// Redacted `Debug` implementation so secrets can never leak into logs or panic messages.
impl fmt::Debug for StoredSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSecrets")
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_expiry", &self.token_expiry)
            .finish()
    }
}

/// Storage abstraction for secrets (system keyring in production, in-memory in tests/demo).
pub trait SecretStore: Send + Sync {
    fn load_secrets(&self) -> Result<StoredSecrets, ConfigError>;
    fn save_secrets(&self, secrets: &StoredSecrets) -> Result<(), ConfigError>;
    fn clear_secrets(&self) -> Result<(), ConfigError>;
}

/// Production [`SecretStore`] backed by the Linux Secret Service (`org.freedesktop.secrets`) via `keyring`.
#[derive(Debug, Default)]
pub struct KeyringSecretStore;

impl KeyringSecretStore {
    fn entry(key: &str) -> Result<keyring::Entry, ConfigError> {
        keyring::Entry::new(KEYRING_SERVICE, key).map_err(keyring_error)
    }

    fn get_optional(key: &str) -> Result<Option<String>, ConfigError> {
        let entry = Self::entry(key)?;
        match entry.get_password() {
            Ok(val) if !val.is_empty() => Ok(Some(val)),
            Ok(_) => Ok(None),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(keyring_error(e)),
        }
    }

    fn set_or_delete(key: &str, value: Option<&str>) -> Result<(), ConfigError> {
        let entry = Self::entry(key)?;
        match value.filter(|v| !v.is_empty()) {
            Some(secret) => entry.set_password(secret).map_err(keyring_error),
            None => match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(keyring_error(e)),
            },
        }
    }
}

impl SecretStore for KeyringSecretStore {
    fn load_secrets(&self) -> Result<StoredSecrets, ConfigError> {
        let client_secret = Self::get_optional(KEY_CLIENT_SECRET)?;
        let access_token = Self::get_optional(KEY_ACCESS_TOKEN)?;
        let refresh_token = Self::get_optional(KEY_REFRESH_TOKEN)?;
        let token_expiry = Self::get_optional(KEY_TOKEN_EXPIRY)?
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        Ok(StoredSecrets {
            client_secret,
            access_token,
            refresh_token,
            token_expiry,
        })
    }

    fn save_secrets(&self, secrets: &StoredSecrets) -> Result<(), ConfigError> {
        Self::set_or_delete(KEY_CLIENT_SECRET, secrets.client_secret.as_deref())?;
        Self::set_or_delete(KEY_ACCESS_TOKEN, secrets.access_token.as_deref())?;
        Self::set_or_delete(KEY_REFRESH_TOKEN, secrets.refresh_token.as_deref())?;
        let expiry_str = secrets.token_expiry.map(|dt| dt.to_rfc3339());
        Self::set_or_delete(KEY_TOKEN_EXPIRY, expiry_str.as_deref())?;
        Ok(())
    }

    fn clear_secrets(&self) -> Result<(), ConfigError> {
        Self::set_or_delete(KEY_CLIENT_SECRET, None)?;
        Self::set_or_delete(KEY_ACCESS_TOKEN, None)?;
        Self::set_or_delete(KEY_REFRESH_TOKEN, None)?;
        Self::set_or_delete(KEY_TOKEN_EXPIRY, None)?;
        Ok(())
    }
}

/// Thread-safe in-memory [`SecretStore`] for tests.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    inner: RwLock<StoredSecrets>,
}

#[cfg(test)]
impl SecretStore for MemorySecretStore {
    fn load_secrets(&self) -> Result<StoredSecrets, ConfigError> {
        Ok(self.inner.read().expect("memory store poisoned").clone())
    }

    fn save_secrets(&self, secrets: &StoredSecrets) -> Result<(), ConfigError> {
        *self.inner.write().expect("memory store poisoned") = secrets.clone();
        Ok(())
    }

    fn clear_secrets(&self) -> Result<(), ConfigError> {
        *self.inner.write().expect("memory store poisoned") = StoredSecrets::default();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn config_atomic_save_and_load_round_trip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("omarchy-thermostat").join("config.toml");

        let cfg = AppConfig {
            project_id: Some("1234-5678-uuid".to_string()),
            client_id: Some("client.apps.googleusercontent.com".to_string()),
            oauth_port: 8485,
            temperature_unit: TempUnitPreference::Celsius,
            auto_exit_eco_on_temp_adjust: true,
        };

        cfg.save_to_path(&path).unwrap();
        assert!(path.exists());

        let loaded = AppConfig::load_from_path(&path).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn config_restores_a_missing_port() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");

        let cfg = AppConfig {
            oauth_port: 0,
            ..Default::default()
        };
        cfg.save_to_path(&path).unwrap();

        let loaded = AppConfig::load_from_path(&path).unwrap();
        assert_eq!(loaded.oauth_port, DEFAULT_OAUTH_PORT);
    }

    #[test]
    fn stored_secrets_debug_is_always_redacted() {
        let secrets = StoredSecrets {
            client_secret: Some("super-secret-client".to_string()),
            access_token: Some("ya29.super-secret-access".to_string()),
            refresh_token: Some("1//super-secret-refresh".to_string()),
            token_expiry: Some(Utc::now()),
        };
        let dbg = format!("{secrets:?}");
        assert!(!dbg.contains("super-secret-client"));
        assert!(!dbg.contains("super-secret-access"));
        assert!(!dbg.contains("super-secret-refresh"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn memory_secret_store_lifecycle() {
        let store = MemorySecretStore::default();
        assert!(!store.load_secrets().unwrap().is_authenticated());

        let secrets = StoredSecrets {
            client_secret: Some("sec".to_string()),
            access_token: Some("acc".to_string()),
            refresh_token: Some("ref".to_string()),
            token_expiry: Some(Utc::now()),
        };
        store.save_secrets(&secrets).unwrap();
        assert_eq!(store.load_secrets().unwrap(), secrets);
        assert!(store.load_secrets().unwrap().is_authenticated());

        store.clear_secrets().unwrap();
        assert!(!store.load_secrets().unwrap().is_authenticated());
    }
}
