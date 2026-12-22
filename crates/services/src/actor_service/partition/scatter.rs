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

//! Map and scatter-gather over a ShardGroup: query every shard and report each shard's reply
//! with latency statistics (scatter-gather also aggregates the replies).

use std::time::{Duration, Instant, SystemTime};

use plexspaces_actor::monitoring::{
    record_node_shard_operation, record_node_shard_operation_failed,
};
use plexspaces_actor::parallel::shard_group_config;
use plexspaces_actor::RequestContext;
use plexspaces_proto::actor::v1::{
    MapShardGroupRequest, MapShardGroupResponse, ScatterGatherRequest, ScatterGatherResponse,
    ScatterGatherStats, ShardGroup, ShardGroupAggregationStrategy, ShardQueryResponse,
};
use plexspaces_proto::common::v1::Message;
use ulid::Ulid;

use super::parallel::ShardResult;
use crate::actor_service::ActorServiceImpl;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A request's timeout, or `default` when it carries none.
pub(super) fn timeout_or(timeout: Option<prost_types::Duration>, default: Duration) -> Duration {
    timeout
        .as_ref()
        .map(plexspaces_actor::parallel::clamp_proto_timeout)
        .unwrap_or(default)
}

fn proto_duration(duration: Duration) -> prost_types::Duration {
    prost_types::Duration {
        seconds: duration.as_secs() as i64,
        nanos: duration.subsec_nanos() as i32,
    }
}

/// The shards' replies as proto responses, with the counts and latency bounds of the run.
struct CollectedShards {
    shard_responses: Vec<ShardQueryResponse>,
    shards_responded: usize,
    shards_failed: usize,
    max_latency: Duration,
    min_latency: Duration,
}

impl CollectedShards {
    fn from_results(results: Vec<ShardResult>) -> Self {
        let mut collected = Self {
            shard_responses: Vec::new(),
            shards_responded: 0,
            shards_failed: 0,
            max_latency: Duration::ZERO,
            min_latency: Duration::MAX,
        };

        for (shard_id, shard_actor_id, latency, success, error, proto_response) in results {
            if success {
                collected.shards_responded += 1;
                if latency < collected.min_latency {
                    collected.min_latency = latency;
                }
            } else {
                collected.shards_failed += 1;
            }
            if latency > collected.max_latency {
                collected.max_latency = latency;
            }

            collected.shard_responses.push(ShardQueryResponse {
                request_id: ulid::Ulid::new().to_string(),
                shard_id,
                shard_actor_id,
                response: proto_response,
                latency: Some(proto_duration(latency)),
                success,
                error,
            });
        }
        collected
    }

    /// Milliseconds of the fastest successful reply, 0 when none succeeded.
    fn min_latency_ms(&self) -> u128 {
        if self.min_latency == Duration::MAX {
            0
        } else {
            self.min_latency.as_millis()
        }
    }

    fn stats(&self, group: &ShardGroup) -> ScatterGatherStats {
        ScatterGatherStats {
            shards_queried: shard_group_config(group).shard_count,
            shards_responded: self.shards_responded as u32,
            shards_failed: self.shards_failed as u32,
            max_latency: Some(proto_duration(self.max_latency)),
        }
    }

    /// The `(shard_id, reply)` of the shards that answered successfully.
    fn successful_responses(&self) -> Vec<(u32, Message)> {
        self.shard_responses
            .iter()
            .filter(|r| r.success)
            .filter_map(|r| r.response.clone().map(|resp| (r.shard_id, resp)))
            .collect()
    }

    /// One line per failed shard.
    fn failed_details(&self) -> Vec<String> {
        self.shard_responses
            .iter()
            .filter(|r| !r.success)
            .map(|r| format!("shard {}({}): {}", r.shard_id, r.shard_actor_id, r.error))
            .collect()
    }
}

/// The message carrying a scatter-gather aggregate.
fn aggregated_message(payload: Vec<u8>) -> Message {
    Message {
        id: format!("scatter-gather-{}", Ulid::new()),
        sender_id: "scatter-gather".to_string(),
        receiver_id: String::new(),
        channel: String::new(),
        message_type: "aggregated".to_string(),
        payload,
        timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
        headers: std::collections::HashMap::new(),
        priority: 0,
        ttl: None,
        delivery_count: 0,
        idempotency_key: String::new(),
        conflict_resolution: 0,
        correlation_id: String::new(),
        reply_to: String::new(),
        partition_key: String::new(),
        uri_path: String::new(),
        uri_method: String::new(),
    }
}

