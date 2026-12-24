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

//! Durable competing-consumer queue on SQLite or PostgreSQL, implemented once.
//!
//! The queue contract of [`Channel`] (claims with a visibility timeout, ack, nack, redelivery,
//! dead-lettering, idempotent overwrite) on the node's `channel_messages` table. One
//! implementation serves both databases; [`plexspaces_db::SqlPool`] supplies the few
//! per-database fragments.
//!
//! ## Tenant isolation
//! The table is keyed by `(tenant_id, namespace, channel_name, id)` and every statement is
//! scoped by the first three, so two scopes can send the same message id without colliding.
//!
//! ## Delivery semantics
//! - **Claim**: `receive` is one atomic statement, `WITH picked AS MATERIALIZED (SELECT ... LIMIT
//!   n [FOR UPDATE SKIP LOCKED]) UPDATE ... WHERE id IN (SELECT id FROM picked) RETURNING ...`, that sets `visible_at = now + visibility timeout`
//!   and a fresh `claim_token`. Concurrent consumers (threads, processes, nodes) therefore get
//!   disjoint messages. It only picks rows with no claim (`claim_token = ''`): a row whose
//!   claim merely expired is never re-claimed here, so it can never skip the
//!   `delivery_count + 1` and the retry-budget check of the expiry sweep.
//! - **Expiry**: claims whose `visible_at` passed are released with `delivery_count + 1`, or
//!   dead-lettered/dropped once the retry budget ([`crate::max_retries_from_config`]) is spent.
//!   The three sweep statements run at most once per sweep interval (a tenth of the
//!   visibility timeout, between 100 ms and 5 s) per channel handle, not on every `receive`, so
//!   a polling consumer on an idle queue costs one statement; an expired claim becomes visible
//!   at most one interval after its timeout. `now` is bound from the injected [`Clock`], never
//!   read from the database, so tests advance a fake clock instead of sleeping.
//! - **Dead letters**: a dead-lettered row stays in `channel_messages` with
//!   `dead_lettered = true`, off the live queue. The `<name>:dlq` in the config is nominal:
//!   there is no second queue to receive from, and the Channel API only exposes the dead
//!   count (`get_stats().backend_stats["dead_lettered"]`).
//! - **Settle**: `ack` deletes the row; `nack` requeues (optionally after a delay), dead-letters
//!   (`dead_lettered = true`, kept for inspection) or deletes it. Both require a live claim
//!   (`claim_token <> ''` and `visible_at > now`) and fail with
//!   [`ChannelError::MessageNotFound`] otherwise.
//! - **Ordering**: claims walk `created_at` (strictly increasing per sending channel handle), so
//!   a released message keeps its original position.
//!
//! ## Schema
//! The `channel_messages` table of the unified migrations (sqlite 024 / postgres 025); no
//! per-channel table names.

use crate::observability::{ChannelOperation, ChannelOutcome, ChannelTelemetry};
use crate::repository::{ChannelRepository, ClaimOptions, PendingChannel};
use crate::scope::ChannelScope;
use crate::sql_exec::{execute, message_rows, pair, scalar, text_triples, Arg, MessageRow};
use crate::{
    max_retries_from_config, visibility_timeout_from_config, Channel, ChannelError, ChannelResult,
    Clock, SystemClock,
};
use async_trait::async_trait;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use futures::stream::BoxStream;
use plexspaces_common::RequestContext;
use plexspaces_db::SqlPool;
use plexspaces_proto::channel::v1::{
    channel_config, ChannelConfig, ChannelProvider, ChannelStats, DeliveryGuarantee,
    OrderingGuarantee,
};
use plexspaces_proto::common::v1::{ConflictResolutionPolicy, Message, RetryPolicy};
use prost::Message as _;
use prost_types::Timestamp;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The only table the SQL channel uses.
const TABLE: &str = "channel_messages";
/// Ids per `ack_many` statement; below SQLite's and Postgres's bind-variable limits.
const ACK_CHUNK: usize = 500;

/// Bounds of the expiry sweep interval (a tenth of the visibility timeout): short enough that a
/// one second timeout still redelivers promptly, long enough that a 12 hour timeout does not
/// leave expired claims waiting for 72 minutes.
const MIN_SWEEP_INTERVAL_MS: i64 = 100;
const MAX_SWEEP_INTERVAL_MS: i64 = 5_000;

/// Repository cache size above which idle channels are evicted on the next insertion.
const MAX_CACHED_CHANNELS: usize = 10_000;

/// Every statement of a channel, built once with the pool's placeholder style and fragments.
struct Statements {
    insert: String,
    overwrite: String,
    claim: String,
    release_expired: String,
    dead_letter_expired: String,
    drop_expired: String,
    ack: String,
    /// `ack` without its id condition; `ack_many` appends `AND id IN (...)`.
    ack_many_prefix: String,
    peek_claim: String,
    requeue: String,
    release: String,
    release_claims: String,
    expedite: String,
    dead_letter: String,
    drop: String,
    count: String,
    pending_channels: String,
}

impl Statements {
    fn new(pool: &SqlPool) -> Self {
        let (yes, no) = (pool.bool_lit(true), pool.bool_lit(false));
        let scope = "tenant_id = ? AND namespace = ? AND channel_name = ?";
        let live = format!("{scope} AND dead_lettered = {no}");
        let claimed = format!("{live} AND claim_token <> '' AND visible_at <= ?");
        let held = format!("{live} AND id = ? AND claim_token <> '' AND visible_at > ?");
        let ms_in = pool.ms_in();
        let sql = |statement: String| pool.sql(&statement);
        Self {
            insert: sql(format!(
                "INSERT INTO {TABLE} (tenant_id, namespace, channel_name, id, message, \
                 idempotency_key, created_at) VALUES (?, ?, ?, ?, ?, ?, {ms_in})"
            )),
            overwrite: sql(format!(
                "UPDATE {TABLE} SET message = ? WHERE {live} \
                 AND idempotency_key = ? AND claim_token = ''"
            )),
            // The picked ids are materialized once: PostgreSQL may otherwise re-run a
            // `LIMIT ... FOR UPDATE SKIP LOCKED` subquery per row and claim more than `LIMIT`.
            claim: sql(format!(
                "WITH picked AS MATERIALIZED (SELECT id FROM {TABLE} WHERE {live} \
                 AND claim_token = '' AND visible_at <= ? ORDER BY created_at ASC LIMIT ?{}) \
                 UPDATE {TABLE} SET visible_at = ?, claim_token = ? WHERE {live} \
                 AND id IN (SELECT id FROM picked) \
                 RETURNING id, message, delivery_count, {}",
                pool.skip_locked(),
                pool.ms_out("created_at"),
            )),
            release_expired: sql(format!(
                "UPDATE {TABLE} SET claim_token = '', delivery_count = delivery_count + 1 \
                 WHERE {claimed} AND delivery_count < ?"
            )),
            dead_letter_expired: sql(format!(
                "UPDATE {TABLE} SET claim_token = '', dead_lettered = {yes}, \
                 delivery_count = delivery_count + 1 WHERE {claimed} AND delivery_count >= ?"
            )),
            drop_expired: sql(format!(
                "DELETE FROM {TABLE} WHERE {claimed} AND delivery_count >= ?"
            )),
            ack: sql(format!("DELETE FROM {TABLE} WHERE {held}")),
            ack_many_prefix: format!(
                "DELETE FROM {TABLE} WHERE {live} AND claim_token <> '' AND visible_at > ?"
            ),
            peek_claim: sql(format!(
                "SELECT CAST(delivery_count AS BIGINT), claim_token FROM {TABLE} WHERE {held}"
            )),
            requeue: sql(format!(
                "UPDATE {TABLE} SET claim_token = '', delivery_count = delivery_count + 1, \
                 visible_at = ? WHERE {live} AND id = ? AND claim_token = ?"
            )),
            // Like requeue, but the attempt is not counted: the message was never tried.
            release: sql(format!(
                "UPDATE {TABLE} SET claim_token = '', visible_at = ? WHERE {live} AND id = ? \
                 AND claim_token = ?"
            )),
            // Every claim, whatever its lease: the caller owns the channel and starts after the
            // process that took them died. Rows out of attempts are left to the expiry path.
            release_claims: sql(format!(
                "UPDATE {TABLE} SET claim_token = '', visible_at = 0, \
                 delivery_count = delivery_count + 1 WHERE {live} AND claim_token <> '' \
                 AND delivery_count < ?"
            )),
            // Only unclaimed rows still deferred (`visible_at > now`): a claimed row's visible_at
            // is its lease expiry and must never be rewritten.
            expedite: sql(format!(
                "UPDATE {TABLE} SET visible_at = 0 WHERE {live} AND claim_token = '' \
                 AND visible_at > ?"
            )),
            dead_letter: sql(format!(
                "UPDATE {TABLE} SET claim_token = '', dead_lettered = {yes}, \
                 delivery_count = delivery_count + 1 WHERE {live} AND id = ? AND claim_token = ?"
            )),
            drop: sql(format!(
                "DELETE FROM {TABLE} WHERE {live} AND id = ? AND claim_token = ?"
            )),
            count: sql(format!(
                "SELECT COUNT(*) FROM {TABLE} WHERE {scope} AND dead_lettered = ?"
            )),
            // `visible_at <= now` is true for an unclaimed message whose deferral passed and for a
            // claim whose lease expired; the prefix test is `substr` (exact and case-sensitive on
            // both databases, unlike LIKE). Served by `idx_channel_due`, which leads with
            // `visible_at`, so the scan covers only what is due.
            pending_channels: sql(format!(
                "SELECT DISTINCT tenant_id, namespace, channel_name FROM {TABLE} \
                 WHERE dead_lettered = {no} AND visible_at <= ? AND substr(channel_name, 1, ?) = ? \
                 ORDER BY tenant_id, namespace, channel_name LIMIT ?"
            )),
        }
    }
}

