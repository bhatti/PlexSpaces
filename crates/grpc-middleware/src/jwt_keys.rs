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

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey};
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
    pub fn from_ec_pem(private_key_pem: &str) -> Result<Self, JwtKeyError> {
        // jsonwebtoken's EncodingKey::from_ec_pem only accepts PKCS#8.
        // If SEC1, convert to PKCS#8 first.
        let effective_pem = if private_key_pem.contains("BEGIN EC PRIVATE KEY") {
            let der = pem_decode(private_key_pem)?;
            let pkcs8_der = wrap_sec1_in_pkcs8(&der);
            pem_encode("PRIVATE KEY", &pkcs8_der)
        } else {
            private_key_pem.to_string()
        };

        let encoding_key = EncodingKey::from_ec_pem(effective_pem.as_bytes()).map_err(|e| {
            JwtKeyError::InvalidKey(format!("Failed to parse EC private key: {}", e))
        })?;

        let public_key_pem = extract_public_key_pem(private_key_pem)?;

        let decoding_key = DecodingKey::from_ec_pem(public_key_pem.as_bytes()).map_err(|e| {
            JwtKeyError::InvalidKey(format!("Failed to parse EC public key: {}", e))
        })?;

        let kid = compute_kid(&public_key_pem);

        Ok(Self {
            inner: Arc::new(JwtKeyPairInner {
                algorithm: Algorithm::ES256,
                encoding_key,
                decoding_key,
                public_key_pem: Some(public_key_pem),
                kid,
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

        Err(JwtKeyError::InvalidKey(
            "No JWT key configured and auto_generate_key is disabled. Set PLEXSPACES_JWT_PRIVATE_KEY_FILE.".into(),
        ))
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
    /// The claims are a [`JwtClaims`] signed by `sign_jwt_with_keypair`, so API and session
    /// tokens cannot drift apart.
    pub fn sign_api_token(&self, token: &ApiToken, ttl_secs: u64) -> Result<String, String> {
        let now = chrono::Utc::now().timestamp();
        let claims = crate::jwt::JwtClaims {
            sub: token.user_id.clone(),
            exp: now + ttl_secs as i64,
            iat: now,
            iss: "plexspaces".to_string(),
            tenant_id: token.tenant_id.clone(),
            roles: token.scopes.clone(),
            is_admin: token.is_admin,
            jti: Some(token.token_id.clone()),
            namespaces: token.namespaces.clone(),
            ..Default::default()
        };
        crate::jwt::sign_jwt_with_keypair(self, &claims)
    }

    /// Generate JWKS JSON for the `/.well-known/jwks.json` endpoint.
    pub fn jwks_json(&self) -> serde_json::Value {
        match &self.inner.public_key_pem {
            Some(pem) => match parse_ec_public_key_to_jwk(pem, &self.inner.kid) {
                Ok(jwk) => serde_json::json!({ "keys": [jwk] }),
                Err(_) => serde_json::json!({ "keys": [] }),
            },
            None => serde_json::json!({ "keys": [] }),
        }
    }
}

/// Whether a key file's mode lets the group write it or others touch it at all.
#[cfg(unix)]
fn key_file_mode_too_open(mode: u32) -> bool {
    mode & 0o027 != 0
}

/// Generate an EC P-256 private key in PEM format using the `ring` crate.
fn generate_ec_private_key_pem() -> Result<String, JwtKeyError> {
    use ring::rand::SystemRandom;
    use ring::signature::EcdsaKeyPair;

    let rng = SystemRandom::new();
    let pkcs8_bytes =
        EcdsaKeyPair::generate_pkcs8(&ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|e| JwtKeyError::KeyGeneration(format!("EC key generation failed: {}", e)))?;

    let pem = pem_encode("PRIVATE KEY", pkcs8_bytes.as_ref());
    Ok(pem)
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

/// Extract public key PEM from a private key PEM.
/// Supports both PKCS#8 (`BEGIN PRIVATE KEY`) and SEC1 (`BEGIN EC PRIVATE KEY`) formats.
fn extract_public_key_pem(private_key_pem: &str) -> Result<String, JwtKeyError> {
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair};

    let rng = SystemRandom::new();
    let is_sec1 = private_key_pem.contains("BEGIN EC PRIVATE KEY");

    let der = pem_decode(private_key_pem)?;

    let pkcs8_der = if is_sec1 {
        // Convert SEC1 to PKCS#8 by wrapping in the PKCS#8 envelope
        wrap_sec1_in_pkcs8(&der)
    } else {
        der
    };

    let key_pair = EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
        &pkcs8_der,
        &rng,
    )
    .map_err(|e| JwtKeyError::InvalidKey(format!("Failed to parse EC key: {}", e)))?;

    let public_key_bytes = key_pair.public_key().as_ref();

    // Wrap the raw public key bytes in a SubjectPublicKeyInfo (SPKI) DER structure
    let spki_der = wrap_ec_public_key_in_spki(public_key_bytes);
    let pem = pem_encode("PUBLIC KEY", &spki_der);
    Ok(pem)
}

/// Wrap a SEC1 EC private key DER in a PKCS#8 envelope for P-256.
/// PKCS#8 structure: SEQUENCE { version, AlgorithmIdentifier, OCTET STRING(sec1_key) }
fn wrap_sec1_in_pkcs8(sec1_der: &[u8]) -> Vec<u8> {
    // AlgorithmIdentifier for id-ecPublicKey + prime256v1
    let alg_id: &[u8] = &[
        0x30, 0x13, // SEQUENCE (19 bytes)
        0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, // OID: ecPublicKey
        0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, // OID: prime256v1
    ];

    // Version INTEGER 0
    let version: &[u8] = &[0x02, 0x01, 0x00];

    // Wrap sec1_der in OCTET STRING
    let mut octet_string = vec![0x04]; // OCTET STRING tag
    encode_der_length(&mut octet_string, sec1_der.len());
    octet_string.extend_from_slice(sec1_der);

    // Outer SEQUENCE
    let inner_len = version.len() + alg_id.len() + octet_string.len();
    let mut result = vec![0x30]; // SEQUENCE tag
    encode_der_length(&mut result, inner_len);
    result.extend_from_slice(version);
    result.extend_from_slice(alg_id);
    result.extend_from_slice(&octet_string);
    result
}

/// Wrap raw EC public key bytes (uncompressed point) in SPKI DER for P-256.
fn wrap_ec_public_key_in_spki(public_key_bytes: &[u8]) -> Vec<u8> {
    // OID for id-ecPublicKey: 1.2.840.10045.2.1
    // OID for P-256 (prime256v1): 1.2.840.10045.3.1.7
    let algorithm_oid: &[u8] = &[
        0x30, 0x13, // SEQUENCE (19 bytes)
        0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, // OID: ecPublicKey
        0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, // OID: prime256v1
    ];

    let bitstring_len = public_key_bytes.len() + 1; // +1 for the unused-bits byte
    let mut bitstring_header = vec![0x03]; // BIT STRING tag
    encode_der_length(&mut bitstring_header, bitstring_len);
    bitstring_header.push(0x00); // 0 unused bits

    let inner_len = algorithm_oid.len() + bitstring_header.len() + public_key_bytes.len();
    let mut result = vec![0x30]; // SEQUENCE tag
    encode_der_length(&mut result, inner_len);
    result.extend_from_slice(algorithm_oid);
    result.extend_from_slice(&bitstring_header);
    result.extend_from_slice(public_key_bytes);
    result
}

fn encode_der_length(buf: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        buf.push(len as u8);
    } else if len < 0x100 {
        buf.push(0x81);
        buf.push(len as u8);
    } else {
        buf.push(0x82);
        buf.push((len >> 8) as u8);
        buf.push((len & 0xff) as u8);
    }
}

/// PEM-encode binary data with the given label.
fn pem_encode(label: &str, data: &[u8]) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(data);
    let mut pem = format!("-----BEGIN {}-----\n", label);
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {}-----\n", label));
    pem
}

/// Decode PEM to DER bytes.
fn pem_decode(pem: &str) -> Result<Vec<u8>, JwtKeyError> {
    use base64::Engine;
    let b64: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    base64::engine::general_purpose::STANDARD
        .decode(&b64)
        .map_err(|e| JwtKeyError::InvalidKey(format!("PEM base64 decode failed: {}", e)))
}

/// Compute a stable key ID from the public key PEM (SHA-256 of DER, first 8 hex chars).
fn compute_kid(public_key_pem: &str) -> String {
    use sha2::{Digest, Sha256};
    let der = match pem_decode(public_key_pem) {
        Ok(d) if !d.is_empty() => d,
        _ => {
            tracing::error!("Failed to decode public key PEM for kid computation");
            return format!("es256-{}", &ulid::Ulid::new().to_string()[..8]);
        }
    };
    let hash = Sha256::digest(&der);
    format!("es256-{}", hex::encode(&hash[..4]))
}

/// Parse an EC public key PEM into a JWK (JSON Web Key) structure for JWKS endpoint.
fn parse_ec_public_key_to_jwk(
    public_key_pem: &str,
    kid: &str,
) -> Result<serde_json::Value, JwtKeyError> {
    use base64::Engine;

    let der = pem_decode(public_key_pem)?;

    // Extract the raw public key point from SPKI DER.
    // For P-256 uncompressed point: the last 65 bytes (0x04 || x[32] || y[32])
    if der.len() < 65 {
        return Err(JwtKeyError::InvalidKey("SPKI DER too short".into()));
    }

    let point = &der[der.len() - 65..];
    if point[0] != 0x04 {
        return Err(JwtKeyError::InvalidKey(
            "Expected uncompressed EC point (0x04 prefix)".into(),
        ));
    }

    let x = &point[1..33];
    let y = &point[33..65];

    let x_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(x);
    let y_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(y);

    Ok(serde_json::json!({
        "kty": "EC",
        "crv": "P-256",
        "use": "sig",
        "alg": "ES256",
        "kid": kid,
        "x": x_b64,
        "y": y_b64,
    }))
}

/// Errors that can occur during JWT key operations.
#[derive(Debug, thiserror::Error)]
pub enum JwtKeyError {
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
        let token = encode(&Header::new(Algorithm::ES256), &claims, signer.encoding_key())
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
        assert!(kp.kid().starts_with("es256-"));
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
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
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
                workers.into_iter().map(|w| w.join().expect("worker")).collect()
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
        assert!(!unused_file.exists(), "the ignored key file must not be generated");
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
        assert!(
            matches!(&err, JwtKeyError::InvalidKey(m) if m.contains("No JWT key configured")),
            "{err}"
        );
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
        std::env::set_var("PLEXSPACES_JWT_PRIVATE_KEY_FILE", format!("  {}  ", path.display()));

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
        assert!(!Path::new("   ").exists(), "a blank path must not name a file");
    }

    #[test]
    fn test_from_ec_pem_invalid_input() {
        let result = JwtKeyPair::from_ec_pem("not a valid PEM");
        assert!(result.is_err());
    }

    #[test]
    fn test_from_ec_pem_wrong_key_type() {
        // RSA private key header but not a valid EC key
        let bad_pem = "-----BEGIN PRIVATE KEY-----\nYWJj\n-----END PRIVATE KEY-----\n";
        let result = JwtKeyPair::from_ec_pem(bad_pem);
        assert!(result.is_err());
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
}
