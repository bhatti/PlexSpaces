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

//! Background tasks: queue-backed work that runs on an elastic pool of workers.
//!
//! The node is configured with one worker pool template and one task queue (`runtime.pools`,
//! `runtime.tasks`). The example submits tasks through [`TaskClient`], cancels one before it
//! starts, and waits for completions on the node event bus (no polling).
//!
//! Tasks are delivered at least once: a handler that cannot repeat should be given an
//! `idempotency_key`, as the second submission below shows.

use futures::StreamExt;
use plexspaces_actor::ServiceLocator;
use plexspaces_proto::common::v1::RetryPolicy;
use plexspaces_proto::node::v1::{PoolTemplate, ReleaseSpec, RuntimeConfig, TaskQueueConfig};
use plexspaces_proto::pool::v1::{ActorConfig as PoolActorConfig, PoolConfig};
use plexspaces_proto::tasks::v1::{TaskCompletedEvent, TaskSpec, TaskStatus};
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, ActorContext, BehaviorError, Message,
    NodeBuilder, RequestContext, RequestContextExt, TaskClient, Value,
};
use std::time::Duration;
use tracing::info;

const TENANT_ID: &str = "acme-corp";
const NAMESPACE: &str = "jobs";
const QUEUE: &str = "reports";
const POOL: &str = "report-workers";
const WORKER_CLASS: &str = "report_worker";
/// Upper bound for a completion that has already happened; only reached when it was lost.
const COMPLETION_WAIT: Duration = Duration::from_secs(30);

/// Pool worker: one handler per task `method`.
#[gen_server_actor(name = "report_worker")]
struct ReportWorker {
    runs: u64,
}

#[plexspaces_handlers]
impl ReportWorker {
    /// `method = "uppercase"`: returns the payload text in upper case.
    #[handler("uppercase")]
    async fn uppercase(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        self.runs += 1;
        let text = String::from_utf8_lossy(&msg.payload).to_uppercase();
        Ok(json!({ "result": text, "runs": self.runs }))
    }
}

fn runtime_config() -> RuntimeConfig {
    RuntimeConfig {
        pools: vec![PoolTemplate {
            pool: Some(PoolConfig {
                name: POOL.to_string(),
                min_size: 1,
                max_size: 2,
                initial_size: 1,
                actor_config: Some(PoolActorConfig {
                    actor_type: WORKER_CLASS.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }],
        tasks: vec![TaskQueueConfig {
            name: QUEUE.to_string(),
            pool_name: POOL.to_string(),
            retry_policy: Some(RetryPolicy { max_attempts: 3, ..Default::default() }),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn spec(method: &str, payload: &str) -> TaskSpec {
    TaskSpec {
        queue_name: QUEUE.to_string(),
        method: method.to_string(),
        payload: payload.as_bytes().to_vec(),
        ..Default::default()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt().with_env_filter("info").init();
    std::env::set_var("BLOB_ENABLED", "false");
    std::env::set_var("PLEXSPACES_DISABLE_AUTH", "1");

    let node = NodeBuilder::new("background-tasks-node")
        .with_release_spec(ReleaseSpec {
            name: "background-tasks".to_string(),
            version: "0.0.0".to_string(),
            runtime: Some(runtime_config()),
            ..Default::default()
        })
        .with_listen_addr("127.0.0.1:8002")
        .with_in_memory_backends()
        .with_auth_disabled()
        .build_started()
        .await;
    // `build_started` returns before startup ends; the task service is registered during it.
    node.wait_ready().await?;
    let locator: std::sync::Arc<dyn ServiceLocator> = node.service_locator();
    let ctx = RequestContext::new_without_auth(TENANT_ID.to_string(), NAMESPACE.to_string());

    // The pool spawns workers of this class in the submitting scope.
    locator
        .get_behavior_registry()
        .await
        .ok_or("no behavior registry")?
        .register_simple(&ctx, "background_tasks", WORKER_CLASS, || {
            Box::pin(async {
                Ok(Box::new(ReportWorker { runs: 0 }) as Box<dyn plexspaces_sdk::Actor>)
            })
        })
        .await?;

    let tasks = TaskClient::from_service_locator(&locator).await?;
    let mut completed = locator.event_bus().subscribe_system::<TaskCompletedEvent>().await?;
    info!("Task service ready: queue '{QUEUE}' on pool '{POOL}'");

    // 1. A task runs on a pool worker and its result is recorded.
    let first = tasks.submit(&ctx, spec("uppercase", "quarterly report")).await?;
    let event = tokio::time::timeout(COMPLETION_WAIT, completed.next()).await?.ok_or("event bus closed")?;
    assert_eq!(event.task_id, first);
    let record = tasks.get(&ctx, &first).await?;
    assert_eq!(record.status, TaskStatus::TaskStatusSucceeded as i32);
    let result: Value = serde_json::from_slice(&record.result.ok_or("no result")?.payload)?;
    info!("task succeeded: {}", result["result"]);
    assert_eq!(result["result"], "QUARTERLY REPORT");

    // 2. An idempotency key makes a repeated submit return the first task.
    let keyed = TaskSpec { idempotency_key: "report-2026-q4".to_string(), ..spec("uppercase", "annual") };
    let a = tasks.submit(&ctx, keyed.clone()).await?;
    let b = tasks.submit(&ctx, keyed).await?;
    assert_eq!(a, b, "same key, same task");
    info!("idempotent submit returned the same task");
    let event = tokio::time::timeout(COMPLETION_WAIT, completed.next()).await?.ok_or("event bus closed")?;
    assert_eq!(event.task_id, a);

    // 3. A delayed task can be cancelled before it starts and never runs.
    let delayed = TaskSpec {
        initial_delay: Some(prost_types::Duration { seconds: 3600, nanos: 0 }),
        ..spec("uppercase", "later")
    };
    let id = tasks.submit(&ctx, delayed).await?;
    let status = tasks.cancel(&ctx, &id).await?;
    assert_eq!(status, TaskStatus::TaskStatusCancelled);
    info!("task cancelled before it started");

    let (listed, more) = tasks.list(&ctx, 0, 10, Some(TaskStatus::TaskStatusSucceeded)).await?;
    assert_eq!((listed.len(), more), (2, false));

    info!("Background Tasks example completed.");
    Ok(())
}