/// What happened to a claim that was nacked.
#[derive(Clone, Copy)]
enum Settlement {
    Requeue,
    Release,
    DeadLetter,
    Drop,
}

/// Durable queue channel on SQLite or PostgreSQL.
///
/// Competing-consumer queue with visibility-timeout claims, ack/nack, delayed redelivery and
/// dead-lettering that survives restarts.
///
/// ## Invariants
/// - Rows are only read or written through the channel's `(tenant, namespace, name)` scope.
/// - `created_at` is strictly increasing per channel handle, so send order is claim order.
/// - A row is claimed by at most one consumer at a time (`claim_token <> ''` and
///   `visible_at > now`).
pub struct SqlChannel {
    config: ChannelConfig,
    scope: ChannelScope,
    pool: SqlPool,
    sql: Statements,
    clock: Arc<dyn Clock>,
    visibility_ms: i64,
    /// Minimum time between two expiry sweeps of this handle.
    sweep_interval_ms: i64,
    /// Clock reading of the last sweep started by this handle; `i64::MIN` before the first, so
    /// the first claim after a restart recovers claims the previous process left behind.
    last_sweep_ms: AtomicI64,
    max_retries: u32,
    telemetry: ChannelTelemetry,
    last_created_ms: AtomicI64,
    closed: AtomicBool,
}

impl SqlChannel {
    /// Opens the SQLite database named by the channel's `SqliteConfig` and creates the channel.
    ///
    /// `database_path` is `:memory:` (or empty), a `file:`/`sqlite:` URL, or a filesystem path
    /// (parent directories are created). The unified migrations are applied.
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: wrong provider, missing `SqliteConfig`, a
    ///   custom `table_name` (the schema is the unified migration's `channel_messages`) or an
    ///   out-of-range `visibility_timeout`
    /// - [`ChannelError::BackendError`]: the database cannot be opened or migrated
    pub async fn open_sqlite(scope: &ChannelScope, config: ChannelConfig) -> ChannelResult<Self> {
        if config.provider() != ChannelProvider::ChannelProviderSqlite {
            return Err(ChannelError::InvalidConfiguration(format!(
                "Invalid backend for SqlChannel::open_sqlite: {:?}",
                config.provider()
            )));
        }
        let Some(channel_config::BackendConfig::Sqlite(sqlite)) = config.backend_config.clone()
        else {
            return Err(ChannelError::InvalidConfiguration(
                "SQLite backend requires SqliteConfig".to_string(),
            ));
        };
        if !matches!(sqlite.table_name.as_str(), "" | TABLE) {
            return Err(ChannelError::InvalidConfiguration(format!(
                "custom table names are not supported; channels use `{TABLE}`"
            )));
        }
        visibility_timeout_from_config(&config)?;
        let options = sqlite_options(&sqlite.database_path).await?;
        let pool = SqlPool::open_sqlite(options)
            .await
            .map_err(|e| ChannelError::BackendError(e.to_string()))?;
        Self::from_pool(scope, pool, config)
    }

    /// Creates a channel over a pool whose schema is already migrated, on the system clock.
    pub(crate) fn from_pool(
        scope: &ChannelScope,
        pool: SqlPool,
        config: ChannelConfig,
    ) -> ChannelResult<Self> {
        scope.validate()?;
        let visibility_ms = visibility_timeout_from_config(&config)?.as_millis() as i64;
        Ok(Self {
            visibility_ms,
            sweep_interval_ms: (visibility_ms / 10)
                .clamp(MIN_SWEEP_INTERVAL_MS, MAX_SWEEP_INTERVAL_MS),
            last_sweep_ms: AtomicI64::new(i64::MIN),
            max_retries: max_retries_from_config(&config),
            telemetry: ChannelTelemetry::new(config.provider(), scope, &config.name),
            sql: Statements::new(&pool),
            scope: scope.clone(),
            config,
            pool,
            clock: Arc::new(SystemClock),
            last_created_ms: AtomicI64::new(0),
            closed: AtomicBool::new(false),
        })
    }

    /// Replaces the time source; tests inject a clock they advance instead of sleeping.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Scope arguments shared by every statement.
    fn scope_args(&self) -> [Arg<'_>; 3] {
        [
            Arg::Str(self.scope.tenant_id()),
            Arg::Str(self.scope.namespace()),
            Arg::Str(&self.config.name),
        ]
    }

    /// Strictly increasing creation time, so messages sent within one millisecond keep order.
    fn next_created_ms(&self) -> i64 {
        let now = self.clock.now_ms();
        let mut previous = self.last_created_ms.load(Ordering::Relaxed);
        loop {
            let next = now.max(previous + 1);
            match self.last_created_ms.compare_exchange(
                previous,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => previous = actual,
            }
        }
    }

    /// Rebuilds the sent message from its stored encoding; only the delivery count is live.
    fn to_message(&self, row: MessageRow) -> ChannelResult<Message> {
        let mut message = Message::decode(row.message.as_slice())
            .map_err(|e| ChannelError::SerializationError(e.to_string()))?;
        message.id = row.id;
        message.channel = self.config.name.clone();
        message.delivery_count = row.delivery_count.max(0) as u32;
        Ok(message)
    }

    /// The stored encoding of `message`, stamped with the send time when it carries none.
    fn encode(&self, message: &Message) -> Vec<u8> {
        let mut stored = message.clone();
        if stored.timestamp.is_none() {
            let ms = self.clock.now_ms();
            stored.timestamp = Some(Timestamp {
                seconds: ms.div_euclid(1000),
                nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
            });
        }
        stored.delivery_count = 0;
        stored.encode_to_vec()
    }

    /// Replaces the queued, unclaimed message that carries the same idempotency key (last
    /// write wins), keeping its queue position. Returns whether a message was updated.
    async fn overwrite_queued(&self, message: &Message, encoded: &[u8]) -> ChannelResult<bool> {
        let [tenant, namespace, name] = self.scope_args();
        let updated = execute(
            &self.pool,
            "OVERWRITE update failed",
            &self.sql.overwrite,
            &[
                Arg::Bytes(encoded),
                tenant,
                namespace,
                name,
                Arg::Str(&message.idempotency_key),
            ],
        )
        .await?;
        Ok(updated > 0)
    }

    async fn insert(&self, message: &Message, encoded: &[u8]) -> ChannelResult<()> {
        let [tenant, namespace, name] = self.scope_args();
        execute(
            &self.pool,
            "Failed to send message",
            &self.sql.insert,
            &[
                tenant,
                namespace,
                name,
                Arg::Str(&message.id),
                Arg::Bytes(encoded),
                Arg::Str(&message.idempotency_key),
                Arg::Int(self.next_created_ms()),
            ],
        )
        .await
        .map(|_| ())
    }