/// Combines the successful replies by the requested strategy: CONCAT joins the payloads, MERGE
/// sums the numeric ones, anything else yields the first reply.
fn aggregate_responses(
    aggregation: i32,
    successful_responses: Vec<(u32, Message)>,
) -> Option<Message> {
    match aggregation {
        x if x == ShardGroupAggregationStrategy::ShardGroupAggregationConcat as i32 => {
            let mut aggregated_payloads = Vec::new();
            for (_shard_id, resp) in successful_responses {
                aggregated_payloads.push(resp.payload);
            }
            Some(aggregated_message(aggregated_payloads.concat()))
        }
        x if x == ShardGroupAggregationStrategy::ShardGroupAggregationMerge as i32 => {
            let mut sum: i64 = 0;
            for (_shard_id, resp) in successful_responses {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&resp.payload) {
                    if let Some(num) = value.as_i64() {
                        sum += num;
                    } else if let Some(num) = value.as_f64() {
                        sum += num as i64;
                    }
                }
            }
            Some(aggregated_message(
                serde_json::json!({ "sum": sum }).to_string().into_bytes(),
            ))
        }
        _ => successful_responses
            .first()
            .map(|(_shard_id, resp)| resp.clone()),
    }
}

impl ActorServiceImpl {
    /// Records that one shard operation ran (and failed, when a shard did not answer).
    fn record_shard_operation(&self, ctx: &RequestContext, shards_failed: usize) {
        record_node_shard_operation(ctx, self.local_node_id.as_str());
        if shards_failed > 0 {
            record_node_shard_operation_failed(ctx, self.local_node_id.as_str());
        }
    }

    /// Internal implementation of map_shard_group
    pub(in crate::actor_service) async fn map_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: MapShardGroupRequest,
    ) -> Result<MapShardGroupResponse, BoxError> {
        Self::authorize_messages(ctx, req.map_function.iter())?;
        let start_time = Instant::now();
        let group_id = req.group_id.clone();
        let request_id = req.request_id.clone();

        let group = self.scoped_shard_group(ctx, &group_id).await?;

        let timeout = timeout_or(req.timeout, Duration::from_secs(10));

        let query_proto = req
            .map_function
            .ok_or_else(|| "map_function is required".to_string())?;

        let results = self
            .parallel_operation_unified(
                ctx.clone(),
                group_id.clone(),
                group.shard_actor_ids.clone(),
                query_proto,
                timeout,
                "MAP_SHARD_GROUP",
                None,
            )
            .await?;

        let collected = CollectedShards::from_results(results);

        self.record_shard_operation(ctx, collected.shards_failed);
        log_map_outcome(&group_id, &group, &collected, start_time.elapsed());

        let stats = collected.stats(&group);
        Ok(MapShardGroupResponse {
            request_id,
            shard_results: collected.shard_responses,
            stats: Some(stats),
        })
    }

    /// Internal implementation of scatter_gather
    pub(in crate::actor_service) async fn scatter_gather_internal(
        &self,
        ctx: &RequestContext,
        req: ScatterGatherRequest,
    ) -> Result<ScatterGatherResponse, BoxError> {
        Self::authorize_messages(ctx, req.query.iter())?;
        let start_time = Instant::now();
        let group_id = req.group_id.clone();
        let request_id = req.request_id.clone();

        let group = self.scoped_shard_group(ctx, &group_id).await?;

        let timeout = timeout_or(req.timeout, Duration::from_secs(5));

        let query = req.query.ok_or_else(|| "query is required".to_string())?;

        let results = self
            .parallel_operation_unified(
                ctx.clone(),
                group_id.clone(),
                group.shard_actor_ids.clone(),
                query,
                timeout,
                "SCATTER_GATHER",
                None,
            )
            .await?;

        let collected = CollectedShards::from_results(results);

        // A gather that misses the minimum is an error and is not recorded as an operation.
        enforce_min_responses(&group_id, &collected, req.min_responses)?;

        let result = aggregate_responses(req.aggregation, collected.successful_responses());

        self.record_shard_operation(ctx, collected.shards_failed);
        log_scatter_gather_outcome(
            &group_id,
            &group,
            &collected,
            result.is_some(),
            start_time.elapsed(),
        );

        let stats = collected.stats(&group);
        Ok(ScatterGatherResponse {
            request_id,
            result,
            shard_responses: collected.shard_responses,
            stats: Some(stats),
        })
    }
}

/// Fails (and logs at error level) when fewer than `min_responses` shards answered.
fn enforce_min_responses(
    group_id: &str,
    collected: &CollectedShards,
    min_responses: u32,
) -> Result<(), BoxError> {
    if collected.shards_responded >= min_responses as usize {
        return Ok(());
    }
    let error_msg = format!(
        "Scatter-gather failed: only {} shards responded, minimum required: {}. Failed: [{}]",
        collected.shards_responded,
        min_responses,
        collected.failed_details().join("; ")
    );
    tracing::error!(
        group_id = %group_id,
        shards_responded = collected.shards_responded,
        min_required = min_responses,
        "❌ [SCATTER_GATHER] {}",
        error_msg
    );
    Err(error_msg.into())
}

/// Logs the outcome of a scatter-gather at debug level.
fn log_scatter_gather_outcome(
    group_id: &str,
    group: &ShardGroup,
    collected: &CollectedShards,
    has_aggregated_result: bool,
    total_duration: Duration,
) {
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            group_id = %group_id,
            total_duration_ms = total_duration.as_millis(),
            shards_queried = shard_group_config(group).shard_count,
            shards_responded = collected.shards_responded,
            shards_failed = collected.shards_failed,
            min_latency_ms = collected.min_latency_ms(),
            max_latency_ms = collected.max_latency.as_millis(),
            has_aggregated_result,
            "[SCATTER_GATHER] Scatter-gather operation completed: {}/{} shards responded successfully",
            collected.shards_responded,
            shard_group_config(group).shard_count
        );
    }
}

