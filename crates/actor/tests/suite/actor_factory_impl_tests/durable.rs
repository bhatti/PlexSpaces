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

//! Tests of durable actors and their channels.

use super::*;

fn persistent_config() -> Option<plexspaces_proto::v1::actor::ActorConfig> {
    Some(plexspaces_proto::v1::actor::ActorConfig {
        enable_persistence: true,
        ..Default::default()
    })
}

#[tokio::test]
async fn enable_persistence_spawns_a_durable_actor_on_the_nodes_channel_repository() {
    let repository = plexspaces_channel::create_channel_repository_from_shared_db(
        &plexspaces_proto::storage::v1::SharedDbConfig {
            connection_string: "sqlite::memory:".to_string(),
            auto_migrate: true,
            ..Default::default()
        },
    )
    .await
    .expect("an in-memory channel repository");
    let factory =
        ActorFactoryImpl::new_arc(create_test_service_locator().await, Some(repository)).await;
    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    let spec = make_spawn_spec(
        &test_actor_id("durable-actor"),
        "test-type",
        persistent_config(),
        HashMap::new(),
    );

    let result = factory.spawn_actor(&ctx, &spec, vec![]).await;
    assert!(result.is_ok(), "{:?}", result.err());
}

/// A repository whose channels live in memory only, so they cannot make a mailbox durable.
struct InMemoryOnlyRepository;

#[async_trait]
impl plexspaces_channel::ChannelRepository for InMemoryOnlyRepository {
    async fn get_or_create(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> plexspaces_channel::ChannelResult<Arc<dyn plexspaces_channel::Channel>> {
        let config = plexspaces_proto::channel::v1::ChannelConfig {
            name: name.to_string(),
            provider: plexspaces_proto::channel::v1::ChannelProvider::ChannelProviderInMemory
                as i32,
            ..Default::default()
        };
        Ok(Arc::from(
            plexspaces_channel::create_channel(ctx, config).await?,
        ))
    }

    async fn get_or_create_with_claim(
        &self,
        ctx: &RequestContext,
        name: &str,
        _options: plexspaces_channel::ClaimOptions,
    ) -> plexspaces_channel::ChannelResult<Arc<dyn plexspaces_channel::Channel>> {
        self.get_or_create(ctx, name).await
    }

    async fn pending_channels(
        &self,
        _prefix: &str,
        _limit: u32,
    ) -> plexspaces_channel::ChannelResult<Vec<plexspaces_channel::PendingChannel>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn enable_persistence_with_a_non_durable_channel_fails_with_a_persistence_error() {
    use plexspaces_actor::ServiceLocator;
    use plexspaces_node::create_default_service_locator;

    let locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    register_test_type(locator.get_behavior_registry().await.unwrap()).await;
    let factory = ActorFactoryImpl::new_arc(
        locator as Arc<dyn plexspaces_actor::ServiceLocator>,
        Some(Arc::new(InMemoryOnlyRepository)),
    )
    .await;
    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    let spec = make_spawn_spec(
        &test_actor_id("non-durable"),
        "test-type",
        persistent_config(),
        HashMap::new(),
    );

    let error = factory
        .spawn_actor(&ctx, &spec, vec![])
        .await
        .err()
        .expect("spawn must fail");
    assert!(
        error.to_string().contains("Persistence unavailable"),
        "{error}"
    );
}

/// Records the scope each durable channel is requested for, then refuses (the point is the scope).
struct ScopeRecordingRepository(std::sync::Mutex<Vec<(String, String)>>);

#[async_trait]
impl plexspaces_channel::ChannelRepository for ScopeRecordingRepository {
    async fn get_or_create(
        &self,
        ctx: &RequestContext,
        _name: &str,
    ) -> plexspaces_channel::ChannelResult<Arc<dyn plexspaces_channel::Channel>> {
        self.0
            .lock()
            .unwrap()
            .push((ctx.tenant_id().to_string(), ctx.namespace().to_string()));
        Err(plexspaces_channel::ChannelError::BackendError(
            "recording only".to_string(),
        ))
    }

    async fn get_or_create_with_claim(
        &self,
        ctx: &RequestContext,
        name: &str,
        _options: plexspaces_channel::ClaimOptions,
    ) -> plexspaces_channel::ChannelResult<Arc<dyn plexspaces_channel::Channel>> {
        self.get_or_create(ctx, name).await
    }

    async fn pending_channels(
        &self,
        _prefix: &str,
        _limit: u32,
    ) -> plexspaces_channel::ChannelResult<Vec<plexspaces_channel::PendingChannel>> {
        Ok(Vec::new())
    }
}

async fn factory_with_repository(
    repo: Arc<dyn plexspaces_channel::ChannelRepository>,
) -> Arc<ActorFactoryImpl> {
    use plexspaces_actor::ServiceLocator;
    use plexspaces_node::create_default_service_locator;
    let locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    register_test_type(locator.get_behavior_registry().await.unwrap()).await;
    ActorFactoryImpl::new_arc(
        locator as Arc<dyn plexspaces_actor::ServiceLocator>,
        Some(repo),
    )
    .await
}

/// Registers `test-type` in every scope these tests spawn in (the registry is keyed by scope).
async fn register_test_type(
    registry: Arc<plexspaces_actor::BehaviorRegistry>,
) -> Arc<plexspaces_actor::BehaviorRegistry> {
    for scope in super::fixture_scopes() {
        registry
            .register(&scope, "test", "test-type", |_scope, _args| {
                Box::pin(async move {
                    Ok(Box::new(TestBehavior::new()) as Box<dyn plexspaces_actor::Actor>)
                })
            })
            .await
            .unwrap();
    }
    registry
}

#[tokio::test]
async fn a_durable_actors_channel_is_scoped_to_the_tenant_and_namespace_its_mailbox_uses() {
    let repo = Arc::new(ScopeRecordingRepository(Default::default()));
    let factory = factory_with_repository(repo.clone()).await;
    let ctx = RequestContext::new_without_auth("acme".to_string(), "caller-ns".to_string());
    let mut spec = make_spawn_spec(
        &test_actor_id("scoped"),
        "test-type",
        persistent_config(),
        HashMap::new(),
    );
    spec.tenant_id = String::new();
    spec.namespace = "actor-ns".to_string();

    let error = factory
        .spawn_actor(&ctx, &spec, vec![])
        .await
        .err()
        .expect("the repository refuses");
    assert!(
        error
            .to_string()
            .contains("Failed to open the durable channel")
            && error.to_string().contains("recording only"),
        "{error}"
    );

    // The actor is created in its own namespace; the channel must be stored there too, not under
    // the caller's namespace, or the mailbox and its channel would describe different actors.
    assert_eq!(
        *repo.0.lock().unwrap(),
        [("acme".to_string(), "actor-ns".to_string())]
    );
}

#[tokio::test]
async fn spawning_into_another_tenant_is_refused_before_any_channel_is_opened() {
    let repo = Arc::new(ScopeRecordingRepository(Default::default()));
    let factory = factory_with_repository(repo.clone()).await;
    let ctx = RequestContext::new_without_auth("acme".to_string(), "ns".to_string());
    let mut spec = make_spawn_spec(
        &test_actor_id("cross-tenant"),
        "test-type",
        persistent_config(),
        HashMap::new(),
    );
    spec.tenant_id = "globex".to_string();

    let error = factory
        .spawn_actor(&ctx, &spec, vec![])
        .await
        .err()
        .expect("must be refused");
    assert!(
        error.to_string().contains("Tenant isolation violation"),
        "{error}"
    );
    assert!(repo.0.lock().unwrap().is_empty());
}
