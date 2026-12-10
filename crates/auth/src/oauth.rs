//! `OAuth2` token storage.
//!
//! Token storage: `~/.crab/auth/tokens.json` — stores per-provider tokens
//! with access token, refresh token, and expiry timestamp.

use std::path::{Path, PathBuf};

use crab_utils::time::epoch_secs;

use serde::{Deserialize, Serialize};

use crate::error::AuthError;

/// Default token file location within the crab config directory.
const TOKEN_DIR: &str = "auth";
const TOKEN_FILE: &str = "tokens.json";

/// Buffer before actual expiry to trigger refresh (5 minutes).
const EXPIRY_BUFFER_SECS: u64 = 300;

// ── Token data model ─────────────────────────────────────���─────────────

/// A stored `OAuth2` token for a specific provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredToken {
    /// The provider this token belongs to (e.g., "bedrock", "vertex").
    pub provider: String,
    /// `OAuth2` access token.
    pub access_token: String,
    /// `OAuth2` refresh token (if available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix timestamp (seconds) when the access token expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// `OAuth2` token type (usually "Bearer").
    #[serde(default = "default_token_type")]
    pub token_type: String,
}

fn default_token_type() -> String {
    "Bearer".into()
}

impl StoredToken {
    /// Check if the token has expired (with buffer).
    #[must_use]
    pub fn is_expired(&self) -> bool {
        self.is_expired_at(epoch_secs())
    }

    /// Check expiry at a given timestamp (for testability).
    #[must_use]
    pub fn is_expired_at(&self, current_secs: u64) -> bool {
        self.expires_at
            .is_some_and(|exp| current_secs + EXPIRY_BUFFER_SECS >= exp)
    }

    /// Check if a refresh token is available.
    #[must_use]
    pub fn can_refresh(&self) -> bool {
        self.refresh_token.as_ref().is_some_and(|rt| !rt.is_empty())
    }
}

/// Container for all stored tokens (one per provider).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenStore {
    #[serde(default)]
    pub tokens: Vec<StoredToken>,
}

impl TokenStore {
    /// Get a token for a specific provider.
    #[must_use]
    pub fn get(&self, provider: &str) -> Option<&StoredToken> {
        self.tokens.iter().find(|t| t.provider == provider)
    }

    /// Insert or update a token for a provider.
    pub fn upsert(&mut self, token: StoredToken) {
        if let Some(existing) = self
            .tokens
            .iter_mut()
            .find(|t| t.provider == token.provider)
        {
            *existing = token;
        } else {
            self.tokens.push(token);
        }
    }

    /// Remove a token for a provider.
    pub fn remove(&mut self, provider: &str) -> bool {
        let before = self.tokens.len();
        self.tokens.retain(|t| t.provider != provider);
        self.tokens.len() < before
    }
}

// ── Token file persistence ─────────────────────────────────────────────

/// Return the default token file path: `~/.crab/auth/tokens.json`.
#[must_use]
pub fn default_token_path() -> PathBuf {
    crab_utils::path::home_dir_or_cwd()
        .join(".crab")
        .join(TOKEN_DIR)
        .join(TOKEN_FILE)
}

/// Load the token store from a file.
/// Returns an empty store if the file doesn't exist.
pub fn load_token_store(path: &Path) -> Result<TokenStore, AuthError> {
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).map_err(|e| AuthError::Auth {
            message: format!("failed to parse token store: {e}"),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TokenStore::default()),
        Err(e) => Err(AuthError::Auth {
            message: format!("failed to read token store: {e}"),
        }),
    }
}

