// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! ES256 (ECDSA P-256) key management for JWT signing and verification.
//!
//! Supports:
//! - Auto-generation of EC P-256 key pair on first startup
//! - Loading private key from PEM (env var or file)
//! - Deriving public key from private key
//! - JWKS (JSON Web Key Set) endpoint data generation
//!
//! HS256 shared secrets are not supported.
//!
//! Key parsing and encoding (SEC1, PKCS#8, SPKI, PEM) is done by the RustCrypto `p256` crate;
//! signing and verification stay in `jsonwebtoken`. The key ID is the RFC 7638 JWK thumbprint.

use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::elliptic_curve::Generate;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use p256::{PublicKey, SecretKey};
use plexspaces_proto::security::v1::ApiToken;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

/// A JWT signer/validator backed by an ES256 key pair.
#[derive(Clone)]
pub struct JwtKeyPair {
    inner: Arc<JwtKeyPairInner>,
}

struct JwtKeyPairInner {
    algorithm: Algorithm,
    encoding_key: EncodingKey,
    decoding_key: DecodingKey,
    /// PEM of the public key (for JWKS endpoint)
    public_key_pem: Option<String>,
    /// Key ID for JWKS
    kid: String,
    /// Public JWK built at construction, so `jwks_json` cannot fail.
    jwk: serde_json::Value,
}

impl std::fmt::Debug for JwtKeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtKeyPair")
            .field("algorithm", &self.inner.algorithm)
            .field("kid", &self.inner.kid)
            .finish()
    }
}

impl JwtKeyPair {
    /// Create from an ES256 PEM-encoded private key.
    /// Supports both PKCS#8 (`BEGIN PRIVATE KEY`) and SEC1 (`BEGIN EC PRIVATE KEY`) formats.
    ///
    /// The first private-key block of the text is used; other blocks (a certificate chain, a
    /// second key) are ignored. Text with no such block is `JwtKeyError::NoPrivateKey`.
    pub fn from_ec_pem(private_key_pem: &str) -> Result<Self, JwtKeyError> {
        let secret = parse_private_key(private_key_pem)?;
        let public = secret.public_key();

        // jsonwebtoken's EncodingKey::from_ec_pem only accepts PKCS#8, so SEC1 input is
        // re-encoded from the parsed key.
        let pkcs8_pem = secret.to_pkcs8_pem(LineEnding::LF).map_err(|e| {
            JwtKeyError::InvalidKey(format!("Failed to encode EC private key: {e}"))
        })?;
        let encoding_key = EncodingKey::from_ec_pem(pkcs8_pem.as_bytes())
            .map_err(|e| JwtKeyError::InvalidKey(format!("Failed to parse EC private key: {e}")))?;

        let public_key_pem = public
            .to_public_key_pem(LineEnding::LF)
            .map_err(|e| JwtKeyError::InvalidKey(format!("Failed to encode EC public key: {e}")))?;
        let decoding_key = DecodingKey::from_ec_pem(public_key_pem.as_bytes())
            .map_err(|e| JwtKeyError::InvalidKey(format!("Failed to parse EC public key: {e}")))?;

        let (x, y) = public_coordinates(&public)?;
        let kid = jwk_thumbprint(&x, &y);
        let jwk = serde_json::json!({
            "kty": "EC",
            "crv": "P-256",
            "use": "sig",
            "alg": "ES256",
            "kid": kid,
            "x": x,
            "y": y,
        });

        Ok(Self {
            inner: Arc::new(JwtKeyPairInner {
                algorithm: Algorithm::ES256,
                encoding_key,
                decoding_key,
                public_key_pem: Some(public_key_pem),
                kid,
                jwk,
            }),
        })
    }

    /// Generate a new ES256 key pair in memory.
    pub fn generate_es256() -> Result<Self, JwtKeyError> {
        let pem = generate_ec_private_key_pem()?;
        Self::from_ec_pem(&pem)
    }

    /// Load from file path, or generate and save if not found.
    ///
    /// Safe for nodes that start at the same time on a shared path: a generated key is written
    /// to a private temp file and hard-linked into place, which fails if the file already
    /// exists, so exactly one key is ever published and every caller reads that one back.
    pub fn load_or_generate(path: &Path) -> Result<Self, JwtKeyError> {
        if !path.exists() {
            write_new_key_file_if_absent(path)?;
        }
        Self::load(path)
    }

