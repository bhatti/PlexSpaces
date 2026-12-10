// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Read-only, tenant-scoped secrets: the contract, two providers and the allow-list.
//!
//! ## Purpose
//! Lets actors and guests read credentials the operator provides (database passwords, API
//! keys) without them living in code or in actor state. The node builds one provider from
//! `runtime.secrets` and always wraps it in [`AllowListSecretsProvider`], so no caller, the
//! SECRETS facet included, can read a name the operator did not grant to its tenant.
//!
//! ## Decisions
//! - Read-only and by exact name: no list (nobody can discover names) and no write (rotation
//!   is the operator's job).
//! - A name that is not granted is `NotFound`, the same as a missing one, so a caller cannot
//!   probe which secrets exist.
//! - The environment provider snapshots the variables at startup (no process-global reads at
//!   call time); the directory provider reads on every call, so a rotated file is seen at once.
//! - Values are never logged or formatted: [`Secret`]'s `Debug` prints `Secret(***)` and the
//!   bytes are wiped when it drops.

use crate::{RequestContext, RequestContextExt};
use async_trait::async_trait;
use plexspaces_proto::node::v1::{secrets_config::Provider, SecretsConfig};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt as _;
use zeroize::Zeroizing;

/// Variable-name prefix when `runtime.secrets.env.prefix` is empty.
pub const DEFAULT_ENV_PREFIX: &str = "PLEXSPACES_SECRET_";

/// Most tenant grants, and most names in one grant (the limits of the proto message).
const MAX_GRANTS: usize = 4096;
const MAX_GRANT_NAMES: usize = 1024;

/// Largest secret the directory provider reads.
pub const MAX_SECRET_BYTES: u64 = 1024 * 1024;

/// A secret value. It does not implement `Display`, and `Debug` hides the bytes.
pub struct Secret(Zeroizing<Vec<u8>>);

impl Secret {
    /// Wraps `bytes`.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// The value; the one place it leaves the type.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Why a secret could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecretsError {
    /// No such secret for the caller's tenant (missing, or not granted).
    #[error("secret not found: {0}")]
    NotFound(String),
    /// The provider could not be read (I/O); the cause is logged, not returned.
    #[error("secrets provider unavailable: {0}")]
    Unavailable(String),
    /// The name or the configuration is malformed.
    #[error("invalid secret request: {0}")]
    Invalid(String),
}

/// Source of secrets, read by the caller's tenant.
#[async_trait]
pub trait SecretsProvider: Send + Sync {
    /// The secret `name` of `ctx`'s tenant.
    ///
    /// # Errors
    /// [`SecretsError`]; see its variants.
    async fn get(&self, ctx: &RequestContext, name: &str) -> Result<Secret, SecretsError>;
}

/// Whether `name` (or a tenant id) is a shape every provider can map: 1..128 characters of
/// `[A-Za-z0-9._-]`, not starting with `.`.
pub fn is_valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Provider over environment variables `<prefix><TENANT>__<NAME>`: tenant and name are
/// upper-cased and every character other than `A-Z0-9` becomes `_`.
///
/// The snapshot is wiped when the provider drops, but the process environment itself stays
/// readable (`/proc/<pid>/environ`) and is inherited by children: prefer the directory provider
/// for high-value secrets.
pub struct EnvSecretsProvider {
    prefix: String,
    vars: HashMap<String, Zeroizing<String>>,
}

impl EnvSecretsProvider {
    /// A provider over `vars` (tests and embedders); see [`Self::from_process_env`].
    pub fn new(prefix: &str, vars: HashMap<String, String>) -> Self {
        let prefix = if prefix.is_empty() {
            DEFAULT_ENV_PREFIX
        } else {
            prefix
        };
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k, Zeroizing::new(v)))
            .collect();
        Self {
            prefix: prefix.to_string(),
            vars,
        }
    }

    /// A provider over the process environment as it is now (only the prefixed variables are
    /// kept). Variables that are not UTF-8 are skipped, and never make startup panic.
    pub fn from_process_env(prefix: &str) -> Self {
        let mut provider = Self::new(prefix, HashMap::new());
        for (key, value) in std::env::vars_os() {
            let (Some(key), Some(value)) = (key.to_str(), value.into_string().ok()) else {
                continue;
            };
            if key.starts_with(&provider.prefix) {
                provider.vars.insert(key.to_string(), Zeroizing::new(value));
            }
        }
        provider
    }

    /// The variable that holds `name` of `tenant`.
    fn variable(&self, tenant: &str, name: &str) -> String {
        let part = |s: &str| {
            s.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        };
        format!("{}{}__{}", self.prefix, part(tenant), part(name))
    }
}