/// Save the token store to a file.
/// Creates parent directories if they don't exist.
pub fn save_token_store(path: &Path, store: &TokenStore) -> Result<(), AuthError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| AuthError::Auth {
            message: format!("failed to create token dir: {e}"),
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let json = serde_json::to_string_pretty(store).map_err(|e| AuthError::Auth {
        message: format!("failed to serialize token store: {e}"),
    })?;
    std::fs::write(path, &json).map_err(|e| AuthError::Auth {
        message: format!("failed to write token store: {e}"),
    })?;
    // Tokens (incl. long-lived refresh tokens) must not be world-readable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
            AuthError::Auth {
                message: format!("failed to restrict token file permissions: {e}"),
            }
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_token(provider: &str, expires_at: Option<u64>) -> StoredToken {
        StoredToken {
            provider: provider.into(),
            access_token: "access-123".into(),
            refresh_token: Some("refresh-456".into()),
            expires_at,
            token_type: "Bearer".into(),
        }
    }

    #[test]
    fn stored_token_not_expired() {
        let token = make_token("test", Some(epoch_secs() + 3600));
        assert!(!token.is_expired());
    }

    #[test]
    fn stored_token_expired() {
        let token = make_token("test", Some(epoch_secs() - 100));
        assert!(token.is_expired());
    }

    #[test]
    fn stored_token_within_buffer_is_expired() {
        // Token expires in 4 minutes — within the 5-minute buffer
        let token = make_token("test", Some(epoch_secs() + 240));
        assert!(token.is_expired());
    }

    #[test]
    fn stored_token_no_expiry_not_expired() {
        let token = make_token("test", None);
        assert!(!token.is_expired());
    }

    #[test]
    fn stored_token_can_refresh() {
        let token = make_token("test", None);
        assert!(token.can_refresh());
    }

    #[test]
    fn stored_token_cannot_refresh_without_token() {
        let mut token = make_token("test", None);
        token.refresh_token = None;
        assert!(!token.can_refresh());
    }

    #[test]
    fn stored_token_cannot_refresh_with_empty_token() {
        let mut token = make_token("test", None);
        token.refresh_token = Some(String::new());
        assert!(!token.can_refresh());
    }

    #[test]
    fn is_expired_at_custom_timestamp() {
        let token = make_token("test", Some(1000));
        assert!(!token.is_expired_at(0)); // well before expiry
        assert!(token.is_expired_at(700)); // within buffer (700 + 300 = 1000)
        assert!(token.is_expired_at(1000)); // at expiry
        assert!(token.is_expired_at(2000)); // past expiry
    }

    // ── TokenStore tests ───────────────────────────────────────────────

    #[test]
    fn token_store_get() {
        let store = TokenStore {
            tokens: vec![make_token("provider-a", None)],
        };
        assert!(store.get("provider-a").is_some());
        assert!(store.get("provider-b").is_none());
    }

    #[test]
    fn token_store_upsert_insert() {
        let mut store = TokenStore::default();
        store.upsert(make_token("new-provider", None));
        assert_eq!(store.tokens.len(), 1);
        assert_eq!(
            store.get("new-provider").unwrap().access_token,
            "access-123"
        );
    }

    #[test]
    fn token_store_upsert_update() {
        let mut store = TokenStore {
            tokens: vec![make_token("provider", None)],
        };
        let mut updated = make_token("provider", None);
        updated.access_token = "new-access".into();
        store.upsert(updated);
        assert_eq!(store.tokens.len(), 1);
        assert_eq!(store.get("provider").unwrap().access_token, "new-access");
    }

    #[test]
    fn token_store_remove() {
        let mut store = TokenStore {
            tokens: vec![make_token("keep", None), make_token("remove", None)],
        };
        assert!(store.remove("remove"));
        assert_eq!(store.tokens.len(), 1);
        assert!(store.get("keep").is_some());
        assert!(store.get("remove").is_none());
    }

    #[test]
    fn token_store_remove_nonexistent() {
        let mut store = TokenStore::default();
        assert!(!store.remove("nonexistent"));
    }

    // ── File persistence tests ─────────────────────────────────────────

    #[test]
    fn load_nonexistent_returns_empty() {
        let store = load_token_store(Path::new("/nonexistent/tokens.json")).unwrap();
        assert!(store.tokens.is_empty());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join("crab-auth-oauth-test-roundtrip");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("tokens.json");

        let mut store = TokenStore::default();
        store.upsert(make_token("bedrock", Some(9_999_999_999)));
        store.upsert(make_token("vertex", None));

        save_token_store(&path, &store).unwrap();
        let loaded = load_token_store(&path).unwrap();

        assert_eq!(loaded.tokens.len(), 2);
        assert_eq!(loaded.get("bedrock").unwrap().access_token, "access-123");
        assert_eq!(
            loaded.get("bedrock").unwrap().expires_at,
            Some(9_999_999_999)
        );
        assert!(loaded.get("vertex").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_creates_parent_dirs() {
        let dir = std::env::temp_dir().join("crab-auth-oauth-test-dirs");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("deep").join("tokens.json");

        let store = TokenStore::default();
        save_token_store(&path, &store).unwrap();
        assert!(path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_invalid_json_returns_error() {
        let dir = std::env::temp_dir().join("crab-auth-oauth-test-invalid");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("tokens.json");
        std::fs::write(&path, "not json").unwrap();

        let result = load_token_store(&path);
        assert!(result.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Serde roundtrip tests ──────────────────────────────────────────

    #[test]
    fn stored_token_serde_roundtrip() {
        let token = make_token("provider", Some(12345));
        let json = serde_json::to_string(&token).unwrap();
        let back: StoredToken = serde_json::from_str(&json).unwrap();
        assert_eq!(token, back);
    }

    #[test]
    fn stored_token_serde_no_optional_fields() {
        let token = StoredToken {
            provider: "test".into(),
            access_token: "acc".into(),
            refresh_token: None,
            expires_at: None,
            token_type: "Bearer".into(),
        };
        let json = serde_json::to_string(&token).unwrap();
        assert!(!json.contains("refresh_token"));
        assert!(!json.contains("expires_at"));
        let back: StoredToken = serde_json::from_str(&json).unwrap();
        assert!(back.refresh_token.is_none());
        assert!(back.expires_at.is_none());
    }

    #[test]
    fn token_store_serde_roundtrip() {
        let store = TokenStore {
            tokens: vec![make_token("a", Some(100)), make_token("b", None)],
        };
        let json = serde_json::to_string_pretty(&store).unwrap();
        let back: TokenStore = serde_json::from_str(&json).unwrap();
        assert_eq!(back.tokens.len(), 2);
    }

    #[test]
    fn default_token_path_under_crab() {
        let path = default_token_path();
        let path_str = path.to_string_lossy();
        assert!(path_str.contains(".crab"));
        assert!(path_str.contains("auth"));
        assert!(path_str.contains("tokens.json"));
    }
}