    /// Load the key from an existing PEM file.
    fn load(path: &Path) -> Result<Self, JwtKeyError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path) {
                let mode = meta.permissions().mode();
                // Design decision: group read is accepted (0440 is how a Kubernetes Secret
                // volume with fsGroup is mounted); group write or any access for others is
                // not. Rejected alternative: demanding 0600, which warned on every start of a
                // correctly mounted Secret.
                if key_file_mode_too_open(mode) {
                    tracing::warn!(
                        path = ?path,
                        mode = format!("{:o}", mode),
                        "JWT private key file is group-writable or accessible by others (use 0600 or 0440)"
                    );
                }
            }
        }
        let pem = std::fs::read_to_string(path)
            .map_err(|e| JwtKeyError::Io(format!("Failed to read key file {:?}: {}", path, e)))?;
        Self::from_ec_pem(&pem)
    }

    /// Resolve a JwtKeyPair from config values with environment variable fallback.
    ///
    /// The key source is chosen by `plexspaces_common::resolve_jwt_key_source` (the same rule
    /// startup validation uses): config fields win over `PLEXSPACES_JWT_PRIVATE_KEY(_FILE)`,
    /// which are read only when both fields are blank. Then, first match wins:
    /// 1. Inline PEM
    /// 2. Key file (generated and saved if missing)
    /// 3. Auto-generate ES256 key pair if `auto_generate_key` is true
    ///
    /// All tokens use ES256 asymmetric signing.
    pub fn from_config(
        private_key_pem: &str,
        private_key_file: &str,
        auto_generate_key: bool,
    ) -> Result<Self, JwtKeyError> {
        let (pem, file) = plexspaces_common::resolve_jwt_key_source_warning_on_conflict(
            private_key_pem,
            private_key_file,
        );

        // 1. Inline PEM
        if !pem.is_empty() {
            tracing::info!("Using ES256 JWT key from private_key_pem config");
            return Self::from_ec_pem(&pem);
        }

        // 2. File path (auto-generates if missing)
        if !file.is_empty() {
            tracing::info!(path = %file, "Using ES256 JWT key from private_key_file");
            return Self::load_or_generate(Path::new(&file));
        }

        // 3. Auto-generate ephemeral (dev mode)
        if auto_generate_key {
            tracing::warn!("No JWT key configured — generating ephemeral ES256 key pair (tokens won't survive restart)");
            return Self::generate_es256();
        }

        Err(JwtKeyError::NotConfigured)
    }

    /// Resolve from environment variables only (ES256), falling back to an ephemeral key; for
    /// use when no security config is available.
    pub fn from_env() -> Result<Self, JwtKeyError> {
        Self::from_config("", "", true)
    }

    /// Return the JWT signing algorithm (always ES256).
    pub fn algorithm(&self) -> Algorithm {
        self.inner.algorithm
    }

    /// Return the encoding key used to sign tokens.
    pub fn encoding_key(&self) -> &EncodingKey {
        &self.inner.encoding_key
    }

    /// Return the decoding key used to verify tokens.
    pub fn decoding_key(&self) -> &DecodingKey {
        &self.inner.decoding_key
    }

    /// Return the key ID (kid) embedded in JWKS responses.
    pub fn kid(&self) -> &str {
        &self.inner.kid
    }

    /// Returns the public key PEM (only for ES256 keys).
    pub fn public_key_pem(&self) -> Option<&str> {
        self.inner.public_key_pem.as_deref()
    }

    /// Sign a long-lived API token as a JWT.
    ///
    /// The token contains the same claims as a session JWT but with a longer TTL
    /// and a `jti` (JWT ID) claim that maps to the `token_id` in the `api_tokens` table
    /// for revocation checking. `token` is the stored record: its `scopes` travel in `roles`,
    /// its `namespaces` (already capped) are the namespace grant, and `token_id`, `user_id`,
    /// `tenant_id` and `is_admin` map to `jti`, `sub`, `tenant_id` and `is_admin`. The expiry
    /// is `ttl_secs` from now; the caller computes the record's `expires_at` from the same TTL.
    ///
    /// The claims are a `JwtClaims` signed by `sign_jwt_with_keypair`, so API and session
    /// tokens cannot drift apart.
    pub fn sign_api_token(
        &self,
        token: &ApiToken,
        ttl_secs: u64,
    ) -> Result<String, crate::jwt::JwtSignError> {
        let now = chrono::Utc::now().timestamp();
        let claims = crate::jwt::JwtClaims {
            sub: token.user_id.clone(),
            exp: now + ttl_secs as i64,
            iat: now,
            iss: "plexspaces".to_string(),
            tenant_id: token.tenant_id.clone(),
            roles: token.roles.clone(),
            is_admin: token.is_admin,
            jti: Some(token.token_id.clone()),
            namespaces: token.namespaces.clone(),
            ..Default::default()
        };
        crate::jwt::sign_jwt_with_keypair(self, &claims)
    }

    /// Generate JWKS JSON for the `/.well-known/jwks.json` endpoint.
    ///
    /// Infallible: the JWK is built from the parsed public key when the pair is constructed,
    /// and no constructor returns a pair without one.
    pub fn jwks_json(&self) -> serde_json::Value {
        serde_json::json!({ "keys": [self.inner.jwk] })
    }
}

