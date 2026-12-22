// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Hides secrets (passwords, keys, tokens) in config before it is returned by an API or logged.
//!
//! A field counts as secret when its lower-cased name contains any pattern (so broad names such
//! as `key` or `auth` match too). Masking is for display only; it never changes stored config.
//!
//! ```rust,ignore
//! use plexspaces_actor::secret_masker::{SecretMasker, mask_release_spec};
//!
//! let masker = SecretMasker::default();
//! let masked = masker.mask("my-secret-password");
//! let masked_spec = mask_release_spec(release_spec);
//! ```

use std::collections::HashSet;

/// Text that replaces a secret value.
pub const DEFAULT_MASK: &str = "***REDACTED***";

/// Field-name fragments that mark a value as secret.
const DEFAULT_SECRET_PATTERNS: &[&str] = &[
    "password",
    "secret",
    "token",
    "key",
    "credential",
    "auth",
    "private",
    "api_key",
    "apikey",
    "access_key",
    "accesskey",
    "secret_key",
    "secretkey",
    "bearer",
    "jwt",
    "certificate",
    "cert",
    "private_key",
    "privatekey",
];

/// Decides which fields are secret and replaces their values with a mask. `Send + Sync`.
#[derive(Debug, Clone)]
pub struct SecretMasker {
    /// Lower-cased fragments; a field matches if its lower-cased name contains one.
    secret_patterns: HashSet<String>,
    /// Replacement text.
    mask: String,
}

impl Default for SecretMasker {
    fn default() -> Self {
        Self::new(
            DEFAULT_SECRET_PATTERNS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            DEFAULT_MASK.to_string(),
        )
    }
}

impl SecretMasker {
    /// A masker with custom `secret_patterns` (matched case-insensitively) and `mask` text.
    pub fn new(secret_patterns: Vec<String>, mask: String) -> Self {
        Self {
            secret_patterns: secret_patterns
                .into_iter()
                .map(|s| s.to_lowercase())
                .collect(),
            mask,
        }
    }

    /// True if `field_name` contains any secret pattern (case-insensitive).
    pub fn is_secret_field(&self, field_name: &str) -> bool {
        let lower = field_name.to_lowercase();
        self.secret_patterns
            .iter()
            .any(|pattern| lower.contains(pattern))
    }

    /// The mask for a non-empty `value`, or an empty string for an empty one.
    pub fn mask(&self, value: &str) -> String {
        if value.is_empty() {
            String::new()
        } else {
            self.mask.clone()
        }
    }

    /// The mask if `field_name` is secret, else `value` unchanged.
    pub fn mask_field(&self, field_name: &str, value: &str) -> String {
        if self.is_secret_field(field_name) {
            self.mask(value)
        } else {
            value.to_string()
        }
    }

    /// The replacement text.
    pub fn mask_string(&self) -> &str {
        &self.mask
    }
}

/// Copy of `spec` with secrets masked: blob keys, the inline JWT private key, the service
/// identity private key, and the password in the DB connection string. Use before returning
/// config through an API.
pub fn mask_release_spec(
    spec: plexspaces_proto::node::v1::ReleaseSpec,
) -> plexspaces_proto::node::v1::ReleaseSpec {
    let mut masked = spec;

    if let Some(ref mut runtime) = masked.runtime {
        if let Some(ref mut blob) = runtime.blob {
            if !blob.secret_access_key.is_empty() {
                blob.secret_access_key = DEFAULT_MASK.to_string();
            }
            if !blob.access_key_id.is_empty() {
                blob.access_key_id = DEFAULT_MASK.to_string();
            }
            if !blob.azure_account_key.is_empty() {
                blob.azure_account_key = DEFAULT_MASK.to_string();
            }
            if !blob.gcp_service_account_json.is_empty() {
                blob.gcp_service_account_json = DEFAULT_MASK.to_string();
            }
        }

        if let Some(ref mut security) = runtime.security {
            if let Some(ref mut jwt) = security.jwt {
                if !jwt.private_key_pem.is_empty() {
                    jwt.private_key_pem = DEFAULT_MASK.to_string();
                }
            }

            if let Some(ref mut identity) = security.service_identity {
                if !identity.private_key.is_empty() {
                    identity.private_key = DEFAULT_MASK.as_bytes().to_vec();
                }
            }
        }

        if let Some(ref mut db_config) = runtime.db {
            mask_database_url(&mut db_config.connection_string);
        }
    }

    masked
}

/// Replaces the password in `scheme://user:password@host/db` URLs. SQLite URLs have none.
fn mask_database_url(url: &mut String) {
    if url.is_empty() || url.starts_with("sqlite:") {
        return;
    }

    if let Some(at_pos) = url.find('@') {
        if let Some(scheme_end) = url.find("://") {
            let credentials_start = scheme_end + 3;
            let credentials = &url[credentials_start..at_pos];

            if let Some(colon_pos) = credentials.find(':') {
                let user = &credentials[..colon_pos];
                let scheme = &url[..scheme_end];
                let rest = &url[at_pos..];

                *url = format!("{}://{}:{}{}", scheme, user, DEFAULT_MASK, rest);
            }
        }
    }
}