    async fn send_inner(&self, message: &Message) -> ChannelResult<()> {
        let encoded = self.encode(message);
        let overwrite = message.conflict_resolution
            == ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32
            && !message.idempotency_key.is_empty();
        if overwrite && self.overwrite_queued(message, &encoded).await? {
            return Ok(());
        }
        self.insert(message, &encoded).await
    }

    /// Runs one of the expiry statements, which share the arguments `(scope, now, budget)`.
    async fn sweep(&self, what: &str, sql: &str, now: i64) -> ChannelResult<u64> {
        let [tenant, namespace, name] = self.scope_args();
        let budget = Arg::Int(self.max_retries.into());
        execute(
            &self.pool,
            what,
            sql,
            &[tenant, namespace, name, Arg::Int(now), budget],
        )
        .await
    }

    /// Runs the expiry sweep if one is due. Exactly one caller wins each interval (the
    /// compare-exchange), so concurrent receivers on one handle do not sweep in parallel; a
    /// failed sweep gives the slot back so the next claim retries it.
    async fn sweep_if_due(&self, now: i64) -> ChannelResult<()> {
        let last = self.last_sweep_ms.load(Ordering::Acquire);
        let due = last == i64::MIN || now.saturating_sub(last) >= self.sweep_interval_ms;
        if !due
            || self
                .last_sweep_ms
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return Ok(());
        }
        self.release_expired(now).await.inspect_err(|_| {
            self.last_sweep_ms.store(last, Ordering::Release);
        })
    }

    /// Releases the claims whose visibility timeout passed: back to the queue with
    /// `delivery_count + 1` while the retry budget lasts, otherwise dead-lettered or dropped.
    async fn release_expired(&self, now: i64) -> ChannelResult<()> {
        let requeued = self
            .sweep(
                "Failed to release expired claims",
                &self.sql.release_expired,
                now,
            )
            .await?;
        let exhausted = if self.config.dlq_enabled {
            (
                self.sweep(
                    "Failed to dead-letter expired claims",
                    &self.sql.dead_letter_expired,
                    now,
                )
                .await?,
                0,
            )
        } else {
            (
                0,
                self.sweep("Failed to drop expired claims", &self.sql.drop_expired, now)
                    .await?,
            )
        };
        self.telemetry.expired(requeued, exhausted.0, exhausted.1);
        Ok(())
    }

    /// Claims up to `max_messages` visible messages in send order.
    async fn claim(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        let now = self.clock.now_ms();
        self.sweep_if_due(now).await?;
        let token = ulid::Ulid::new().to_string();
        let [tenant, namespace, name] = self.scope_args();
        let mut rows = message_rows(
            &self.pool,
            "Failed to receive messages",
            &self.sql.claim,
            &[
                tenant,
                namespace,
                name,
                Arg::Int(now),
                Arg::Int(max_messages.into()),
                Arg::Int(now + self.visibility_ms),
                Arg::Str(&token),
                tenant,
                namespace,
                name,
            ],
        )
        .await?;
        // RETURNING does not promise the ORDER BY of the subquery.
        rows.sort_by_key(|row| row.created_ms);
        let messages = rows
            .into_iter()
            .map(|row| self.to_message(row))
            .collect::<ChannelResult<Vec<Message>>>()?;
        self.telemetry.received(messages.len());
        self.telemetry
            .redelivered(messages.iter().filter(|m| m.delivery_count > 0).count());
        Ok(messages)
    }

    /// Arguments identifying the live claim of `message_id`: `(scope, id, now)`.
    fn held_args<'a>(&'a self, message_id: &'a str, now: i64) -> [Arg<'a>; 5] {
        let [tenant, namespace, name] = self.scope_args();
        [tenant, namespace, name, Arg::Str(message_id), Arg::Int(now)]
    }

    async fn settle_ack(&self, message_id: &str) -> ChannelResult<()> {
        let args = self.held_args(message_id, self.clock.now_ms());
        match execute(&self.pool, "Failed to ack message", &self.sql.ack, &args).await? {
            0 => Err(ChannelError::MessageNotFound(message_id.to_string())),
            _ => Ok(()),
        }
    }

    /// Deletes the live claims of `message_ids` in statements of at most `ACK_CHUNK` ids.
    async fn settle_ack_many(&self, message_ids: &[String]) -> ChannelResult<()> {
        let now = self.clock.now_ms();
        let mut missing = 0usize;
        for chunk in message_ids.chunks(ACK_CHUNK) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let sql = self.pool.sql(&format!(
                "{} AND id IN ({marks})",
                self.sql.ack_many_prefix
            ));
            let [tenant, namespace, name] = self.scope_args();
            let mut args = vec![tenant, namespace, name, Arg::Int(now)];
            args.extend(chunk.iter().map(|id| Arg::Str(id)));
            let acked = execute(&self.pool, "Failed to ack messages", &sql, &args).await?;
            missing += chunk.len().saturating_sub(acked as usize);
        }
        if missing == 0 {
            Ok(())
        } else {
            Err(ChannelError::MessageNotFound(format!(
                "{missing} of {} messages had no live claim",
                message_ids.len()
            )))
        }
    }

    /// `(deliveries so far, claim token)` of the live claim of `message_id`.
    async fn live_claim(&self, message_id: &str) -> ChannelResult<(u32, String)> {
        let args = self.held_args(message_id, self.clock.now_ms());
        pair(
            &self.pool,
            "Failed to read claim",
            &self.sql.peek_claim,
            &args,
        )
        .await?
        .map(|(delivered, token)| (delivered.max(0) as u32, token))
        .ok_or_else(|| ChannelError::MessageNotFound(message_id.to_string()))
    }

    /// Applies `settlement` to the claim identified by `token`; the token fences against the
    /// claim having changed hands since it was read.
    async fn settle_nack(
        &self,
        message_id: &str,
        token: &str,
        settlement: Settlement,
        delay: Option<Duration>,
    ) -> ChannelResult<()> {
        let [tenant, namespace, name] = self.scope_args();
        let visible_at = delay.map_or(0, |d| self.clock.now_ms() + d.as_millis() as i64);
        let (sql, args): (&str, Vec<Arg<'_>>) = match settlement {
            Settlement::Requeue => (
                &self.sql.requeue,
                vec![
                    Arg::Int(visible_at),
                    tenant,
                    namespace,
                    name,
                    Arg::Str(message_id),
                    Arg::Str(token),
                ],
            ),
            Settlement::Release => (
                &self.sql.release,
                vec![
                    Arg::Int(visible_at),
                    tenant,
                    namespace,
                    name,
                    Arg::Str(message_id),
                    Arg::Str(token),
                ],
            ),
            Settlement::DeadLetter => (
                &self.sql.dead_letter,
                vec![
                    tenant,
                    namespace,
                    name,
                    Arg::Str(message_id),
                    Arg::Str(token),
                ],
            ),
            Settlement::Drop => (
                &self.sql.drop,
                vec![
                    tenant,
                    namespace,
                    name,
                    Arg::Str(message_id),
                    Arg::Str(token),
                ],
            ),
        };
        match execute(&self.pool, "Failed to nack message", sql, &args).await? {
            0 => Err(ChannelError::MessageNotFound(message_id.to_string())),
            _ => Ok(()),
        }
    }

    async fn count(&self, dead_lettered: bool) -> ChannelResult<u64> {
        let [tenant, namespace, name] = self.scope_args();
        let count = scalar(
            &self.pool,
            "Failed to count messages",
            &self.sql.count,
            &[tenant, namespace, name, Arg::Bool(dead_lettered)],
        )
        .await?;
        Ok(count.unwrap_or(0).max(0) as u64)
    }
}

/// Connection options for the `database_path` of a `SqliteConfig`.
async fn sqlite_options(database_path: &str) -> ChannelResult<sqlx::sqlite::SqliteConnectOptions> {
    use sqlx::sqlite::SqliteConnectOptions;
    use std::str::FromStr;
    let invalid =
        |e: sqlx::Error| ChannelError::InvalidConfiguration(format!("invalid SQLite path: {e}"));
    match database_path {
        "" | ":memory:" => SqliteConnectOptions::from_str("sqlite::memory:").map_err(invalid),
        url if url.starts_with("file:") || url.starts_with("sqlite:") => {
            SqliteConnectOptions::from_str(url).map_err(invalid)
        }
        path => {
            if let Some(parent) = std::path::Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    tokio::fs::create_dir_all(parent).await.map_err(|e| {
                        ChannelError::BackendError(format!(
                            "Failed to create database directory: {e}"
                        ))
                    })?;
                }
            }
            Ok(SqliteConnectOptions::new().filename(path))
        }
    }
}