/// Whether a key file's mode lets the group write it or others touch it at all.
#[cfg(unix)]
fn key_file_mode_too_open(mode: u32) -> bool {
    mode & 0o027 != 0
}

/// Generate an EC P-256 private key as a PKCS#8 PEM, using the operating system's RNG.
fn generate_ec_private_key_pem() -> Result<String, JwtKeyError> {
    let secret = SecretKey::try_generate()
        .map_err(|e| JwtKeyError::KeyGeneration(format!("operating system RNG failed: {e}")))?;
    let pem = secret
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| JwtKeyError::KeyGeneration(format!("EC key encoding failed: {e}")))?;
    Ok(pem.to_string())
}

/// Publishes a freshly generated key at `path` unless a file is already there.
///
/// The key is written in full to a uniquely named 0600 sibling file (pid + ULID, so concurrent
/// starters never share a temp path) and then hard-linked to `path`. The link is atomic and
/// fails with `AlreadyExists` if another process won the race, in which case its key stands
/// and ours is discarded. Readers therefore never see a partial file, and the temp file is
/// removed on every path that returns.
///
/// Limits: a process killed between creating the temp file and removing it leaves a
/// `<name>.<pid>.<ulid>.tmp` file behind (harmless, safe to delete; the next start writes a new
/// one). The temp name is the key file name plus about 40 characters, so a key file name within
/// 40 characters of the 255-byte file name limit cannot be generated.
///
/// Design decision: publish with link-then-reread instead of `rename`. A rename replaces an
/// existing target, so when several nodes start together on a shared volume each would
/// overwrite the previous winner's key and nodes that already loaded it would sign tokens
/// the rest reject. The caller re-reads the published file, so every racer ends with the
/// same key. Rejected alternative: `create_new` on the target directly, which exposes a
/// partially written file to a concurrent reader.
fn write_new_key_file_if_absent(path: &Path) -> Result<(), JwtKeyError> {
    let pem = generate_ec_private_key_pem()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| JwtKeyError::Io(format!("Failed to create dir {:?}: {}", parent, e)))?;
    }

    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}.{}.tmp", std::process::id(), ulid::Ulid::new()));
    let tmp_path = path.with_file_name(tmp_name);

    let published = write_private_file(&tmp_path, &pem).and_then(|()| {
        match std::fs::hard_link(&tmp_path, path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(JwtKeyError::Io(format!(
                "Failed to publish key file {:?}: {}",
                path, e
            ))),
        }
    });
    if let Err(e) = std::fs::remove_file(&tmp_path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = ?tmp_path, error = %e, "Failed to remove temporary JWT key file");
        }
    }
    if published? {
        tracing::info!(path = ?path, "Generated new ES256 JWT signing key");
    }
    Ok(())
}

/// Creates `path` (which must not exist) with owner-only permissions and writes `contents`.
fn write_private_file(path: &Path, contents: &str) -> Result<(), JwtKeyError> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| JwtKeyError::Io(format!("Failed to create temp key file: {}", e)))?;
    file.write_all(contents.as_bytes())
        .map_err(|e| JwtKeyError::Io(format!("Failed to write temp key file: {}", e)))
}

/// The PEM label of the private-key block that was selected.
#[derive(Debug, PartialEq, Eq)]
enum PrivateKeyLabel {
    /// `BEGIN PRIVATE KEY`
    Pkcs8,
    /// `BEGIN EC PRIVATE KEY`
    Sec1,
}