/// Logs the outcome of a map: a warning naming the failed shards, or a debug line.
fn log_map_outcome(
    group_id: &str,
    group: &ShardGroup,
    collected: &CollectedShards,
    total_duration: Duration,
) {
    let shards_responded = collected.shards_responded;
    let shards_failed = collected.shards_failed;
    if shards_failed > 0 {
        let failed_shards: Vec<String> = collected
            .shard_responses
            .iter()
            .filter_map(|r| {
                if !r.success {
                    Some(format!(
                        "Shard {} ({}): {}",
                        r.shard_id, r.shard_actor_id, r.error
                    ))
                } else {
                    None
                }
            })
            .collect();
        tracing::warn!(
            group_id = %group_id,
            total_duration_ms = total_duration.as_millis(),
            shards_queried = shard_group_config(group).shard_count,
            shards_responded,
            shards_failed,
            failed_shards = ?failed_shards,
            min_latency_ms = collected.min_latency_ms(),
            max_latency_ms = collected.max_latency.as_millis(),
            "⚠️  [MAP_SHARD_GROUP] Parallel map operation completed: {}/{} shards responded, {} failed",
            shards_responded,
            shard_group_config(group).shard_count,
            shards_failed
        );
    } else if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            group_id = %group_id,
            total_duration_ms = total_duration.as_millis(),
            shards_queried = shard_group_config(group).shard_count,
            shards_responded,
            min_latency_ms = collected.min_latency_ms(),
            max_latency_ms = collected.max_latency.as_millis(),
            "[MAP_SHARD_GROUP] Parallel map operation completed: {}/{} shards responded successfully",
            shards_responded,
            shard_group_config(group).shard_count
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_timeout_is_clamped_to_zero_and_the_shard_maximum() {
        let default = Duration::from_secs(5);
        let proto = |seconds, nanos| Some(prost_types::Duration { seconds, nanos });
        let max = Duration::from_secs(plexspaces_actor::parallel::MAX_SHARD_TIMEOUT_SECS);

        assert_eq!(timeout_or(None, default), default);
        assert_eq!(
            timeout_or(proto(2, 500_000_000), default),
            Duration::from_millis(2_500)
        );
        assert_eq!(timeout_or(proto(-5, 0), default), Duration::ZERO);
        assert_eq!(
            timeout_or(proto(1, -2_000_000_000), default),
            Duration::ZERO
        );
        assert_eq!(
            timeout_or(proto(0, i32::MAX), default),
            Duration::from_nanos(i32::MAX as u64)
        );
        assert_eq!(timeout_or(proto(i64::MAX, 0), default), max);
        assert_eq!(
            timeout_or(proto(i64::MIN, i32::MIN), default),
            Duration::ZERO
        );
    }

    fn shard(shard_id: u32, millis: u64, success: bool) -> ShardResult {
        (
            shard_id,
            format!("actor-{shard_id}"),
            Duration::from_millis(millis),
            success,
            if success {
                String::new()
            } else {
                "boom".to_string()
            },
            None,
        )
    }

    #[test]
    fn collected_shards_count_outcomes_and_bound_the_latencies() {
        let collected = CollectedShards::from_results(vec![
            shard(0, 30, true),
            shard(1, 10, true),
            shard(2, 90, false),
        ]);

        assert_eq!(
            (collected.shards_responded, collected.shards_failed),
            (2, 1)
        );
        assert_eq!(collected.shard_responses.len(), 3);
        // A failed shard's latency counts toward the maximum but not the minimum.
        assert_eq!(collected.max_latency, Duration::from_millis(90));
        assert_eq!(collected.min_latency_ms(), 10);
        assert_eq!(collected.shard_responses[2].error, "boom");
        assert_eq!(collected.failed_details(), ["shard 2(actor-2): boom"]);
    }

    #[test]
    fn without_a_success_the_minimum_latency_is_zero() {
        let none = CollectedShards::from_results(vec![]);
        assert_eq!(none.min_latency_ms(), 0);
        let all_failed = CollectedShards::from_results(vec![shard(0, 5, false)]);
        assert_eq!(all_failed.min_latency_ms(), 0);
        assert_eq!(all_failed.max_latency, Duration::from_millis(5));
    }

    #[test]
    fn the_minimum_response_count_is_enforced_with_the_failures_in_the_message() {
        let collected = CollectedShards::from_results(vec![shard(0, 1, true), shard(1, 2, false)]);

        assert!(enforce_min_responses("g", &collected, 0).is_ok());
        assert!(enforce_min_responses("g", &collected, 1).is_ok());
        let message = enforce_min_responses("g", &collected, 2)
            .err()
            .expect("two responses are required, one arrived")
            .to_string();
        assert_eq!(
            message,
            "Scatter-gather failed: only 1 shards responded, minimum required: 2. Failed: [shard 1(actor-1): boom]"
        );
    }
}