#[async_trait]
impl Channel for SqlChannel {
    async fn send(&self, message: Message) -> ChannelResult<String> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        let start = Instant::now();
        match self.send_inner(&message).await {
            Ok(()) => {
                self.telemetry.sent(ChannelOperation::Send, start);
                Ok(message.id)
            }
            Err(e) => {
                self.telemetry.failed(ChannelOperation::Send);
                Err(e)
            }
        }
    }

    /// Claims up to `max_messages` visible messages; returns immediately, empty when none is
    /// visible (SQL has no push notification, so callers poll).
    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.claim(max_messages)
            .await
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Receive))
    }

    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.receive(max_messages).await
    }

    async fn subscribe(
        &self,
        _consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>> {
        Err(ChannelError::NotSupported(
            "SQL channels have no push delivery; poll with receive".to_string(),
        ))
    }

    /// Enqueues `message`; a queue has no subscribers, so the count is always zero.
    async fn publish(&self, message: Message) -> ChannelResult<u32> {
        self.send(message).await?;
        Ok(0)
    }

    async fn ack(&self, message_id: &str) -> ChannelResult<()> {
        self.settle_ack(message_id)
            .await
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Ack))?;
        self.telemetry.acked(message_id);
        Ok(())
    }

    async fn ack_many(&self, message_ids: &[String]) -> ChannelResult<()> {
        let settled = self.settle_ack_many(message_ids).await;
        match &settled {
            Ok(()) => message_ids.iter().for_each(|id| self.telemetry.acked(id)),
            Err(_) => self.telemetry.failed(ChannelOperation::Ack),
        }
        settled
    }

    async fn release(&self, message_id: &str, delay: Option<Duration>) -> ChannelResult<()> {
        let (_, token) = self
            .live_claim(message_id)
            .await
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Release))?;
        self.settle_nack(message_id, &token, Settlement::Release, delay)
            .await?;
        self.telemetry
            .record(ChannelOperation::Release, ChannelOutcome::Ok);
        Ok(())
    }

    async fn nack(
        &self,
        message_id: &str,
        requeue: bool,
        delay: Option<Duration>,
    ) -> ChannelResult<()> {
        let (delivered, token) = self
            .live_claim(message_id)
            .await
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Nack))?;
        if requeue && delivered < self.max_retries {
            self.settle_nack(message_id, &token, Settlement::Requeue, delay)
                .await?;
            self.telemetry
                .nacked(message_id, ChannelOutcome::Requeued, delivered + 1);
        } else if self.config.dlq_enabled {
            self.settle_nack(message_id, &token, Settlement::DeadLetter, None)
                .await?;
            let reason = if requeue {
                "max_retries_exceeded"
            } else {
                "rejected"
            };
            self.telemetry
                .dead_lettered(message_id, delivered + 1, reason);
        } else {
            self.settle_nack(message_id, &token, Settlement::Drop, None)
                .await?;
            self.telemetry
                .nacked(message_id, ChannelOutcome::Dropped, delivered + 1);
        }
        Ok(())
    }

    async fn release_claims(&self) -> ChannelResult<u64> {
        let [tenant, namespace, name] = self.scope_args();
        execute(
            &self.pool,
            "Failed to release the claims of a dead consumer",
            &self.sql.release_claims,
            &[tenant, namespace, name, Arg::Int(self.max_retries.into())],
        )
        .await
    }

    async fn expedite(&self) -> ChannelResult<u64> {
        let [tenant, namespace, name] = self.scope_args();
        execute(
            &self.pool,
            "Failed to expedite messages",
            &self.sql.expedite,
            &[tenant, namespace, name, Arg::Int(self.clock.now_ms())],
        )
        .await
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        let mut stats = self.telemetry.snapshot(self.count(false).await?);
        stats.backend_stats = HashMap::from([(
            "dead_lettered".to_string(),
            self.count(true).await?.to_string(),
        )]);
        Ok(stats)
    }

    async fn close(&self) -> ChannelResult<()> {
        self.closed.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    fn get_config(&self) -> &ChannelConfig {
        &self.config
    }
}

/// Tenant-isolated cache of SQL channels on the node's shared database pool.
///
/// The actor factory asks for a durable channel by `(RequestContext, name)`; this hands back
/// the same [`SqlChannel`] for repeated requests of the same scope and name.
///
/// One pool serves every tenant on the node. The cache key is `(tenant_id, namespace, name)`
/// and every statement of the channel is scoped the same way.
pub struct SqlChannelRepository {
    pool: SqlPool,
    provider: i32,
    /// One handle per live `(tenant, namespace, name)`. Closed handles are replaced on lookup
    /// and idle ones (only the cache holds them) are evicted once the map passes
    /// [`MAX_CACHED_CHANNELS`] (`max_cached`), so it is bounded by the channels in use plus that cap.
    cache: DashMap<ChannelKey, Arc<dyn Channel>>,
    max_cached: usize,
    /// Time source of every channel this repository hands out and of its sweep.
    clock: Arc<dyn Clock>,
    /// The sweep's statement (built once with the pool's dialect).
    sql: Statements,
}

/// Cache key of a channel: `(tenant_id, namespace, name)`.
type ChannelKey = (String, String, String);

impl SqlChannelRepository {
    /// Creates a repository on the node's SQLite pool, applying the unified migrations.
    pub async fn from_sqlite_pool(pool: sqlx::SqlitePool) -> ChannelResult<Self> {
        let pool = SqlPool::from_sqlite(pool)
            .await
            .map_err(|e| ChannelError::BackendError(e.to_string()))?;
        Ok(Self::new(
            pool,
            ChannelProvider::ChannelProviderSqlite as i32,
        ))
    }

    /// Creates a repository on the node's PostgreSQL pool, applying the unified migrations.
    pub async fn from_postgres_pool(pool: sqlx::PgPool) -> ChannelResult<Self> {
        let pool = SqlPool::from_postgres(pool)
            .await
            .map_err(|e| ChannelError::BackendError(e.to_string()))?;
        Ok(Self::new(
            pool,
            ChannelProvider::ChannelProviderPostgres as i32,
        ))
    }

    fn new(pool: SqlPool, provider: i32) -> Self {
        let sql = Statements::new(&pool);
        Self {
            sql,
            pool,
            provider,
            cache: DashMap::new(),
            max_cached: MAX_CACHED_CHANNELS,
            clock: Arc::new(SystemClock),
        }
    }