/// Returns the first `PRIVATE KEY` or `EC PRIVATE KEY` block of `text`, whole, with its label.
///
/// Why a scan and not "decode the text": the parsers take one block, so a file that also holds
/// a certificate chain or a second key must be cut down to the block we mean first. Other
/// blocks (certificates, public keys, encrypted or RSA keys) are skipped, never merged.
fn first_private_key_block(text: &str) -> Result<(PrivateKeyLabel, &str), JwtKeyError> {
    const BEGIN: &str = "-----BEGIN ";
    const DASHES: &str = "-----";

    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let label_start = start + BEGIN.len();
        let label_len = rest[label_start..]
            .find(DASHES)
            .ok_or_else(|| JwtKeyError::InvalidKey("PEM header is not terminated".into()))?;
        let label = &rest[label_start..label_start + label_len];
        let body_start = label_start + label_len + DASHES.len();
        let end_line = format!("-----END {label}-----");
        let end = rest[body_start..].find(&end_line).ok_or_else(|| {
            JwtKeyError::InvalidKey(format!("PEM block `{label}` has no matching END line"))
        })?;
        let block_end = body_start + end + end_line.len();
        match label {
            "PRIVATE KEY" => return Ok((PrivateKeyLabel::Pkcs8, &rest[start..block_end])),
            "EC PRIVATE KEY" => return Ok((PrivateKeyLabel::Sec1, &rest[start..block_end])),
            _ => rest = &rest[block_end..],
        }
    }
    Err(JwtKeyError::NoPrivateKey)
}

/// Parses the first private-key block of `text` as an EC P-256 secret key.
fn parse_private_key(text: &str) -> Result<SecretKey, JwtKeyError> {
    let (label, block) = first_private_key_block(text)?;
    let parsed = match label {
        PrivateKeyLabel::Pkcs8 => SecretKey::from_pkcs8_pem(block).map_err(|e| e.to_string()),
        PrivateKeyLabel::Sec1 => SecretKey::from_sec1_pem(block).map_err(|e| e.to_string()),
    };
    parsed.map_err(|e| JwtKeyError::InvalidKey(format!("Failed to parse EC private key: {e}")))
}

/// Returns the base64url (no padding) affine coordinates of a P-256 public key.
fn public_coordinates(public: &PublicKey) -> Result<(String, String), JwtKeyError> {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let point = public.to_sec1_point(false);
    match (point.x(), point.y()) {
        (Some(x), Some(y)) => Ok((engine.encode(x), engine.encode(y))),
        _ => Err(JwtKeyError::InvalidKey(
            "EC public key has no affine coordinates".into(),
        )),
    }
}

/// RFC 7638 JWK thumbprint (SHA-256, base64url) of an EC P-256 key: the key ID.
///
/// The member names are in lexicographic order and carry no whitespace, as the RFC requires,
/// so the same key has the same `kid` on every node and in any other implementation.
fn jwk_thumbprint(x: &str, y: &str) -> String {
    use sha2::{Digest, Sha256};
    let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()))
}

/// Errors that can occur during JWT key operations.
#[derive(Debug, thiserror::Error)]
pub enum JwtKeyError {
    /// The text holds no `PRIVATE KEY` or `EC PRIVATE KEY` PEM block (it may hold only a
    /// public key, a certificate, an encrypted key or an RSA key).
    #[error("No ES256 private key found: expected a `PRIVATE KEY` or `EC PRIVATE KEY` PEM block")]
    NoPrivateKey,
    /// No key source is configured and generating an ephemeral key is not allowed.
    #[error(
        "No JWT key configured and auto_generate_key is disabled. \
         Set PLEXSPACES_JWT_PRIVATE_KEY_FILE."
    )]
    NotConfigured,
    /// The key material is malformed or unsupported.
    #[error("Invalid key: {0}")]
    InvalidKey(String),
    /// Key generation failed.
    #[error("Key generation failed: {0}")]
    KeyGeneration(String),
    /// I/O error when loading a key from disk.
    #[error("IO error: {0}")]
    Io(String),
}