#[async_trait]
impl SecretsProvider for EnvSecretsProvider {
    async fn get(&self, ctx: &RequestContext, name: &str) -> Result<Secret, SecretsError> {
        if !is_valid_secret_name(name) {
            return Err(SecretsError::Invalid(format!("bad secret name {name:?}")));
        }
        if !is_valid_secret_name(ctx.tenant_id()) {
            return Err(SecretsError::NotFound(name.to_string()));
        }
        self.vars
            .get(&self.variable(ctx.tenant_id(), name))
            .map(|value| Secret::new(value.as_bytes().to_vec()))
            .ok_or_else(|| SecretsError::NotFound(name.to_string()))
    }
}

/// Provider over a mounted directory `<root>/<tenant>/<name>`, the layout of a Kubernetes
/// secret volume.
pub struct DirectorySecretsProvider {
    root: PathBuf,
}

impl DirectorySecretsProvider {
    /// A provider over `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    async fn read(&self, tenant: &str, name: &str) -> Result<Secret, SecretsError> {
        let not_found = || SecretsError::NotFound(name.to_string());
        if !is_valid_secret_name(tenant) {
            return Err(not_found());
        }
        // A volume's own links (`name -> ..data/name`) stay inside the root; a link that leaves
        // it, however it is built, is refused by resolving the path and comparing.
        let root = tokio::fs::canonicalize(&self.root)
            .await
            .map_err(unavailable)?;
        let path = root.join(tenant).join(name);
        let resolved = match tokio::fs::canonicalize(&path).await {
            Ok(resolved) => resolved,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(not_found()),
            Err(e) => return Err(unavailable(e)),
        };
        if !resolved.starts_with(&root.join(tenant)) {
            return Err(not_found());
        }
        read_bounded(&resolved).await
    }
}

fn unavailable(e: std::io::Error) -> SecretsError {
    tracing::error!(error = %e, "secrets directory unreadable");
    SecretsError::Unavailable("secrets directory".into())
}