    /// Replaces the time source of the channels this repository creates from now on and of its
    /// sweep; tests inject a clock they advance instead of sleeping.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

impl SqlChannelRepository {
    /// The cached channel `name` of `ctx`'s scope, created on first use with `claim` (`None` =
    /// the channel defaults). A cached channel opened with other options is refused, not reused.
    fn open(
        &self,
        ctx: &RequestContext,
        name: &str,
        claim: Option<ClaimOptions>,
    ) -> ChannelResult<Arc<dyn Channel>> {
        let scope = ChannelScope::from_context(ctx)?;
        let key = (
            scope.tenant_id().to_string(),
            scope.namespace().to_string(),
            name.to_string(),
        );
        // A closed handle (a mailbox shutting down closes the shared channel) must not be handed
        // to the next owner of the same durable channel: it would fail every send.
        if let Some(cached) = self.cache.get(&key).filter(|c| !c.is_closed()) {
            check_claim(cached.as_ref(), name, claim)?;
            return Ok(cached.clone());
        }
        if self.cache.len() >= self.max_cached {
            // `strong_count == 1`: nobody but the cache uses the handle, so dropping it cannot
            // split the per-handle send ordering between two live handles. The data lives in
            // the database; a later lookup simply recreates the handle.
            self.cache
                .retain(|_, c| Arc::strong_count(c) > 1 && !c.is_closed());
        }
        // Repository channels back persistent actor mailboxes. Without dead-lettering a message
        // that keeps failing is silently dropped once its retry budget is spent; with it the
        // message is kept (flagged, off the live queue) for inspection. `<name>:dlq` matches the
        // name the mailbox gives channels it creates itself.
        let keep_dead_letters = claim.map_or(true, |c| c.keep_dead_letters);
        let config = ChannelConfig {
            name: name.to_string(),
            visibility_timeout: claim.map(|c| prost_types::Duration {
                seconds: c.lease.as_secs() as i64,
                nanos: c.lease.subsec_nanos() as i32,
            }),
            retry_policy: claim.map(|c| RetryPolicy {
                max_attempts: c.max_deliveries,
                ..Default::default()
            }),
            provider: self.provider,
            delivery: DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce as i32,
            ordering: OrderingGuarantee::OrderingGuaranteeFifo as i32,
            dlq_enabled: keep_dead_letters,
            dead_letter_queue: if keep_dead_letters {
                format!("{name}:dlq")
            } else {
                String::new()
            },
            ..Default::default()
        };
        let channel: Arc<dyn Channel> = Arc::new(
            SqlChannel::from_pool(&scope, self.pool.clone(), config)?
                .with_clock(self.clock.clone()),
        );
        match self.cache.entry(key) {
            Entry::Occupied(mut slot) if slot.get().is_closed() => {
                slot.insert(channel.clone());
                Ok(channel)
            }
            // A concurrent first open won the race: it must have used the same options.
            Entry::Occupied(slot) => {
                check_claim(slot.get().as_ref(), name, claim)?;
                Ok(slot.get().clone())
            }
            Entry::Vacant(slot) => Ok(slot.insert(channel).clone()),
        }
    }
}

/// Refuses a handle that was opened with claim options other than `claim` (`None` accepts any).
fn check_claim(
    channel: &dyn Channel,
    name: &str,
    claim: Option<ClaimOptions>,
) -> ChannelResult<()> {
    let Some(claim) = claim else { return Ok(()) };
    let config = channel.get_config();
    if visibility_timeout_from_config(&config)? != claim.lease
        || max_retries_from_config(&config) != claim.max_deliveries
        || config.dlq_enabled != claim.keep_dead_letters
    {
        return Err(ChannelError::InvalidConfiguration(format!(
            "channel {name} is already open with other claim options"
        )));
    }
    Ok(())
}

#[async_trait]
impl ChannelRepository for SqlChannelRepository {
    async fn get_or_create(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> ChannelResult<Arc<dyn Channel>> {
        self.open(ctx, name, None)
    }

    async fn get_or_create_with_claim(
        &self,
        ctx: &RequestContext,
        name: &str,
        options: ClaimOptions,
    ) -> ChannelResult<Arc<dyn Channel>> {
        self.open(ctx, name, Some(options))
    }
    async fn pending_channels(
        &self,
        prefix: &str,
        limit: u32,
    ) -> ChannelResult<Vec<PendingChannel>> {
        // `substr` counts characters on both databases, so the length is in characters.
        let prefix_chars = prefix.chars().count() as i64;
        let rows = text_triples(
            &self.pool,
            "Failed to list pending channels",
            &self.sql.pending_channels,
            &[
                Arg::Int(self.clock.now_ms()),
                Arg::Int(prefix_chars),
                Arg::Str(prefix),
                Arg::Int(i64::from(limit)),
            ],
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|(tenant_id, namespace, channel_name)| PendingChannel {
                tenant_id,
                namespace,
                channel_name,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::conformance::{self, Fixture, Options};
    use plexspaces_common::RequestContextExt;
    use plexspaces_proto::channel::v1::SqliteConfig;
    use prost_types::Duration as ProtoDuration;

    fn scope() -> ChannelScope {
        ChannelScope::new("tenant", "ns")
    }

    fn config(provider: ChannelProvider, name: &str, options: &Options) -> ChannelConfig {
        ChannelConfig {
            name: name.to_string(),
            provider: provider as i32,
            dlq_enabled: options.dead_letter_queue.is_some(),
            dead_letter_queue: options.dead_letter_queue.clone().unwrap_or_default(),
            retry_policy: options.max_retries.map(|max_attempts| RetryPolicy {
                max_attempts,
                ..Default::default()
            }),
            visibility_timeout: options.visibility_timeout.map(|t| ProtoDuration {
                seconds: t.as_secs() as i64,
                nanos: 0,
            }),
            ..Default::default()
        }
    }

    fn message(id: &str, payload: &str) -> Message {
        Message {
            id: id.to_string(),
            payload: payload.as_bytes().to_vec(),
            ..Default::default()
        }
    }

    struct SqlFixture {
        pool: SqlPool,
        provider: ChannelProvider,
        clock: Arc<ManualClock>,
    }

    impl SqlFixture {
        fn new(pool: SqlPool, provider: ChannelProvider) -> Self {
            Self {
                pool,
                provider,
                clock: Arc::new(ManualClock::new()),
            }
        }
    }

    #[async_trait]
    impl Fixture for SqlFixture {
        fn provider(&self) -> ChannelProvider {
            self.provider.clone()
        }

        async fn open(
            &self,
            scope: &ChannelScope,
            name: &str,
            options: &Options,
        ) -> Arc<dyn Channel> {
            let config = config(self.provider.clone(), name, options);
            let channel = SqlChannel::from_pool(scope, self.pool.clone(), config).unwrap();
            Arc::new(channel.with_clock(self.clock.clone()))
        }

        async fn dead_lettered(
            &self,
            _scope: &ChannelScope,
            _name: &str,
            channel: &dyn Channel,
        ) -> usize {
            let stats = channel.get_stats().await.unwrap();
            stats.backend_stats["dead_lettered"].parse().unwrap()
        }

        async fn advance(&self, by: Duration) -> bool {
            self.clock.advance(by);
            true
        }

        fn supports_overwrite(&self) -> bool {
            true
        }
    }

    async fn memory_pool() -> SqlPool {
        SqlPool::open_sqlite_url("sqlite::memory:").await.unwrap()
    }

    /// A channel and the clock it runs on.
    async fn sqlite_channel(name: &str, options: &Options) -> (SqlChannel, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new());
        let config = config(ChannelProvider::ChannelProviderSqlite, name, options);
        let channel = SqlChannel::from_pool(&scope(), memory_pool().await, config)
            .unwrap()
            .with_clock(clock.clone());
        (channel, clock)
    }

    /// A consumer that died holding claims leaves them leased; its successor takes them all back
    /// at once, in send order, with the attempt counted.
    #[tokio::test]
    async fn release_claims_gives_back_a_dead_consumers_claims_in_order() {
        let pool = memory_pool().await;
        let name = "dead-consumer";
        let config = config(ChannelProvider::ChannelProviderSqlite, name, &Options::default());
        let dead = SqlChannel::from_pool(&scope(), pool.clone(), config.clone()).unwrap();
        for payload in ["m1", "m2", "m3"] {
            dead.send(message(payload, payload)).await.unwrap();
        }
        assert_eq!(dead.receive(3).await.unwrap().len(), 3, "all three are claimed");
        drop(dead);

        let successor = SqlChannel::from_pool(&scope(), pool, config).unwrap();
        assert!(successor.try_receive(3).await.unwrap().is_empty(), "the leases hold");
        assert_eq!(successor.release_claims().await.unwrap(), 3);
        let again = successor.try_receive(3).await.unwrap();
        let order: Vec<_> = again.iter().map(|m| m.delivery_count).collect();
        assert_eq!(again.len(), 3);
        assert_eq!(order, [1, 1, 1], "the dead consumer's attempt is counted");
        assert_eq!(successor.release_claims().await.unwrap(), 3, "claimed again, given back again");
    }

    #[tokio::test]
    async fn sqlite_conforms_to_the_channel_contract() {
        let fixture = SqlFixture::new(memory_pool().await, ChannelProvider::ChannelProviderSqlite);
        conformance::run_all(&fixture).await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn postgres_conforms_to_the_channel_contract() {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set for this test");
        let pg = sqlx::PgPool::connect(&url).await.unwrap();
        let fixture = SqlFixture::new(
            SqlPool::from_postgres(pg).await.unwrap(),
            ChannelProvider::ChannelProviderPostgres,
        );
        conformance::run_all(&fixture).await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn postgres_competing_consumers_on_separate_pools_never_share_a_message() {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set for this test");
        let name = format!("race-{}", ulid::Ulid::new());
        let mut consumers = Vec::new();
        for _ in 0..4 {
            let pool = SqlPool::from_postgres(sqlx::PgPool::connect(&url).await.unwrap())
                .await
                .unwrap();
            let config = config(
                ChannelProvider::ChannelProviderPostgres,
                &name,
                &Options::default(),
            );
            consumers.push(Arc::new(
                SqlChannel::from_pool(&scope(), pool, config).unwrap(),
            ));
        }
        for i in 0..40 {
            consumers[0]
                .send(message(&format!("m{i}"), "x"))
                .await
                .unwrap();
        }
        let handles: Vec<_> = consumers
            .iter()
            .map(|c| {
                let c = c.clone();
                tokio::spawn(async move {
                    let mut got = Vec::new();
                    loop {
                        let batch = c.try_receive(3).await.unwrap();
                        if batch.is_empty() {
                            return got;
                        }
                        got.extend(batch.into_iter().map(|m| m.id));
                    }
                })
            })
            .collect();
        let mut all = Vec::new();
        for handle in handles {
            all.extend(handle.await.unwrap());
        }
        all.sort();
        let mut expected: Vec<_> = (0..40).map(|i| format!("m{i}")).collect();
        expected.sort();
        assert_eq!(
            all, expected,
            "every message claimed exactly once across four pools"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn postgres_repository_isolates_tenants() {
        let url = std::env::var("PLEXSPACES_TEST_POSTGRES_URL")
            .expect("PLEXSPACES_TEST_POSTGRES_URL must be set for this test");
        let repo =
            SqlChannelRepository::from_postgres_pool(sqlx::PgPool::connect(&url).await.unwrap())
                .await
                .unwrap();
        let name = format!("inbox-{}", ulid::Ulid::new());
        let a = repo.get_or_create(&ctx("t-a", "ns"), &name).await.unwrap();
        let b = repo.get_or_create(&ctx("t-b", "ns"), &name).await.unwrap();
        a.send(message("m", "from a")).await.unwrap();
        assert!(b.receive(10).await.unwrap().is_empty());
        assert_eq!(a.receive(10).await.unwrap()[0].payload, b"from a");
    }

    fn sqlite_config(path: &str, table_name: &str) -> ChannelConfig {
        ChannelConfig {
            name: "q".to_string(),
            provider: ChannelProvider::ChannelProviderSqlite as i32,
            backend_config: Some(channel_config::BackendConfig::Sqlite(SqliteConfig {
                database_path: path.to_string(),
                table_name: table_name.to_string(),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn open_sqlite_validates_its_configuration() {
        let wrong_provider = ChannelConfig {
            provider: ChannelProvider::ChannelProviderRedis as i32,
            ..sqlite_config(":memory:", "")
        };
        let no_backend = ChannelConfig {
            backend_config: None,
            ..sqlite_config(":memory:", "")
        };
        let bad_timeout = ChannelConfig {
            visibility_timeout: Some(ProtoDuration {
                seconds: 90_000,
                nanos: 0,
            }),
            ..sqlite_config(":memory:", "")
        };
        for bad in [
            wrong_provider,
            no_backend,
            bad_timeout,
            sqlite_config(":memory:", "custom_table"),
        ] {
            let err = SqlChannel::open_sqlite(&scope(), bad).await.err().unwrap();
            assert!(
                matches!(err, ChannelError::InvalidConfiguration(_)),
                "{err:?}"
            );
        }
        SqlChannel::open_sqlite(&scope(), sqlite_config("", "channel_messages"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn file_database_keeps_messages_and_retry_counts_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("channel.db");
        let path = path.to_str().unwrap();

        let first = SqlChannel::open_sqlite(&scope(), sqlite_config(path, ""))
            .await
            .unwrap();
        first.send(message("m1", "kept")).await.unwrap();
        let delivered = first.receive(1).await.unwrap();
        first.nack(&delivered[0].id, true, None).await.unwrap();
        drop(first);

        let reopened = SqlChannel::open_sqlite(&scope(), sqlite_config(path, ""))
            .await
            .unwrap();
        let recovered = reopened.receive(10).await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            (recovered[0].id.as_str(), recovered[0].delivery_count),
            ("m1", 1)
        );
        assert_eq!(recovered[0].payload, b"kept");
    }

    #[tokio::test]
    async fn a_claim_survives_a_restart_and_expires_on_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("channel.db");
        let path = path.to_str().unwrap();
        let clock = Arc::new(ManualClock::new());
        let open = || async {
            SqlChannel::open_sqlite(&scope(), sqlite_config(path, ""))
                .await
                .unwrap()
                .with_clock(clock.clone())
        };
        let first = open().await;
        first.send(message("m1", "x")).await.unwrap();
        assert_eq!(first.receive(1).await.unwrap().len(), 1);
        drop(first);

        let restarted = open().await;
        assert!(
            restarted.receive(1).await.unwrap().is_empty(),
            "the crashed consumer's claim holds"
        );
        clock.advance(Duration::from_secs(31));
        let again = restarted.receive(1).await.unwrap();
        assert_eq!((again[0].id.as_str(), again[0].delivery_count), ("m1", 1));
    }

    #[tokio::test]
    async fn ack_and_nack_without_a_live_claim_are_not_found() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        channel.send(message("m1", "x")).await.unwrap();
        for result in [
            channel.ack("m1").await,
            channel.nack("m1", true, None).await,
        ] {
            assert!(
                matches!(result, Err(ChannelError::MessageNotFound(_))),
                "never claimed: {result:?}"
            );
        }
        channel.receive(1).await.unwrap();
        channel.ack("m1").await.unwrap();
        for result in [
            channel.ack("m1").await,
            channel.ack("ghost").await,
            channel.nack("m1", true, None).await,
            channel.nack("ghost", false, None).await,
        ] {
            assert!(
                matches!(result, Err(ChannelError::MessageNotFound(_))),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    async fn ack_many_deletes_every_live_claim_across_chunks() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        let n = ACK_CHUNK * 2 + 7;
        for i in 0..n {
            channel.send(message(&format!("m{i}"), "x")).await.unwrap();
        }
        let ids: Vec<String> = channel
            .receive(n as u32)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids.len(), n);

        channel.ack_many(&ids).await.unwrap();

        assert!(channel.try_receive(1).await.unwrap().is_empty());
        assert!(matches!(
            channel.ack(&ids[0]).await,
            Err(ChannelError::MessageNotFound(_))
        ));
    }

    #[tokio::test]
    async fn ack_many_acks_the_live_ids_and_reports_the_one_without_a_claim() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        channel.send(message("m1", "x")).await.unwrap();
        channel.receive(1).await.unwrap();

        let result = channel.ack_many(&["m1".to_string(), "ghost".to_string()]).await;

        assert!(matches!(result, Err(ChannelError::MessageNotFound(_))), "{result:?}");
        assert!(matches!(
            channel.ack("m1").await,
            Err(ChannelError::MessageNotFound(_))
        ), "m1 was acked by the batch");
    }

    #[tokio::test]
    async fn delivery_count_grows_with_each_requeue() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        channel.send(message("m1", "x")).await.unwrap();
        for expected in 0..3 {
            let delivered = channel.receive(1).await.unwrap();
            assert_eq!(delivered[0].delivery_count, expected);
            channel.nack("m1", true, None).await.unwrap();
        }
        assert_eq!(channel.receive(1).await.unwrap()[0].delivery_count, 3);
    }

    #[tokio::test]
    async fn nack_without_dead_lettering_drops_the_message() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        channel.send(message("m1", "x")).await.unwrap();
        channel.receive(1).await.unwrap();
        channel.nack("m1", false, None).await.unwrap();
        assert!(channel.receive(1).await.unwrap().is_empty());
        let stats = channel.get_stats().await.unwrap();
        assert_eq!((stats.messages_pending, stats.messages_failed), (0, 1));
        assert_eq!(stats.backend_stats["dead_lettered"], "0");
    }

    #[tokio::test]
    async fn expired_claims_out_of_budget_are_dropped_without_a_dlq() {
        let options = Options {
            max_retries: Some(1),
            ..Options::default()
        };
        let (channel, clock) = sqlite_channel("q", &options).await;
        channel.send(message("m1", "x")).await.unwrap();
        for _ in 0..2 {
            assert_eq!(channel.receive(1).await.unwrap().len(), 1);
            clock.advance(Duration::from_secs(31));
        }
        assert!(channel.receive(1).await.unwrap().is_empty());
        let stats = channel.get_stats().await.unwrap();
        assert_eq!(
            (
                stats.messages_pending,
                stats.backend_stats["dead_lettered"].as_str()
            ),
            (0, "0")
        );
        assert_eq!(stats.messages_failed, 2, "two expiries were counted");
    }

    #[tokio::test]
    async fn dead_lettered_messages_are_not_pending() {
        let options = Options {
            dead_letter_queue: Some("dlq".to_string()),
            ..Options::default()
        };
        let (channel, _) = sqlite_channel("q", &options).await;
        channel.send(message("m1", "x")).await.unwrap();
        channel.receive(1).await.unwrap();
        channel.nack("m1", false, None).await.unwrap();
        let stats = channel.get_stats().await.unwrap();
        assert_eq!(stats.messages_pending, 0);
        assert_eq!(stats.backend_stats["dead_lettered"], "1");
    }

    #[tokio::test]
    async fn zero_delay_requeues_immediately() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        channel.send(message("m1", "x")).await.unwrap();
        channel.receive(1).await.unwrap();
        channel
            .nack("m1", true, Some(Duration::ZERO))
            .await
            .unwrap();
        assert_eq!(channel.receive(1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn overwrite_keeps_the_original_id_and_queue_position_but_skips_claimed_messages() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        let overwrite = |id: &str, payload: &str| Message {
            idempotency_key: "key".to_string(),
            conflict_resolution: ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32,
            ..message(id, payload)
        };
        channel.send(overwrite("first", "old")).await.unwrap();
        channel.send(message("other", "o")).await.unwrap();
        channel.send(overwrite("second", "new")).await.unwrap();
        let queued = channel.receive(1).await.unwrap();
        assert_eq!(
            (queued[0].id.as_str(), queued[0].payload.clone()),
            ("first", b"new".to_vec())
        );
        channel.send(overwrite("third", "newest")).await.unwrap();
        let rest: Vec<_> = channel
            .receive(10)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            rest,
            ["other", "third"],
            "a claimed message is never overwritten"
        );
    }

    #[tokio::test]
    async fn keep_original_policy_queues_duplicates() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        for id in ["a", "b"] {
            let mut m = message(id, "x");
            m.idempotency_key = "same".to_string();
            channel.send(m).await.unwrap();
        }
        assert_eq!(channel.receive(10).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn publish_enqueues_and_reports_no_subscribers() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        assert_eq!(channel.publish(message("m1", "x")).await.unwrap(), 0);
        assert_eq!(channel.receive(1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sending_a_duplicate_id_in_one_channel_fails_but_not_across_channels() {
        let pool = memory_pool().await;
        let handle = |name: &str| {
            let config = config(
                ChannelProvider::ChannelProviderSqlite,
                name,
                &Options::default(),
            );
            SqlChannel::from_pool(&scope(), pool.clone(), config).unwrap()
        };
        let (a, b) = (handle("a"), handle("b"));
        a.send(message("m1", "x")).await.unwrap();
        b.send(message("m1", "x")).await.unwrap();
        assert!(matches!(
            a.send(message("m1", "y")).await,
            Err(ChannelError::BackendError(_))
        ));
        assert_eq!(a.get_stats().await.unwrap().messages_failed, 1);
    }

    #[tokio::test]
    async fn closed_channel_still_drains_what_it_holds() {
        let (channel, _) = sqlite_channel("q", &Options::default()).await;
        channel.send(message("m1", "held")).await.unwrap();
        channel.close().await.unwrap();
        assert!(matches!(
            channel.send(message("m2", "late")).await,
            Err(ChannelError::ChannelClosed(_))
        ));
        assert_eq!(channel.receive(10).await.unwrap()[0].payload, b"held");
        assert!(channel.receive(0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn repeated_restarts_resume_from_the_next_unacked_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("channel.db");
        let path = path.to_str().unwrap();
        let first = SqlChannel::open_sqlite(&scope(), sqlite_config(path, ""))
            .await
            .unwrap();
        for id in ["m1", "m2", "m3"] {
            first.send(message(id, id)).await.unwrap();
        }
        drop(first);
        for expected in ["m1", "m2", "m3"] {
            let restarted = SqlChannel::open_sqlite(&scope(), sqlite_config(path, ""))
                .await
                .unwrap();
            let next = restarted.receive(1).await.unwrap();
            assert_eq!(next[0].id, expected);
            restarted.ack(&next[0].id).await.unwrap();
        }
    }

    async fn repository() -> SqlChannelRepository {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        SqlChannelRepository::from_sqlite_pool(pool).await.unwrap()
    }

    fn pending(tenant: &str, namespace: &str, name: &str) -> PendingChannel {
        PendingChannel {
            tenant_id: tenant.to_string(),
            namespace: namespace.to_string(),
            channel_name: name.to_string(),
        }
    }

    #[tokio::test]
    async fn claim_options_set_the_lease_and_budget_and_a_name_keeps_one_set() {
        let repo = repository().await;
        let options = ClaimOptions {
            lease: std::time::Duration::from_secs(90),
            max_deliveries: 12,
            keep_dead_letters: true,
        };
        let leased = repo
            .get_or_create_with_claim(&ctx("t", "ns"), "tasks/q", options)
            .await
            .unwrap();
        assert_eq!(
            leased
                .get_config()
                .visibility_timeout
                .as_ref()
                .unwrap()
                .seconds,
            90
        );
        assert_eq!(max_retries_from_config(&leased.get_config()), 12);
        repo.get_or_create_with_claim(&ctx("t", "ns"), "tasks/q", options)
            .await
            .unwrap();
        let other = ClaimOptions {
            max_deliveries: 5,
            ..options
        };
        assert!(matches!(
            repo.get_or_create_with_claim(&ctx("t", "ns"), "tasks/q", other)
                .await,
            Err(ChannelError::InvalidConfiguration(_))
        ));
        let dropping = ClaimOptions {
            keep_dead_letters: false,
            ..options
        };
        assert!(matches!(
            repo.get_or_create_with_claim(&ctx("t", "ns"), "tasks/q", dropping)
                .await,
            Err(ChannelError::InvalidConfiguration(_))
        ));
        let dropped = repo
            .get_or_create_with_claim(&ctx("t", "ns"), "tasks/d", dropping)
            .await
            .unwrap();
        assert!(!dropped.get_config().dlq_enabled);
        assert!(dropped.get_config().dead_letter_queue.is_empty());
        let plain = repo.get_or_create(&ctx("t", "ns"), "other").await.unwrap();
        assert!(
            plain.get_config().visibility_timeout.is_none(),
            "default lease"
        );
        assert!(
            plain.get_config().dlq_enabled,
            "mailbox channels keep dead letters"
        );
    }

    #[tokio::test]
    async fn the_sweep_lists_due_channels_of_every_tenant_by_exact_prefix() {
        let clock = Arc::new(ManualClock::new());
        let repo = repository().await.with_clock(clock.clone());
        for (tenant, name) in [
            ("b", "outbox/n2"),
            ("a", "outbox/n1"),
            ("a", "OUTBOX/shout"),
            ("a", "other/x"),
        ] {
            let channel = repo.get_or_create(&ctx(tenant, "ns"), name).await.unwrap();
            channel.send(message("m1", "x")).await.unwrap();
        }
        let found = repo.pending_channels("outbox/", 10).await.unwrap();
        assert_eq!(
            found,
            [
                pending("a", "ns", "outbox/n1"),
                pending("b", "ns", "outbox/n2")
            ],
            "both tenants, ordered, case-sensitive prefix (no OUTBOX/, no other/)"
        );
        assert_eq!(
            repo.pending_channels("outbox/", 1).await.unwrap().len(),
            1,
            "bounded by the limit"
        );
    }

    #[tokio::test]
    async fn the_sweep_skips_deferred_leased_and_dead_lettered_messages_and_sees_expired_leases() {
        let clock = Arc::new(ManualClock::new());
        let repo = repository().await.with_clock(clock.clone());
        let deferred = repo
            .get_or_create(&ctx("t", "ns"), "outbox/deferred")
            .await
            .unwrap();
        deferred.send(message("d1", "x")).await.unwrap();
        deferred.receive(1).await.unwrap();
        deferred
            .nack("d1", true, Some(Duration::from_secs(600)))
            .await
            .unwrap();
        let leased = repo
            .get_or_create(&ctx("t", "ns"), "outbox/leased")
            .await
            .unwrap();
        leased.send(message("l1", "x")).await.unwrap();
        leased.receive(1).await.unwrap();
        let dead = repo
            .get_or_create(&ctx("t", "ns"), "outbox/dead")
            .await
            .unwrap();
        dead.send(message("x1", "x")).await.unwrap();
        dead.receive(1).await.unwrap();
        dead.nack("x1", false, None).await.unwrap();

        assert!(repo
            .pending_channels("outbox/", 10)
            .await
            .unwrap()
            .is_empty());

        clock.advance(Duration::from_secs(31)); // the lease (30 s) of l1 lapses; d1 stays deferred
        assert_eq!(
            repo.pending_channels("outbox/", 10).await.unwrap(),
            [pending("t", "ns", "outbox/leased")],
            "an expired claim is work; a deferral that has not passed is not"
        );
        clock.advance(Duration::from_secs(600));
        assert_eq!(
            repo.pending_channels("outbox/", 10).await.unwrap().len(),
            2,
            "d1's deferral passed"
        );
    }

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    #[tokio::test]
    async fn repository_caches_per_tenant_namespace_and_name() {
        let repo = repository().await;
        let a = repo.get_or_create(&ctx("t1", "ns"), "q").await.unwrap();
        let again = repo.get_or_create(&ctx("t1", "ns"), "q").await.unwrap();
        assert!(Arc::ptr_eq(&a, &again));
        for other in [ctx("t2", "ns"), ctx("t1", "other")] {
            assert!(!Arc::ptr_eq(
                &a,
                &repo.get_or_create(&other, "q").await.unwrap()
            ));
        }
        assert!(!Arc::ptr_eq(
            &a,
            &repo.get_or_create(&ctx("t1", "ns"), "q2").await.unwrap()
        ));
    }

    #[tokio::test]
    async fn repository_channels_share_the_pool_but_not_the_data() {
        let repo = repository().await;
        let a = repo
            .get_or_create(&ctx("t-a", "ns"), "inbox")
            .await
            .unwrap();
        let b = repo
            .get_or_create(&ctx("t-b", "ns"), "inbox")
            .await
            .unwrap();
        a.send(message("m", "from a")).await.unwrap();
        b.send(message("m", "from b")).await.unwrap();
        assert_eq!(a.receive(10).await.unwrap()[0].payload, b"from a");
        assert_eq!(b.receive(10).await.unwrap()[0].payload, b"from b");
    }

    #[tokio::test]
    async fn repository_replaces_a_closed_channel_instead_of_handing_it_out() {
        let repo = repository().await;
        let first = repo
            .get_or_create(&ctx("t", "ns"), "mailbox")
            .await
            .unwrap();
        first.send(message("m1", "kept")).await.unwrap();
        // A mailbox graceful shutdown closes the shared channel; the respawned actor must get a
        // working one over the same durable rows.
        first.close().await.unwrap();
        let second = repo
            .get_or_create(&ctx("t", "ns"), "mailbox")
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!second.is_closed());
        second.send(message("m2", "after")).await.unwrap();
        let ids: Vec<_> = second
            .receive(10)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["m1", "m2"]);
        assert!(Arc::ptr_eq(
            &second,
            &repo
                .get_or_create(&ctx("t", "ns"), "mailbox")
                .await
                .unwrap()
        ));
        assert_eq!(repo.cache.len(), 1);
    }

    #[tokio::test]
    async fn repository_evicts_only_idle_or_closed_channels_past_its_cap() {
        let mut repo = repository().await;
        repo.max_cached = 3;
        let held = repo.get_or_create(&ctx("t", "ns"), "held").await.unwrap();
        let closed = repo.get_or_create(&ctx("t", "ns"), "closed").await.unwrap();
        closed.close().await.unwrap();
        drop(closed);
        repo.get_or_create(&ctx("t", "ns"), "idle").await.unwrap();
        assert_eq!(repo.cache.len(), 3);
        repo.get_or_create(&ctx("t", "ns"), "fresh").await.unwrap();
        // `held` is in use and `fresh` is new: the closed and idle handles were dropped.
        assert_eq!(repo.cache.len(), 2);
        assert!(Arc::ptr_eq(
            &held,
            &repo.get_or_create(&ctx("t", "ns"), "held").await.unwrap()
        ));

        // Everything in use: the map grows past the cap rather than splitting a live handle.
        let live: Vec<_> = {
            let mut live = Vec::new();
            for name in ["a", "b", "c", "d"] {
                live.push(repo.get_or_create(&ctx("t", "ns"), name).await.unwrap());
            }
            live
        };
        assert!(repo.cache.len() >= live.len());
    }

    #[tokio::test]
    async fn an_empty_tenant_cannot_own_a_channel() {
        let repo = repository().await;
        let err = repo.get_or_create(&ctx("", "ns"), "q").await.err().unwrap();
        assert!(matches!(err, ChannelError::InvalidConfiguration(_)));
        let config = config(
            ChannelProvider::ChannelProviderSqlite,
            "q",
            &Options::default(),
        );
        let direct =
            SqlChannel::from_pool(&ChannelScope::new("", "ns"), memory_pool().await, config);
        assert!(matches!(
            direct.err(),
            Some(ChannelError::InvalidConfiguration(_))
        ));
    }

    #[tokio::test]
    async fn an_expired_claim_is_never_reclaimed_without_the_sweep_counting_the_redelivery() {
        let options = Options {
            visibility_timeout: Some(Duration::from_secs(1)),
            ..Options::default()
        };
        let clock = Arc::new(ManualClock::new());
        let pool = memory_pool().await;
        let handle = || {
            let config = config(ChannelProvider::ChannelProviderSqlite, "q", &options);
            SqlChannel::from_pool(&scope(), pool.clone(), config)
                .unwrap()
                .with_clock(clock.clone())
        };
        let (a, b) = (handle(), handle());
        a.send(message("m", "x")).await.unwrap();
        assert_eq!(b.receive(1).await.unwrap().len(), 1);

        // `a` sweeps (nothing is due yet) just before `b`'s claim expires, so its next sweep is
        // not due when the expiry passes: it must wait for the sweep, not re-claim the row raw.
        clock.advance(Duration::from_millis(960));
        assert!(a.receive(1).await.unwrap().is_empty());
        clock.advance(Duration::from_millis(50));
        assert!(
            a.receive(1).await.unwrap().is_empty(),
            "expired but not yet released"
        );

        clock.advance(Duration::from_millis(100));
        let again = a.receive(1).await.unwrap();
        assert_eq!((again[0].id.as_str(), again[0].delivery_count), ("m", 1));
    }

    #[tokio::test]
    async fn the_expiry_sweep_interval_follows_the_visibility_timeout_within_bounds() {
        let interval = |visibility: Option<Duration>| {
            let options = Options {
                visibility_timeout: visibility,
                ..Options::default()
            };
            let config = config(ChannelProvider::ChannelProviderSqlite, "q", &options);
            let pool = SqlPool::Sqlite(sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap());
            SqlChannel::from_pool(&scope(), pool, config)
                .unwrap()
                .sweep_interval_ms
        };
        assert_eq!(interval(Some(Duration::from_secs(1))), 100);
        assert_eq!(interval(Some(Duration::from_secs(30))), 3_000);
        assert_eq!(interval(None), 3_000);
        assert_eq!(interval(Some(Duration::from_secs(12 * 3600))), 5_000);
    }

    #[tokio::test]
    async fn repository_reports_the_provider_of_its_pool() {
        let repo = repository().await;
        let channel = repo.get_or_create(&ctx("t", "ns"), "q").await.unwrap();
        assert_eq!(
            channel.get_config().provider(),
            ChannelProvider::ChannelProviderSqlite
        );
    }

    #[tokio::test]
    async fn repository_channels_dead_letter_instead_of_dropping() {
        let repo = repository().await;
        let channel = repo
            .get_or_create(&ctx("t", "ns"), "mailbox")
            .await
            .unwrap();
        assert!(channel.get_config().dlq_enabled);
        assert_eq!(channel.get_config().dead_letter_queue, "mailbox:dlq");

        channel.send(message("poison", "x")).await.unwrap();
        channel.receive(1).await.unwrap();
        channel.nack("poison", false, None).await.unwrap();

        let stats = channel.get_stats().await.unwrap();
        assert_eq!(stats.messages_pending, 0);
        assert_eq!(
            stats.backend_stats["dead_lettered"], "1",
            "kept, not dropped"
        );
    }
}
