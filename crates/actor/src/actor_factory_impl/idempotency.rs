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

//! The per-actor idempotency stores of a node.

use std::collections::HashMap;
use std::sync::Arc;

use plexspaces_proto::common::v1::IdempotencyConfig;
use plexspaces_service_traits::{IdempotencyResult, IdempotencyStore};
use prost::Message as _;
use tokio::sync::Mutex;

/// Hands out the idempotency store an actor's mailbox asked for.
///
/// Deduplication is opt-in (`ActorConfig.mailbox.idempotency`): an actor that asks for none gets
/// no store and pays nothing. Actors that ask for the same configuration share one store, which
/// keeps their keys apart by mailbox id (see `idempotency_store_key`).
#[derive(Default)]
pub(super) struct IdempotencyStoreProvider {
    /// One store per distinct configuration, keyed by its wire encoding.
    stores: Mutex<HashMap<Vec<u8>, Arc<dyn IdempotencyStore>>>,
}

impl IdempotencyStoreProvider {
    /// The store for `config`; `None` when the actor set none or disabled it.
    ///
    /// # Errors
    /// The configuration is invalid or the backend cannot be opened.
    pub(super) async fn get(
        &self,
        config: Option<&IdempotencyConfig>,
    ) -> IdempotencyResult<Option<Arc<dyn IdempotencyStore>>> {
        let Some(config) = config.filter(|c| c.enabled) else {
            return Ok(None);
        };
        let key = config.encode_to_vec();
        let mut stores = self.stores.lock().await;
        if let Some(store) = stores.get(&key) {
            return Ok(Some(store.clone()));
        }
        let store = plexspaces_channel::mailbox::create_idempotency_store(Some(config)).await?;
        if let Some(store) = &store {
            stores.insert(key, store.clone());
        }
        Ok(store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled(capacity: u32) -> IdempotencyConfig {
        IdempotencyConfig {
            enabled: true,
            capacity_per_bucket: capacity,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn no_config_or_a_disabled_one_gives_no_store() {
        let provider = IdempotencyStoreProvider::default();
        assert!(provider.get(None).await.unwrap().is_none());
        let disabled = IdempotencyConfig::default();
        assert!(provider.get(Some(&disabled)).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn equal_configs_share_a_store_and_different_ones_do_not() {
        let provider = IdempotencyStoreProvider::default();
        let a = provider.get(Some(&enabled(200))).await.unwrap().unwrap();
        let b = provider.get(Some(&enabled(200))).await.unwrap().unwrap();
        let c = provider.get(Some(&enabled(300))).await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
    }

    #[tokio::test]
    async fn an_invalid_config_is_an_error_not_a_silent_default() {
        let provider = IdempotencyStoreProvider::default();
        assert!(matches!(
            provider.get(Some(&enabled(5))).await,
            Err(plexspaces_service_traits::IdempotencyError::Configuration(
                _
            ))
        ));
    }
}
