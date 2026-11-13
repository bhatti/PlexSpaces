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

//! The fan-out every ShardGroup operation (map, scatter-gather, broadcast, reduce, barrier) is
//! built on: one `ask` per shard in parallel, optionally stopping at a quorum.

use std::time::{Duration, Instant};

use futures::stream::{FuturesUnordered, StreamExt};
use plexspaces_actor::monitoring::record_node_shard_messages_received;
use plexspaces_actor::{ActorRefError, ActorRegistry, RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;
use tokio::task::JoinHandle;
use ulid::Ulid;

use crate::actor_service::ActorServiceImpl;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// One shard's outcome: `(shard_id, shard_actor_id, latency, success, error, reply)`.
pub(in crate::actor_service) type ShardResult =
    (u32, String, Duration, bool, String, Option<Message>);

/// What a spawned per-shard ask hands back: the shard, its actor id, when the ask started and
/// the reply or error.
type ShardAsk = (u32, String, Instant, Result<Message, ActorRefError>);

/// The id a request message gets: generated when empty, otherwise prefixed with `req-` unless it
/// already is a request or response id.
pub(super) fn request_message_id(id: &str) -> String {
    if id.is_empty() {
        format!("req-{}", Ulid::new().to_string())
    } else if !id.starts_with("req-") && !id.starts_with("res-") {
        format!("req-{}", id)
    } else {
        id.to_string()
    }
}

/// Spawns the `ask_with_sender` of `query_message` to every shard.
fn spawn_shard_asks(
    registry: &std::sync::Arc<ActorRegistry>,
    ctx: &RequestContext,
    shard_actor_ids: &[String],
    query_message: &Message,
    timeout: Duration,
) -> Result<Vec<JoinHandle<ShardAsk>>, BoxError> {
    let mut handles = Vec::with_capacity(shard_actor_ids.len());
    for (shard_id, shard_actor_id) in shard_actor_ids.iter().enumerate() {
        let correlation_id = format!("req-shard-{}-{}", shard_id, Ulid::new().to_string());
        let request_start = Instant::now();
        let mut msg = query_message.clone();
        msg.id = request_message_id(&msg.id);
        msg.receiver_id = shard_actor_id.clone();
        msg.message_type = "call".to_string();

        let registry_clone = registry.clone();
        let sid = shard_actor_id.clone();
        let ctx_task = ctx.clone();

        let shard_actor_id_parsed = plexspaces_actor::ActorId::from_canonical(&sid)
            .map_err(|e| format!("Invalid shard actor ID '{}': {}", sid, e))?;

        handles.push(tokio::spawn(async move {
            let result = registry_clone
                .ask_with_sender(&ctx_task, &shard_actor_id_parsed, msg, timeout, correlation_id)
                .await
                .map_err(|e| match e {
                    plexspaces_actor::ActorRegistryError::ActorNotFound(id) => {
                        ActorRefError::ActorNotFound(id.into())
                    }
                    plexspaces_actor::ActorRegistryError::Timeout => ActorRefError::Timeout,
                    plexspaces_actor::ActorRegistryError::VisibilityDenied(m) => {
                        ActorRefError::VisibilityDenied(m)
                    }
                    other => ActorRefError::SendFailed(other.to_string()),
                });
            (shard_id as u32, sid, request_start, result)
        }));
    }
    Ok(handles)
}

/// The error text of an `error_reply` payload (`{"error": "..."}`), or a generic one.
fn error_reply_message(reply: &Message) -> String {
    String::from_utf8(reply.payload.clone())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("error")?.as_str().map(String::from))
        .unwrap_or_else(|| "Actor handler failed".to_string())
}

/// Turns a finished ask into the shard's result, logging failures.
fn shard_result_of_ask(
    group_id: &str,
    operation_name: &str,
    ask: ShardAsk,
) -> ShardResult {
    let (shard_id, shard_actor_id, request_start, result) = ask;
    let latency = request_start.elapsed();
    match result {
        Ok(reply) => {
            if reply.message_type == "error_reply" {
                let error_msg = error_reply_message(&reply);
                tracing::warn!(
                    group_id = %group_id,
                    shard_id = shard_id,
                    actor_id = %shard_actor_id,
                    latency_ms = latency.as_millis(),
                    error = %error_msg,
                    "❌ [{}] Shard returned error reply",
                    operation_name
                );
                (shard_id, shard_actor_id, latency, false, error_msg, None)
            } else {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        group_id = %group_id,
                        shard_id = shard_id,
                        actor_id = %shard_actor_id,
                        latency_ms = latency.as_millis(),
                        "[{}] Received reply",
                        operation_name
                    );
                }
                (
                    shard_id,
                    shard_actor_id,
                    latency,
                    true,
                    String::new(),
                    Some(reply),
                )
            }
        }
        Err(e) => {
            let error_msg = e.to_string();
            tracing::warn!(
                group_id = %group_id,
                shard_id = shard_id,
                actor_id = %shard_actor_id,
                latency_ms = latency.as_millis(),
                error = %error_msg,
                "❌ [{}] Shard failed",
                operation_name
            );
            (shard_id, shard_actor_id, latency, false, error_msg, None)
        }
    }
}