/// Opens the file once, checks that the handle is a regular file and reads at most the limit,
/// so a file swapped or grown after the path check cannot get past the cap.
async fn read_bounded(path: &Path) -> Result<Secret, SecretsError> {
    let file = tokio::fs::File::open(path).await.map_err(unavailable)?;
    let metadata = file.metadata().await.map_err(unavailable)?;
    if !metadata.is_file() {
        return Err(SecretsError::Invalid("not a file".into()));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_SECRET_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(unavailable)?;
    if bytes.len() as u64 > MAX_SECRET_BYTES {
        return Err(SecretsError::Invalid("larger than the limit".into()));
    }
    Ok(Secret::new(std::mem::take(&mut *bytes)))
}

#[async_trait]
impl SecretsProvider for DirectorySecretsProvider {
    async fn get(&self, ctx: &RequestContext, name: &str) -> Result<Secret, SecretsError> {
        if !is_valid_secret_name(name) {
            return Err(SecretsError::Invalid(format!("bad secret name {name:?}")));
        }
        self.read(ctx.tenant_id(), name).await
    }
}

/// Wraps a provider so that only granted `(tenant, name)` pairs reach it.
pub struct AllowListSecretsProvider {
    inner: Arc<dyn SecretsProvider>,
    grants: HashMap<String, HashSet<String>>,
}

impl AllowListSecretsProvider {
    /// Wraps `inner`; a tenant absent from `grants` reads nothing.
    pub fn new(inner: Arc<dyn SecretsProvider>, grants: HashMap<String, HashSet<String>>) -> Self {
        Self { inner, grants }
    }
}

#[async_trait]
impl SecretsProvider for AllowListSecretsProvider {
    async fn get(&self, ctx: &RequestContext, name: &str) -> Result<Secret, SecretsError> {
        let granted = self
            .grants
            .get(ctx.tenant_id())
            .is_some_and(|names| names.contains(name));
        if !granted {
            return Err(SecretsError::NotFound(name.to_string()));
        }
        self.inner.get(ctx, name).await
    }
}

/// Builds the node's provider from `runtime.secrets`: the chosen provider behind the allow-list.
///
/// # Errors
/// [`SecretsError::Invalid`] without a provider, with a malformed grant, or when two granted
/// pairs would read the same environment variable (`a-b` and `a_b` both map to `A_B`).
pub fn provider_from_config(
    config: &SecretsConfig,
) -> Result<Arc<dyn SecretsProvider>, SecretsError> {
    if config.grants.len() > MAX_GRANTS {
        return Err(SecretsError::Invalid(format!(
            "more than {MAX_GRANTS} grants"
        )));
    }
    let mut grants: HashMap<String, HashSet<String>> = HashMap::new();
    for grant in &config.grants {
        let valid = is_valid_secret_name(&grant.tenant_id)
            && grant.names.len() <= MAX_GRANT_NAMES
            && grant.names.iter().all(|name| is_valid_secret_name(name));
        if !valid {
            return Err(SecretsError::Invalid(format!(
                "bad grant for {:?}",
                grant.tenant_id
            )));
        }
        grants
            .entry(grant.tenant_id.clone())
            .or_default()
            .extend(grant.names.iter().cloned());
    }
    let inner: Arc<dyn SecretsProvider> = match &config.provider {
        Some(Provider::Env(env)) => {
            let prefix_ok = env.prefix.len() <= 64
                && env
                    .prefix
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            if !prefix_ok {
                return Err(SecretsError::Invalid(
                    "env prefix must be 0..64 of A-Z0-9_".into(),
                ));
            }
            let provider = EnvSecretsProvider::from_process_env(&env.prefix);
            let mut seen = HashSet::new();
            for (tenant, names) in &grants {
                for name in names {
                    if !seen.insert(provider.variable(tenant, name)) {
                        return Err(SecretsError::Invalid(format!(
                            "grants of {tenant:?} and another tenant or name map to one variable"
                        )));
                    }
                }
            }
            Arc::new(provider)
        }
        Some(Provider::Directory(dir)) => {
            if !Path::new(&dir.path).is_absolute() || dir.path.len() > 4096 {
                return Err(SecretsError::Invalid(
                    "directory path must be absolute".into(),
                ));
            }
            Arc::new(DirectorySecretsProvider::new(&dir.path))
        }
        None => {
            return Err(SecretsError::Invalid(
                "no secrets provider is configured".into(),
            ))
        }
    };
    Ok(Arc::new(AllowListSecretsProvider::new(inner, grants)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::node::v1::{DirectorySecrets, EnvSecrets, SecretGrant};

    fn ctx(tenant: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), "ns".to_string())
    }

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_secret_never_shows_its_value() {
        let secret = Secret::new(b"hunter2".to_vec());
        assert_eq!(format!("{secret:?}"), "Secret(***)");
        assert_eq!(secret.expose(), b"hunter2");
    }

    #[tokio::test]
    async fn env_secrets_are_read_per_tenant_with_the_default_prefix() {
        let env = EnvSecretsProvider::new(
            "",
            vars(&[
                ("PLEXSPACES_SECRET_ACME_CORP__DB_PASS", "a"),
                ("PLEXSPACES_SECRET_G__DB_PASS", "g"),
            ]),
        );
        assert_eq!(
            env.get(&ctx("acme-corp"), "db-pass")
                .await
                .unwrap()
                .expose(),
            b"a"
        );
        assert_eq!(env.get(&ctx("g"), "db-pass").await.unwrap().expose(), b"g");
        let missing = env.get(&ctx("other"), "db-pass").await.unwrap_err();
        assert_eq!(missing, SecretsError::NotFound("db-pass".into()));
        let bad = env.get(&ctx("g"), "../x").await.unwrap_err();
        assert!(matches!(bad, SecretsError::Invalid(_)), "{bad:?}");
    }

    #[tokio::test]
    async fn the_allow_list_hides_secrets_that_are_not_granted_exactly_like_missing_ones() {
        let pairs = vars(&[("P_ACME__A", "1"), ("P_ACME__B", "2")]);
        let inner = Arc::new(EnvSecretsProvider::new("P_", pairs));
        let grants = HashMap::from([("acme".to_string(), HashSet::from(["a".to_string()]))]);
        let list = AllowListSecretsProvider::new(inner, grants);
        assert_eq!(list.get(&ctx("acme"), "a").await.unwrap().expose(), b"1");
        // `b` exists but is not granted: the answer is the one a missing secret gets.
        let b = list.get(&ctx("acme"), "b").await.unwrap_err();
        assert_eq!(b, SecretsError::NotFound("b".into()));
        let a = list.get(&ctx("globex"), "a").await.unwrap_err();
        assert_eq!(a, SecretsError::NotFound("a".into()));
    }

    fn write(root: &Path, tenant: &str, name: &str, value: &str) {
        std::fs::create_dir_all(root.join(tenant)).unwrap();
        std::fs::write(root.join(tenant).join(name), value).unwrap();
    }

    #[tokio::test]
    async fn directory_secrets_are_read_per_tenant_and_see_a_rotated_value() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "acme", "key", "v1");
        write(dir.path(), "globex", "key", "other");
        let provider = DirectorySecretsProvider::new(dir.path());
        assert_eq!(
            provider.get(&ctx("acme"), "key").await.unwrap().expose(),
            b"v1"
        );
        write(dir.path(), "acme", "key", "v2");
        assert_eq!(
            provider.get(&ctx("acme"), "key").await.unwrap().expose(),
            b"v2"
        );
        let missing = provider.get(&ctx("acme"), "nope").await.unwrap_err();
        assert_eq!(missing, SecretsError::NotFound("nope".into()));
        let bad_tenant = provider.get(&ctx("../globex"), "key").await.unwrap_err();
        assert!(
            matches!(bad_tenant, SecretsError::NotFound(_)),
            "{bad_tenant:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_inside_the_tenant_directory_works_and_one_that_leaves_it_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "acme", "..data_v1", "inside");
        write(dir.path(), "globex", "key", "theirs");
        let acme = dir.path().join("acme");
        std::os::unix::fs::symlink("..data_v1", acme.join("kube")).unwrap();
        std::os::unix::fs::symlink("../globex/key", acme.join("escape")).unwrap();
        let provider = DirectorySecretsProvider::new(dir.path());
        assert_eq!(
            provider.get(&ctx("acme"), "kube").await.unwrap().expose(),
            b"inside"
        );
        let escaped = provider.get(&ctx("acme"), "escape").await.unwrap_err();
        assert!(matches!(escaped, SecretsError::NotFound(_)), "{escaped:?}");
    }

    #[tokio::test]
    async fn an_oversized_secret_is_refused_unread() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "acme",
            "big",
            &"x".repeat(MAX_SECRET_BYTES as usize + 1),
        );
        let provider = DirectorySecretsProvider::new(dir.path());
        let error = provider.get(&ctx("acme"), "big").await.unwrap_err();
        assert!(matches!(error, SecretsError::Invalid(_)), "{error:?}");
    }

    fn config(provider: Option<Provider>, grants: &[(&str, &[&str])]) -> SecretsConfig {
        SecretsConfig {
            provider,
            grants: grants
                .iter()
                .map(|(t, names)| SecretGrant {
                    tenant_id: t.to_string(),
                    names: names.iter().map(|n| n.to_string()).collect(),
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn the_node_provider_is_the_chosen_one_behind_the_allow_list() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "acme", "granted", "yes");
        write(dir.path(), "acme", "hidden", "no");
        let path = dir.path().display().to_string();
        let directory = Provider::Directory(DirectorySecrets { path });
        let granted = config(Some(directory), &[("acme", &["granted"])]);
        let provider = provider_from_config(&granted).unwrap();
        assert_eq!(
            provider
                .get(&ctx("acme"), "granted")
                .await
                .unwrap()
                .expose(),
            b"yes"
        );
        let hidden = provider.get(&ctx("acme"), "hidden").await.unwrap_err();
        assert_eq!(hidden, SecretsError::NotFound("hidden".into()));
        let other = provider.get(&ctx("globex"), "granted").await.unwrap_err();
        assert_eq!(other, SecretsError::NotFound("granted".into()));
    }

    #[tokio::test]
    async fn only_prefixed_utf8_variables_reach_the_snapshot_and_a_granted_one_is_served() {
        std::env::set_var("NW28_TEST_ACME__TOKEN", "from-env");
        std::env::set_var("NW28_OTHER_ACME__TOKEN", "unprefixed");
        let provider = EnvSecretsProvider::from_process_env("NW28_TEST_");
        assert_eq!(provider.vars.len(), 1);
        let env = Some(Provider::Env(EnvSecrets {
            prefix: "NW28_TEST_".into(),
        }));
        let node = provider_from_config(&config(env, &[("acme", &["token", "other"])])).unwrap();
        assert_eq!(
            node.get(&ctx("acme"), "token").await.unwrap().expose(),
            b"from-env"
        );
        let ungranted = node.get(&ctx("acme"), "nope").await.unwrap_err();
        assert_eq!(ungranted, SecretsError::NotFound("nope".into()));
        let blank_tenant = provider.get(&ctx(""), "token").await.unwrap_err();
        assert!(
            matches!(blank_tenant, SecretsError::NotFound(_)),
            "{blank_tenant:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_kubernetes_volume_chain_works_and_a_tenant_directory_link_out_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let acme = dir.path().join("acme");
        std::fs::create_dir_all(acme.join("..2024_ts")).unwrap();
        std::fs::write(acme.join("..2024_ts/key"), "volume").unwrap();
        std::os::unix::fs::symlink("..2024_ts", acme.join("..data")).unwrap();
        std::os::unix::fs::symlink("..data/key", acme.join("key")).unwrap();
        write(dir.path(), "globex", "key", "theirs");
        std::os::unix::fs::symlink("globex", dir.path().join("evil")).unwrap();
        let provider = DirectorySecretsProvider::new(dir.path());
        assert_eq!(
            provider.get(&ctx("acme"), "key").await.unwrap().expose(),
            b"volume"
        );
        let escaped = provider.get(&ctx("evil"), "key").await.unwrap_err();
        assert!(matches!(escaped, SecretsError::NotFound(_)), "{escaped:?}");
    }

    #[test]
    fn a_config_that_could_not_serve_safely_is_refused() {
        let env = || {
            Some(Provider::Env(EnvSecrets {
                prefix: String::new(),
            }))
        };
        let invalid = |cfg: SecretsConfig| {
            let error = provider_from_config(&cfg).err().unwrap();
            assert!(matches!(error, SecretsError::Invalid(_)), "{error:?}");
        };
        invalid(config(None, &[]));
        invalid(config(env(), &[("a", &["../x"])]));
        // `a-b` and `a_b` would read the same variable.
        invalid(config(env(), &[("a-b", &["k"]), ("a_b", &["k"])]));
        invalid(config(env(), &[("a__b", &["c"]), ("a", &["b__c"])]));
        invalid(config(env(), &[("A", &["k"]), ("a", &["k"])]));
        invalid(config(env(), &[("t", &["x-y", "x_y"])]));
        let prefix = |p: &str| Some(Provider::Env(EnvSecrets { prefix: p.into() }));
        invalid(config(prefix("lower_"), &[]));
        let relative = DirectorySecrets {
            path: "relative/dir".into(),
        };
        invalid(config(Some(Provider::Directory(relative)), &[]));
        assert!(provider_from_config(&config(env(), &[("a-b", &["k"]), ("c", &["k"])])).is_ok());
    }
}
