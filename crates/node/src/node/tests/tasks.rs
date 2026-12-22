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

//! Startup of the node's background tasks (`runtime.tasks`).

use super::support::*;
use plexspaces_proto::common::v1::RetryPolicy;
use plexspaces_proto::node::v1::{RuntimeConfig, TaskQueueConfig};

fn queue(name: &str) -> TaskQueueConfig {
    TaskQueueConfig {
        name: name.to_string(),
        pool_name: "workers".to_string(),
        retry_policy: Some(RetryPolicy {
            max_attempts: 1,
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn node_with_tasks(tasks: Vec<TaskQueueConfig>) -> (TestDb, Arc<Node>) {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("tasks-node")
        .with_shared_db_connection_string(test_db.url())
        .with_listen_addr("127.0.0.1:8000")
        .build()
        .await;
    let mut runtime = node
        .service_locator()
        .get_runtime_config()
        .await
        .unwrap_or_default();
    runtime.tasks = tasks;
    node.service_locator()
        .register_runtime_config(RuntimeConfig { ..runtime })
        .await;
    (test_db, Arc::new(node))
}

#[tokio::test]
async fn no_queues_means_no_task_service() {
    let (_db, node) = node_with_tasks(vec![]).await;
    node.start_tasks().await.unwrap();
    assert!(node.service_locator().get_task_service().await.is_none());
}

#[tokio::test]
async fn configured_queues_register_a_service_that_shutdown_stops() {
    let (_db, node) = node_with_tasks(vec![queue("jobs")]).await;
    node.start_tasks().await.unwrap();
    let tasks = node
        .service_locator()
        .get_task_service()
        .await
        .expect("registered");
    let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
    let spec = plexspaces_proto::tasks::v1::TaskSpec {
        queue_name: "jobs".to_string(),
        method: "run".to_string(),
        ..Default::default()
    };
    let id = tasks.submit(&ctx, spec.clone()).await.unwrap();
    assert_eq!(tasks.get(&ctx, &id).await.unwrap().task_id, id);

    node.stop_tasks(std::time::Duration::from_secs(30)).await;
    assert!(matches!(
        tasks.submit(&ctx, spec).await,
        Err(plexspaces_common::task_service::TaskServiceError::Backend(
            _
        ))
    ));
}

#[tokio::test]
async fn an_invalid_queue_name_stops_startup() {
    let (_db, node) = node_with_tasks(vec![queue("bad name")]).await;
    let err = node.start_tasks().await.unwrap_err();
    assert!(err.to_string().contains("queue name"), "{err}");
}

/// Replies with the payload it was asked to run.
struct EchoWorker;

#[async_trait::async_trait]
impl plexspaces_actor::Actor for EchoWorker {
    async fn handle_message(
        &mut self,
        ctx: &plexspaces_actor::ActorContext,
        msg: Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        if msg.sender_id.is_empty() {
            return Ok(());
        }
        let from = ActorId::from_canonical(&msg.receiver_id)
            .map_err(|e| plexspaces_actor::BehaviorError::ProcessingError(e.to_string()))?;
        let reply = Message {
            payload: msg.payload.clone(),
            ..Default::default()
        };
        ctx.send_reply(
            Some(msg.correlation_id.as_str()),
            &msg.sender_id,
            from,
            reply,
        )
        .await
        .map_err(|e| plexspaces_actor::BehaviorError::ProcessingError(e.to_string()))
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::Custom("Echo".to_string())
    }
}

/// A submitted task runs on a real pool worker of the submitter's scope and its result is stored.
#[tokio::test]
async fn a_submitted_task_runs_on_a_real_pool_worker() {
    use plexspaces_proto::node::v1::{PoolTemplate, ReleaseSpec};
    use plexspaces_proto::pool::v1::{ActorConfig, PoolConfig};
    use plexspaces_proto::tasks::v1::{TaskCompletedEvent, TaskSpec, TaskStatus};

    let test_db = TestDb::new();
    let runtime = RuntimeConfig {
        pools: vec![PoolTemplate {
            pool: Some(PoolConfig {
                name: "workers".to_string(),
                min_size: 1,
                max_size: 2,
                initial_size: 1,
                actor_config: Some(ActorConfig {
                    actor_type: "echo".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }],
        tasks: vec![queue("jobs")],
        ..Default::default()
    };
    let node = NodeBuilder::new("tasks-e2e-node")
        .with_release_spec(ReleaseSpec {
            runtime: Some(runtime),
            ..Default::default()
        })
        .with_shared_db_connection_string(test_db.url())
        .with_listen_addr("127.0.0.1:8000")
        .build()
        .await;
    let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
    node.service_locator()
        .get_behavior_registry()
        .await
        .unwrap()
        .register_simple(&ctx, "test", "echo", || {
            Box::pin(async { Ok(Box::new(EchoWorker) as Box<dyn plexspaces_actor::Actor>) })
        })
        .await
        .unwrap();
    node.start_tasks().await.unwrap();

    let mut done = node
        .service_locator()
        .event_bus()
        .subscribe_system::<TaskCompletedEvent>()
        .await
        .unwrap();
    let tasks = node
        .service_locator()
        .get_task_service()
        .await
        .expect("registered");
    let spec = TaskSpec {
        queue_name: "jobs".to_string(),
        method: "run".to_string(),
        payload: b"hello".to_vec(),
        ..Default::default()
    };
    let id = tasks.submit(&ctx, spec).await.unwrap();

    use futures::StreamExt;
    let event = tokio::time::timeout(MAILBOX_WAIT, done.next())
        .await
        .expect("completion event")
        .unwrap();
    assert_eq!(event.task_id, id);
    let record = tasks.get(&ctx, &id).await.unwrap();
    assert_eq!(
        record.status,
        TaskStatus::TaskStatusSucceeded as i32,
        "{record:?}"
    );
    assert_eq!(record.result.unwrap().payload, b"hello");
    node.stop_tasks(std::time::Duration::from_secs(30)).await;
}