/// JWKS response for `/.well-known/jwks.json`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwksResponse {
    /// List of JSON Web Keys in JWK format.
    pub keys: Vec<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    /// Signs a token with `signer` and verifies it with `verifier`: the check that a key pair
    /// is usable, without reading the private key back out of it.
    fn assert_signs_and_verifies(signer: &JwtKeyPair, verifier: &JwtKeyPair) {
        use jsonwebtoken::{decode, encode, Header, Validation};
        let claims = serde_json::json!({
            "sub": "user",
            "tenant_id": "t1",
            "exp": chrono::Utc::now().timestamp() + 3600,
        });
        let token = encode(
            &Header::new(Algorithm::ES256),
            &claims,
            signer.encoding_key(),
        )
        .expect("sign");
        let mut validation = Validation::new(Algorithm::ES256);
        validation.validate_aud = false;
        let decoded = decode::<serde_json::Value>(&token, verifier.decoding_key(), &validation)
            .expect("verify");
        assert_eq!(decoded.claims["sub"], "user");
    }

    #[test]
    fn test_generate_es256_key_pair() {
        let kp = JwtKeyPair::generate_es256().expect("key generation");
        assert_eq!(kp.algorithm(), Algorithm::ES256);
        assert!(kp.public_key_pem().is_some());
        assert_eq!(
            kp.kid().len(),
            43,
            "base64url SHA-256 thumbprint without padding"
        );
        assert_signs_and_verifies(&kp, &kp);
    }

    #[test]
    fn test_sign_and_verify_es256() {
        use jsonwebtoken::{decode, encode, Header, Validation};

        let kp = JwtKeyPair::generate_es256().expect("key generation");

        let claims = serde_json::json!({
            "sub": "test-user",
            "tenant_id": "test-tenant",
            "exp": chrono::Utc::now().timestamp() + 3600,
            "iat": chrono::Utc::now().timestamp(),
        });

        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(kp.kid().to_string());

        let token = encode(&header, &claims, kp.encoding_key()).expect("encode");

        let mut validation = Validation::new(Algorithm::ES256);
        validation.validate_exp = true;
        validation.validate_aud = false;

        let decoded =
            decode::<serde_json::Value>(&token, kp.decoding_key(), &validation).expect("decode");
        assert_eq!(decoded.claims["sub"], "test-user");
        assert_eq!(decoded.claims["tenant_id"], "test-tenant");
    }

    #[cfg(unix)]
    #[test]
    fn key_file_modes_warn_only_for_group_write_or_other_access() {
        for fine in [0o600, 0o400, 0o440, 0o640] {
            assert!(!key_file_mode_too_open(fine), "{fine:o}");
        }
        for open in [0o660, 0o620, 0o604, 0o644, 0o601, 0o666] {
            assert!(key_file_mode_too_open(open), "{open:o}");
        }
    }

    #[test]
    fn test_jwks_json_es256() {
        let kp = JwtKeyPair::generate_es256().expect("key generation");
        let jwks = kp.jwks_json();
        let keys = jwks["keys"].as_array().expect("keys array");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["kty"], "EC");
        assert_eq!(keys[0]["crv"], "P-256");
        assert_eq!(keys[0]["alg"], "ES256");
        assert!(keys[0]["x"].as_str().is_some());
        assert!(keys[0]["y"].as_str().is_some());
    }

    #[test]
    fn test_load_or_generate_creates_file() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("jwt-es256.pem");

        assert!(!path.exists());
        let kp1 = JwtKeyPair::load_or_generate(&path).expect("generate");
        assert!(path.exists());

        // Loading again should give same key
        let kp2 = JwtKeyPair::load_or_generate(&path).expect("load");
        assert_eq!(kp1.kid(), kp2.kid());
    }

    fn file_names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// Nodes started together on a shared key path must all end up with the key that was
    /// published first, and must leave no temp files behind.
    #[test]
    fn test_load_or_generate_concurrent_first_start_yields_one_key() {
        const THREADS: usize = 16;
        const ROUNDS: usize = 5;

        for _ in 0..ROUNDS {
            let dir = tempfile::tempdir().expect("tmpdir");
            let path = dir.path().join("jwt-es256.pem");
            let barrier = std::sync::Barrier::new(THREADS);

            let kids: Vec<String> = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..THREADS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            JwtKeyPair::load_or_generate(&path)
                                .expect("load_or_generate")
                                .kid()
                                .to_string()
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .map(|w| w.join().expect("worker"))
                    .collect()
            });

            let published = JwtKeyPair::load_or_generate(&path).expect("reload");
            assert!(kids.iter().all(|kid| kid == published.kid()), "{kids:?}");
            assert_eq!(file_names(dir.path()), vec!["jwt-es256.pem".to_string()]);
        }
    }

    #[test]
    fn test_write_new_key_file_if_absent_keeps_an_existing_key() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("jwt-es256.pem");
        let existing = generate_ec_private_key_pem().expect("gen");
        std::fs::write(&path, &existing).expect("seed");

        write_new_key_file_if_absent(&path).expect("lost race is not an error");

        assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        assert_eq!(file_names(dir.path()), vec!["jwt-es256.pem".to_string()]);
    }

    #[test]
    fn test_roundtrip_pem() {
        let pem = generate_ec_private_key_pem().expect("gen");
        let kp1 = JwtKeyPair::from_ec_pem(&pem).expect("from pem");
        let kp2 = JwtKeyPair::from_ec_pem(&pem).expect("from pem again");
        assert_eq!(kp1.kid(), kp2.kid());
        assert_signs_and_verifies(&kp1, &kp2);
    }

    fn clear_key_env() {
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY");
        std::env::remove_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE");
    }

    #[test]
    #[serial]
    fn test_from_config_priority_inline_pem_first() {
        clear_key_env();
        let pem = generate_ec_private_key_pem().expect("gen");
        let kp = JwtKeyPair::from_ec_pem(&pem).expect("from pem");
        let dir = tempfile::tempdir().expect("tmpdir");
        let unused_file = dir.path().join("unused.pem");

        let result = JwtKeyPair::from_config(&pem, unused_file.to_str().unwrap(), true)
            .expect("from_config");

        assert_eq!(result.algorithm(), Algorithm::ES256);
        assert_eq!(result.kid(), kp.kid());
        assert_signs_and_verifies(&result, &kp);
        assert!(
            !unused_file.exists(),
            "the ignored key file must not be generated"
        );
    }

    #[test]
    #[serial]
    fn test_from_config_auto_generate_when_nothing_set() {
        clear_key_env();
        let result = JwtKeyPair::from_config("", "", true).expect("from_config");
        assert_eq!(result.algorithm(), Algorithm::ES256);
    }

    #[test]
    #[serial]
    fn test_from_config_error_when_nothing_set_and_auto_generate_disabled() {
        clear_key_env();
        let err = JwtKeyPair::from_config("", "", false).unwrap_err();
        assert!(matches!(&err, JwtKeyError::NotConfigured), "{err}");
        assert!(err.to_string().contains("No JWT key configured"), "{err}");
    }

    #[test]
    #[serial]
    fn test_from_config_config_key_file_wins_over_env_pem() {
        clear_key_env();
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("config-key.pem");
        let config_key = JwtKeyPair::load_or_generate(&path).expect("generate");
        let env_pem = generate_ec_private_key_pem().expect("gen");
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY", &env_pem);

        let resolved = JwtKeyPair::from_config("", path.to_str().unwrap(), false);
        clear_key_env();

        assert_eq!(resolved.expect("from_config").kid(), config_key.kid());
    }

    #[test]
    #[serial]
    fn test_from_config_reads_env_key_file_when_config_is_blank() {
        clear_key_env();
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("env-key.pem");
        let env_key = JwtKeyPair::load_or_generate(&path).expect("generate");
        std::env::set_var(
            "PLEXSPACES_JWT_PRIVATE_KEY_FILE",
            format!("  {}  ", path.display()),
        );

        let resolved = JwtKeyPair::from_config(" ", "", false);
        clear_key_env();

        assert_eq!(resolved.expect("from_config").kid(), env_key.kid());
    }

    #[test]
    #[serial]
    fn test_from_env_with_blank_variables_is_ephemeral_and_creates_no_file() {
        clear_key_env();
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", "   ");

        let resolved = JwtKeyPair::from_env();
        clear_key_env();

        resolved.expect("ephemeral key");
        assert!(
            !Path::new("   ").exists(),
            "a blank path must not name a file"
        );
    }

    #[test]
    fn test_from_ec_pem_invalid_input() {
        let result = JwtKeyPair::from_ec_pem("not a valid PEM");
        assert!(matches!(result, Err(JwtKeyError::NoPrivateKey)));
    }

    #[test]
    fn test_from_ec_pem_wrong_key_type() {
        // RSA private key header but not a valid EC key
        let bad_pem = "-----BEGIN PRIVATE KEY-----\nYWJj\n-----END PRIVATE KEY-----\n";
        let result = JwtKeyPair::from_ec_pem(bad_pem);
        assert!(matches!(result, Err(JwtKeyError::InvalidKey(_))));
    }

    #[test]
    fn test_load_or_generate_file_permissions() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("test-key.pem");

        JwtKeyPair::load_or_generate(&path).expect("generate");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&path).expect("metadata");
            let mode = meta.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "Key file should have 0600 permissions");
        }
    }

    #[test]
    fn test_from_ec_pem_sec1_format() {
        use jsonwebtoken::{decode, encode, Header, Validation};

        // SEC1 format key (openssl ecparam -genkey -name prime256v1 -noout)
        // Generate a key via ring and manually test the SEC1 path by re-encoding
        let pkcs8_pem = generate_ec_private_key_pem().expect("gen");
        let pkcs8_kp = JwtKeyPair::from_ec_pem(&pkcs8_pem).expect("from pem");
        let pkcs8_pem = pkcs8_pem.as_str();

        // Simulate a SEC1 key by converting: load via ring, get raw private key,
        // Actually, let's test with a real SEC1 key from openssl output
        let sec1_pem = include_str!("../tests/fixtures/ec-sec1-test.pem");
        let kp = JwtKeyPair::from_ec_pem(sec1_pem);

        // If the fixture file doesn't exist (expected in CI without it), skip gracefully
        // For now just test the PKCS#8 roundtrip path is stable
        let kp_reloaded = JwtKeyPair::from_ec_pem(pkcs8_pem).expect("reload pkcs8");
        assert_eq!(pkcs8_kp.kid(), kp_reloaded.kid());

        // Test that a generated token verifies
        let claims = serde_json::json!({
            "sub": "user",
            "tenant_id": "t1",
            "exp": chrono::Utc::now().timestamp() + 3600,
            "iat": chrono::Utc::now().timestamp(),
        });
        let token = encode(
            &Header::new(Algorithm::ES256),
            &claims,
            kp_reloaded.encoding_key(),
        )
        .expect("encode");
        let mut v = Validation::new(Algorithm::ES256);
        v.validate_aud = false;
        decode::<serde_json::Value>(&token, kp_reloaded.decoding_key(), &v).expect("decode");

        // If SEC1 fixture exists, verify it works too
        if let Ok(sec1_kp) = kp {
            let token2 = encode(
                &Header::new(Algorithm::ES256),
                &claims,
                sec1_kp.encoding_key(),
            )
            .expect("encode sec1");
            decode::<serde_json::Value>(&token2, sec1_kp.decoding_key(), &v).expect("decode sec1");
        }
    }

    const SEC1_FIXTURE: &str = include_str!("../tests/fixtures/ec-sec1-test.pem");
    /// A syntactically valid PEM block that is not a private key.
    const CERT_BLOCK: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

    fn sec1_fixture_as_pkcs8() -> String {
        let secret = SecretKey::from_sec1_pem(SEC1_FIXTURE).expect("fixture parses");
        secret
            .to_pkcs8_pem(LineEnding::LF)
            .expect("encode")
            .to_string()
    }

    #[test]
    fn sec1_fixture_loads_signs_and_matches_its_pkcs8_form() {
        let sec1 = JwtKeyPair::from_ec_pem(SEC1_FIXTURE).expect("sec1 loads");
        let pkcs8 = JwtKeyPair::from_ec_pem(&sec1_fixture_as_pkcs8()).expect("pkcs8 loads");

        assert_eq!(sec1.kid(), pkcs8.kid());
        assert_eq!(sec1.public_key_pem(), pkcs8.public_key_pem());
        assert_signs_and_verifies(&sec1, &pkcs8);
        assert_signs_and_verifies(&pkcs8, &sec1);
    }

    #[test]
    fn kid_is_the_rfc7638_thumbprint_of_the_public_key() {
        let kp = JwtKeyPair::from_ec_pem(SEC1_FIXTURE).expect("loads");
        let jwk = &kp.jwks_json()["keys"][0];
        let canonical = format!(
            r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
            jwk["x"].as_str().unwrap(),
            jwk["y"].as_str().unwrap()
        );
        use sha2::{Digest, Sha256};
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(canonical.as_bytes()));
        assert_eq!(kp.kid(), expected);
        assert_eq!(jwk["kid"], expected.as_str());
    }

    #[test]
    fn jwks_json_always_lists_the_public_key_of_every_constructed_pair() {
        for kp in [
            JwtKeyPair::from_ec_pem(SEC1_FIXTURE).expect("sec1"),
            JwtKeyPair::generate_es256().expect("generated"),
        ] {
            let jwks = kp.jwks_json();
            assert_eq!(jwks["keys"].as_array().expect("keys").len(), 1);
            assert_eq!(jwks["keys"][0]["kid"], kp.kid());
            assert_eq!(jwks["keys"][0]["x"].as_str().unwrap().len(), 43);
            assert_eq!(jwks["keys"][0]["y"].as_str().unwrap().len(), 43);
        }
    }

    #[test]
    fn a_file_with_extra_blocks_uses_the_first_private_key_block() {
        let first = sec1_fixture_as_pkcs8();
        let second = generate_ec_private_key_pem().expect("gen");
        let alone = JwtKeyPair::from_ec_pem(&first).expect("alone");
        let second_alone = JwtKeyPair::from_ec_pem(&second).expect("second alone");
        assert_ne!(alone.kid(), second_alone.kid());

        let chain_then_keys = format!("{CERT_BLOCK}{first}{CERT_BLOCK}{second}");
        let multi = JwtKeyPair::from_ec_pem(&chain_then_keys).expect("multi-block");
        assert_eq!(multi.kid(), alone.kid());
        assert_signs_and_verifies(&multi, &alone);

        let sec1_then_pkcs8 = format!("{SEC1_FIXTURE}\n{second}");
        let mixed = JwtKeyPair::from_ec_pem(&sec1_then_pkcs8).expect("mixed");
        assert_eq!(mixed.kid(), alone.kid());
    }

    #[test]
    fn a_pem_without_a_private_key_block_is_no_private_key() {
        let public_only = JwtKeyPair::generate_es256()
            .unwrap()
            .public_key_pem()
            .unwrap()
            .to_string();
        let skipped_labels =
            "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n\
                              -----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n\
                              -----END ENCRYPTED PRIVATE KEY-----\n";
        for text in [
            "",
            "garbage",
            CERT_BLOCK,
            public_only.as_str(),
            skipped_labels,
        ] {
            let err = JwtKeyPair::from_ec_pem(text).unwrap_err();
            assert!(matches!(err, JwtKeyError::NoPrivateKey), "{text:?}: {err}");
        }
    }

    #[test]
    fn malformed_pem_blocks_are_invalid_not_skipped() {
        for text in [
            "-----BEGIN PRIVATE KEY",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END EC PRIVATE KEY-----\n",
        ] {
            let err = JwtKeyPair::from_ec_pem(text).unwrap_err();
            assert!(matches!(err, JwtKeyError::InvalidKey(_)), "{text:?}: {err}");
        }
    }

    /// PKCS#8 keys of other algorithms or curves must be refused, not mis-read as ES256.
    #[test]
    fn pkcs8_keys_of_other_algorithms_and_curves_are_rejected() {
        for alg in [&rcgen::PKCS_ED25519, &rcgen::PKCS_ECDSA_P384_SHA384] {
            let pem = rcgen::KeyPair::generate_for(alg)
                .expect("gen")
                .serialize_pem();
            let err = JwtKeyPair::from_ec_pem(&pem).unwrap_err();
            assert!(matches!(err, JwtKeyError::InvalidKey(_)), "{err}");
        }
    }

    #[test]
    fn a_truncated_sec1_key_is_invalid() {
        let truncated = "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIBuy1TdKfrIw\n\
                         -----END EC PRIVATE KEY-----\n";
        let err = JwtKeyPair::from_ec_pem(truncated).unwrap_err();
        assert!(matches!(err, JwtKeyError::InvalidKey(_)), "{err}");
    }

    #[test]
    fn a_key_file_with_extra_blocks_loads_through_load_or_generate() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("chain.pem");
        std::fs::write(&path, format!("{CERT_BLOCK}{SEC1_FIXTURE}")).expect("write");
        let kp = JwtKeyPair::load_or_generate(&path).expect("loads");
        assert_eq!(
            kp.kid(),
            JwtKeyPair::from_ec_pem(SEC1_FIXTURE).unwrap().kid()
        );
    }

    #[test]
    fn a_key_file_with_no_private_key_is_an_error_and_is_not_overwritten() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("public.pem");
        let public = JwtKeyPair::generate_es256()
            .unwrap()
            .public_key_pem()
            .unwrap()
            .to_string();
        std::fs::write(&path, &public).expect("write");
        let err = JwtKeyPair::load_or_generate(&path).unwrap_err();
        assert!(matches!(err, JwtKeyError::NoPrivateKey), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), public);
    }
}
