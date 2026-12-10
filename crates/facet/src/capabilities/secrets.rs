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

//! Secrets capability facet: read-only, tenant-scoped secrets for native actors.
//!
//! ## Purpose
//! Gives an actor the credentials the operator granted its tenant (`runtime.secrets`), without
//! them living in code, config or actor state.
//!
//! ## Design decisions
//! - `get(name)` only: no list (names cannot be discovered) and no write (rotation is the
//!   operator's). The node hands the facet its provider already wrapped in the allow-list, so a
//!   name that is not granted is `NotFound`, the same as a missing one.
//! - The tenant comes from the attach config the actor's container injects, like every
//!   capability facet; attaching without one fails. The facet takes no settings of its own.
//! - Values stay in [`Secret`]: `Debug` hides them and they are wiped on drop. The facet never
//!   logs a name's value.
//!
//! ## Example
//! ```rust,ignore
//! let secrets = container.facet::<SecretsFacet>()?;
//! let password = secrets.get("db-password").await?;
//! connect(std::str::from_utf8(password.expose())?);
//! ```

use crate::capabilities::attach_scope;
use crate::{Facet, FacetError};
use async_trait::async_trait;
use plexspaces_common::secrets::{Secret, SecretsError, SecretsProvider};
use plexspaces_common::{RequestContext, RequestContextExt};
use std::sync::Arc;

/// Default priority for the secrets facet.
pub const SECRETS_FACET_DEFAULT_PRIORITY: i32 = 20;

/// Facet that reads the secrets granted to the actor's tenant; see the module documentation.
pub struct SecretsFacet {
    provider: Arc<dyn SecretsProvider>,
    config: serde_json::Value,
    priority: i32,
    /// The actor's scope, set on attach.
    ctx: Option<RequestContext>,
}

impl SecretsFacet {
    /// Creates the facet over the node's secrets provider (behind the allow-list).
    ///
    /// # Errors
    /// [`FacetError::InvalidConfig`] for any key other than the ones the container adds.
    pub fn new(
        provider: Arc<dyn SecretsProvider>,
        config: serde_json::Value,
        priority: i32,
    ) -> Result<Self, FacetError> {
        if let Some(key) = config.as_object().and_then(|keys| {
            keys.keys()
                .find(|k| !crate::capabilities::is_container_key(k))
        }) {
            return Err(FacetError::InvalidConfig(format!(
                "secrets facet has no setting {key:?}"
            )));
        }
        Ok(Self {
            provider,
            config,
            priority,
            ctx: None,
        })
    }

    /// The secret `name` of the actor's tenant.
    ///
    /// # Errors
    /// [`SecretsError::NotFound`] for a missing or ungranted name (indistinguishable),
    /// `Invalid` for a malformed name, `Unavailable` when the provider cannot be read. A call
    /// before attach is `Unavailable`.
    pub async fn get(&self, name: &str) -> Result<Secret, SecretsError> {
        let ctx = self
            .ctx
            .as_ref()
            .ok_or_else(|| SecretsError::Unavailable("secrets facet is not attached".into()))?;
        self.provider.get(ctx, name).await
    }
}

#[async_trait]
impl Facet for SecretsFacet {
    fn facet_type(&self) -> &str {
        "secrets"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        config: serde_json::Value,
    ) -> Result<(), FacetError> {
        let (tenant_id, namespace) = attach_scope("SecretsFacet", &config)?;
        self.ctx = Some(RequestContext::new_without_auth(tenant_id, namespace));
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.ctx = None;
        Ok(())
    }

    fn get_config(&self) -> serde_json::Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Answers `<tenant>:<name>` as the value, except for the name `missing`.
    struct Echo;

    #[async_trait]
    impl SecretsProvider for Echo {
        async fn get(&self, ctx: &RequestContext, name: &str) -> Result<Secret, SecretsError> {
            if name == "missing" {
                return Err(SecretsError::NotFound(name.into()));
            }
            Ok(Secret::new(
                format!("{}:{name}", ctx.tenant_id()).into_bytes(),
            ))
        }
    }

    async fn attached(tenant: &str) -> SecretsFacet {
        let mut facet = SecretsFacet::new(Arc::new(Echo), json!({}), 20).unwrap();
        facet
            .on_attach("a@n", json!({"_tenant_id": tenant, "_namespace": "ns"}))
            .await
            .unwrap();
        facet
    }

    #[tokio::test]
    async fn an_actor_reads_its_own_tenants_secret_and_a_missing_one_is_not_found() {
        let acme = attached("acme").await;
        let globex = attached("globex").await;
        assert_eq!(acme.get("key").await.unwrap().expose(), b"acme:key");
        assert_eq!(globex.get("key").await.unwrap().expose(), b"globex:key");
        let error = acme.get("missing").await.unwrap_err();
        assert!(matches!(error, SecretsError::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_call_outside_attach_is_refused_and_attach_needs_a_tenant() {
        let mut facet = SecretsFacet::new(Arc::new(Echo), json!({}), 20).unwrap();
        let error = facet.get("key").await.unwrap_err();
        assert!(matches!(error, SecretsError::Unavailable(_)), "{error:?}");
        let error = facet.on_attach("a@n", json!({})).await.unwrap_err();
        assert!(matches!(error, FacetError::InvalidConfig(_)), "{error:?}");

        facet
            .on_attach("a@n", json!({"_tenant_id": "acme", "_namespace": ""}))
            .await
            .unwrap();
        assert!(facet.get("key").await.is_ok());
        facet.on_detach("a@n").await.unwrap();
        let error = facet.get("key").await.unwrap_err();
        assert!(matches!(error, SecretsError::Unavailable(_)), "{error:?}");
    }

    #[test]
    fn a_setting_the_facet_does_not_have_is_refused() {
        let error = SecretsFacet::new(Arc::new(Echo), json!({"prefix": "x"}), 20)
            .err()
            .unwrap();
        assert!(matches!(error, FacetError::InvalidConfig(m) if m.contains("prefix")));
        let reserved = json!({"priority": 3, "_tenant_id": "t", "_namespace": "n"});
        assert!(SecretsFacet::new(Arc::new(Echo), reserved, 20).is_ok());
    }
}