/// Gathers the shards' results as they finish, until all are in or `required_successes` of them
/// succeeded; in the latter case the shards still pending are aborted and reported as failed
/// ("not awaited").
async fn collect_shard_results(
    group_id: &str,
    operation_name: &str,
    shard_actor_ids: &[String],
    handles: Vec<JoinHandle<ShardAsk>>,
    required_successes: Option<usize>,
    start_time: Instant,
) -> Result<Vec<ShardResult>, BoxError> {
    let abort_handles: Vec<_> = handles.iter().map(|h| h.abort_handle()).collect();
    let mut pending: FuturesUnordered<_> = handles.into_iter().collect();
    let mut results = Vec::with_capacity(shard_actor_ids.len());
    let mut successes = 0usize;
    while let Some(join_result) = pending.next().await {
        let ask = join_result.map_err(|e| format!("Task join error: {}", e))?;
        results.push(shard_result_of_ask(group_id, operation_name, ask));
        if results.last().is_some_and(|r| r.3) {
            successes += 1;
        }
        if required_successes.is_some_and(|required| successes >= required) {
            break;
        }
    }

    // Quorum reached: stop the stragglers and report them as not awaited.
    if !pending.is_empty() {
        for handle in &abort_handles {
            handle.abort();
        }
        for (shard_id, shard_actor_id) in shard_actor_ids.iter().enumerate() {
            if !results.iter().any(|r| r.0 == shard_id as u32) {
                results.push((
                    shard_id as u32,
                    shard_actor_id.clone(),
                    start_time.elapsed(),
                    false,
                    "not awaited: required replies already received".to_string(),
                    None,
                ));
            }
        }
    }

    results.sort_by_key(|r| r.0);
    Ok(results)
}

/// Logs how many of the shards replied.
fn log_collected_replies(
    group_id: &str,
    operation_name: &str,
    results: &[ShardResult],
    start_time: Instant,
) {
    let received_count = results.iter().filter(|r| r.3).count();
    let failed_count = results.len() - received_count;

    if failed_count > 0 {
        let errors: Vec<String> = results
            .iter()
            .filter_map(|r| {
                if !r.3 {
                    Some(format!("Shard {} ({}): {}", r.0, r.1, r.4))
                } else {
                    None
                }
            })
            .collect();
        tracing::warn!(
            group_id = %group_id,
            total_duration_ms = start_time.elapsed().as_millis(),
            received = received_count,
            failed = failed_count,
            total = results.len(),
            errors = ?errors,
            "⚠️  [{}] Collected replies: {}/{} succeeded, {} failed",
            operation_name,
            received_count,
            results.len(),
            failed_count
        );
    } else if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            group_id = %group_id,
            total_duration_ms = start_time.elapsed().as_millis(),
            received = received_count,
            total = results.len(),
            "[{}] Collected replies: {}/{} succeeded",
            operation_name,
            received_count,
            results.len()
        );
    }
}

impl ActorServiceImpl {
    /// Unified parallel operation helper (Erlang pmap pattern).
    ///
    /// With `required_successes = Some(n)` the call returns as soon as `n` shards have replied
    /// successfully: the remaining asks are cancelled and reported as failed ("not awaited"), so
    /// a quorum is not held up by a slow shard. With `None` every shard is awaited, bounded by
    /// `timeout` per shard.
    pub(in crate::actor_service) async fn parallel_operation_unified(
        &self,
        ctx: RequestContext,
        group_id: String,
        shard_actor_ids: Vec<String>,
        query_message: Message,
        timeout: Duration,
        operation_name: &str,
        required_successes: Option<usize>,
    ) -> Result<Vec<ShardResult>, BoxError> {
        let start_time = Instant::now();

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                group_id = %group_id,
                shard_count = shard_actor_ids.len(),
                timeout_secs = timeout.as_secs(),
                tenant_id = %ctx.tenant_id(),
                "[{}] Starting parallel operation (ask_with_sender)",
                operation_name
            );
        }

        let registry = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not found in ServiceLocator".to_string())?;
        let handles = spawn_shard_asks(&registry, &ctx, &shard_actor_ids, &query_message, timeout)?;
        let results = collect_shard_results(
            &group_id,
            operation_name,
            &shard_actor_ids,
            handles,
            required_successes,
            start_time,
        )
        .await?;

        for result in &results {
            if result.3 {
                record_node_shard_messages_received(&ctx, self.local_node_id.as_str());
            }
        }

        log_collected_replies(&group_id, operation_name, &results, start_time);

        Ok(results)
    }
}