/// Masks the non-empty values of `map` whose key is secret according to `masker`.
pub fn mask_map_secrets(
    map: &mut std::collections::HashMap<String, String>,
    masker: &SecretMasker,
) {
    for (key, value) in map.iter_mut() {
        if masker.is_secret_field(key) && !value.is_empty() {
            *value = masker.mask_string().to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_masker() {
        let masker = SecretMasker::default();

        // Should match secret patterns
        assert!(masker.is_secret_field("password"));
        assert!(masker.is_secret_field("secret_access_key"));
        assert!(masker.is_secret_field("api_key"));
        assert!(masker.is_secret_field("JWT_TOKEN"));
        assert!(masker.is_secret_field("my_private_key"));

        // Should not match non-secret patterns
        assert!(!masker.is_secret_field("username"));
        assert!(!masker.is_secret_field("email"));
        assert!(!masker.is_secret_field("host"));
        assert!(!masker.is_secret_field("port"));
    }

    #[test]
    fn test_mask_value() {
        let masker = SecretMasker::default();

        // Non-empty value should be masked
        assert_eq!(masker.mask("my-secret"), DEFAULT_MASK);

        // Empty value should remain empty
        assert_eq!(masker.mask(""), "");
    }

    #[test]
    fn test_mask_field() {
        let masker = SecretMasker::default();

        // Secret field should be masked
        assert_eq!(masker.mask_field("password", "secret123"), DEFAULT_MASK);
        assert_eq!(masker.mask_field("api_key", "key123"), DEFAULT_MASK);

        // Non-secret field should not be masked
        assert_eq!(masker.mask_field("username", "john"), "john");
        assert_eq!(masker.mask_field("host", "localhost"), "localhost");
    }

    #[test]
    fn test_mask_database_url() {
        // PostgreSQL URL
        let mut pg_url = "postgres://user:secret123@localhost:5432/db".to_string();
        mask_database_url(&mut pg_url);
        assert_eq!(
            pg_url,
            format!("postgres://user:{}@localhost:5432/db", DEFAULT_MASK)
        );

        // MySQL URL
        let mut mysql_url = "mysql://admin:password@db.example.com:3306/mydb".to_string();
        mask_database_url(&mut mysql_url);
        assert_eq!(
            mysql_url,
            format!("mysql://admin:{}@db.example.com:3306/mydb", DEFAULT_MASK)
        );

        // SQLite URL (should not change)
        let mut sqlite_url = "sqlite:///path/to/db.sqlite".to_string();
        let original = sqlite_url.clone();
        mask_database_url(&mut sqlite_url);
        assert_eq!(sqlite_url, original);

        // URL without password
        let mut no_pass_url = "postgres://user@localhost:5432/db".to_string();
        let original = no_pass_url.clone();
        mask_database_url(&mut no_pass_url);
        assert_eq!(no_pass_url, original);
    }

    #[test]
    fn test_mask_map_secrets() {
        let masker = SecretMasker::default();
        let mut map = std::collections::HashMap::new();

        map.insert("username".to_string(), "john".to_string());
        map.insert("password".to_string(), "secret123".to_string());
        map.insert("api_key".to_string(), "key-abc-123".to_string());
        map.insert("host".to_string(), "localhost".to_string());

        mask_map_secrets(&mut map, &masker);

        // Non-secret fields should not change
        assert_eq!(map.get("username").unwrap(), "john");
        assert_eq!(map.get("host").unwrap(), "localhost");

        // Secret fields should be masked
        assert_eq!(map.get("password").unwrap(), DEFAULT_MASK);
        assert_eq!(map.get("api_key").unwrap(), DEFAULT_MASK);
    }

    #[test]
    fn test_custom_masker() {
        let masker = SecretMasker::new(vec!["custom_secret".to_string()], "[HIDDEN]".to_string());

        assert!(masker.is_secret_field("custom_secret"));
        assert!(!masker.is_secret_field("password")); // Not in custom patterns

        assert_eq!(masker.mask("value"), "[HIDDEN]");
    }

    #[test]
    fn test_case_insensitive_matching() {
        let masker = SecretMasker::default();

        // Should match regardless of case
        assert!(masker.is_secret_field("PASSWORD"));
        assert!(masker.is_secret_field("Password"));
        assert!(masker.is_secret_field("API_KEY"));
        assert!(masker.is_secret_field("Secret_Access_Key"));
    }

    #[test]
    fn test_partial_matching() {
        let masker = SecretMasker::default();

        // Should match substrings
        assert!(masker.is_secret_field("db_password_encrypted"));
        assert!(masker.is_secret_field("aws_secret_access_key"));
        assert!(masker.is_secret_field("jwt_bearer_token"));
    }

    #[test]
    fn test_mask_release_spec_masks_inline_jwt_key() {
        use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig, SecurityConfig};
        use plexspaces_proto::security::v1::JwtConfig;

        let spec = ReleaseSpec {
            runtime: Some(RuntimeConfig {
                security: Some(SecurityConfig {
                    jwt: Some(JwtConfig {
                        private_key_pem: "-----BEGIN PRIVATE KEY-----".to_string(),
                        private_key_file: "/keys/jwt-es256.pem".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let masked = mask_release_spec(spec);

        let jwt = masked.runtime.unwrap().security.unwrap().jwt.unwrap();
        assert_eq!(jwt.private_key_pem, DEFAULT_MASK);
        assert_eq!(jwt.private_key_file, "/keys/jwt-es256.pem");
    }
}
