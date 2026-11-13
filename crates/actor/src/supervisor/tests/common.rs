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

//! Shared helpers for supervisor tests.

use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};

use crate::behavior::MockBehavior;
use crate::supervisor::{RestartPolicy, SupervisionStrategy, Supervisor, SupervisorEvent};
use crate::ActorId;

pub(super) fn test_actor_id(name: &str) -> ActorId {
    ActorId::new(name, "worker", "default", "localhost").expect("test actor id must be valid")
}

pub(super) fn test_actor_id_string(name: &str) -> String {
    test_actor_id(name).to_string()
}

/// The next supervisor event (`None` once the channel is closed). A hang guard, not an
/// expectation: a test that waits for an event that never comes fails instead of hanging.
pub(super) async fn next_event(
    events: &mut tokio::sync::mpsc::Receiver<SupervisorEvent>,
) -> Option<SupervisorEvent> {
    tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
        .await
        .expect("no supervisor event within the hang guard")
}

/// Helper function to create a test supervisor over fresh registries
pub(super) async fn create_test_supervisor(
    id: String,
    strategy: SupervisionStrategy,
) -> (Supervisor, tokio::sync::mpsc::Receiver<SupervisorEvent>) {
    create_test_supervisor_with(id, strategy, crate::in_memory_object_registry().await)
}

fn create_test_supervisor_with(
    id: String,
    strategy: SupervisionStrategy,
    objects: std::sync::Arc<dyn crate::actor_context::ObjectRegistry>,
) -> (Supervisor, tokio::sync::mpsc::Receiver<SupervisorEvent>) {
    Supervisor::new(
        test_actor_id_string(&id),
        strategy,
        std::sync::Arc::new(crate::ActorRegistry::new("test-node".to_string(), objects, std::sync::Arc::new(crate::NoMetricScopes))),
        std::sync::Arc::new(plexspaces_facet::FacetRegistry::new()),
    )
}

/// Helper function to create a ChildSpec with an async factory (wraps the sync actor creation).
pub(super) fn create_child_spec_sync(id: String, restart: RestartPolicy) -> crate::ChildSpec {
    create_child_spec_with(id, restart, || Box::new(MockBehavior::new()))
}

/// A child spec whose start function builds the behavior with `behavior`.
pub(super) fn create_child_spec_with(
    id: String,
    restart: RestartPolicy,
    behavior: impl Fn() -> Box<dyn crate::Actor> + Send + Sync + 'static,
) -> crate::ChildSpec {
    create_child_spec_with_mail(id, restart, behavior, Vec::new())
}

/// Like [`create_child_spec_with`], and every instance the start function builds has `mail`
/// in its mailbox before it starts: with a behavior that crashes on a message, each instance
/// dies right after it starts.
pub(super) fn create_child_spec_with_mail(
    id: String,
    restart: RestartPolicy,
    behavior: impl Fn() -> Box<dyn crate::Actor> + Send + Sync + 'static,
    mail: Vec<plexspaces_proto::common::v1::Message>,
) -> crate::ChildSpec {
    use crate::child_spec::{ChildSpec, StartedChild};
    use crate::ActorInstance;
    use std::sync::Arc;

    let child_actor_id = test_actor_id(&id);
    let id_for_factory = id.clone();
    let behavior = Arc::new(behavior);
    let mail = Arc::new(mail);
    let start_fn: crate::child_spec::StartFn = Arc::new(move || {
        let child_name = id_for_factory.clone();
        let behavior = Arc::clone(&behavior);
        let mail = Arc::clone(&mail);
        Box::pin(async move {
            let actor_id = test_actor_id(&child_name);
            let actor_mailbox_pair = Mailbox::new(
                MailboxConfig::default(),
                actor_id.to_string(),
                String::new(),
                String::new(),
                None,
                None,
            )
            .await
            .map_err(|e| crate::ActorError::InvalidState(e.to_string()))?;
            let actor = ActorInstance::new(
                actor_id.clone(),
                behavior(),
                actor_mailbox_pair,
                crate::ActorContext::new(
                    "unassigned".to_string(),
                    "test-tenant".to_string(),
                    "test".to_string(),
                    std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
                    None,
                ),
            );
            for message in mail.iter() {
                actor.send(message.clone()).await?;
            }
            Ok(StartedChild::Worker {
                actor: Box::new(actor),
            })
        })
    });

    let mut spec = ChildSpec::worker(child_actor_id, start_fn).with_restart(restart.to_proto());
    if let RestartPolicy::ExponentialBackoff {
        initial_delay_ms,
        max_delay_ms,
        factor,
    } = restart
    {
        let millis = |ms: u64| prost_types::Duration {
            seconds: (ms / 1000) as i64,
            nanos: ((ms % 1000) * 1_000_000) as i32,
        };
        spec.proto.exponential_backoff = Some(plexspaces_proto::common::v1::RetryPolicy {
            backoff_multiplier: factor,
            initial_delay: Some(millis(initial_delay_ms)),
            max_delay: Some(millis(max_delay_ms)),
            ..Default::default()
        });
    }
    spec
}
