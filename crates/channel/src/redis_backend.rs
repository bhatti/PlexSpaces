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

//! Redis backend: a competing-consumer queue with leases on sorted sets and Lua scripts
//!
//! A distributed, durable queue implementing the claim/ack/nack/visibility-timeout contract of
//! [`Channel`] on Redis, plus real pub/sub (`publish` / `subscribe`) on a separate Redis
//! channel.
//!
//! ## Data model
//! Every key is derived from the scope and channel name inside one hash tag (so a Redis
//! Cluster keeps them on one shard): `{channel:{tenant}:{namespace}:{name}}:<suffix>`, each
//! segment percent-encoded by [`ChannelScope::key`]. `RedisConfig.stream_key`, when set,
//! replaces the channel name in that derivation (it never bypasses the scope).
//!
//! | Suffix | Type | Content |
//! |--------|------|---------|
//! | `ready` | sorted set | waiting message ids, scored by send sequence (FIFO, and the original position of a released message) |
//! | `claims` | sorted set | claimed message ids, scored by lease expiry in epoch milliseconds |
//! | `data` | hash | id -> prost-encoded [`Message`] |
//! | `dc` | hash | id -> delivery count (absent = 0) |
//! | `seq` | string | sequence counter |
//! | `wake` | list | one token per send; consumers `BLPOP` it instead of polling |
//! | `dead` | list | dead-lettered messages, newest last, capped at the latest 1000 |
//! | `events` | pub/sub | `publish` / `subscribe` fan-out (not durable) |
//!
//! Message ids handed to callers are the sequence numbers; the sender's original id is in
//! `headers["original_id"]`.
//!
//! ## Dead letters
//! The `dead` list lives under the channel's own hash tag like every other key, because the
//! claim and nack scripts touch it together with `ready`/`claims` (keys of one script must share
//! a slot on a Redis Cluster). `ChannelConfig.dead_letter_queue` therefore only has to be set to
//! enable dead-lettering; it does not name a second queue. The list is not readable through the
//! Channel API (`get_stats().backend_stats["dead_lettered"]` reports its length): inspect it with
//! `LRANGE` on `<tag>:dead`. It keeps the latest 1000 entries so an unattended list cannot grow
//! without bound.
//!
//! ## Delivery semantics
//! Every state change is one Lua script, so concurrent consumers on any number of nodes are
//! serialized by Redis, and each script takes the client's `now` from the injected [`Clock`]
//! rather than the server clock:
//! - **claim** first releases leases that expired (back to `ready` with `delivery_count + 1`, or
//!   to `dead` / dropped past the retry budget), then moves the first `n` ready ids into
//!   `claims` with expiry `now + visibility timeout`.
//! - **ack** deletes a live claim; **nack** requeues (same position), dead-letters or drops it.
//!   Both fail with [`ChannelError::MessageNotFound`] without a live claim (`expiry > now`).
//! - `receive` claims, and when nothing is ready blocks on `wake` for at most
//!   `RedisConfig.claim_timeout` (default 5s) or until the earliest lease expires, then
//!   returns the claim or an empty batch; `try_receive` claims once. The blocking `BLPOP` runs
//!   on one of at most [`MAX_WAIT_CONNECTIONS`] dedicated connections per channel handle that
//!   are reused between waits; receivers beyond that re-poll every [`SURPLUS_POLL`] instead of
//!   opening more. `close` interrupts blocked receivers, which fail with `ChannelClosed`.
//! - The redelivery `delay` of `nack` is ignored (`capabilities().delayed_redelivery` is false).
//! - `RedisConfig.max_length` bounds unsettled messages: `send` fails with
//!   [`ChannelError::ChannelFull`] instead of trimming data.

use crate::observability::{ChannelOperation, ChannelOutcome, ChannelTelemetry};
use crate::scope::ChannelScope;
use crate::{
    max_retries_from_config, visibility_timeout_from_config, Channel, ChannelError, ChannelResult,
    Clock, SystemClock,
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use plexspaces_proto::channel::v1::{channel_config, ChannelConfig, ChannelStats, RedisConfig};
use plexspaces_proto::common::v1::Message;
use prost::Message as _;
use redis::aio::ConnectionManager;
use redis::{Client, Script, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const DEFAULT_BLOCK_MS: u64 = 5000;
/// Dedicated blocking connections (`BLPOP` occupies its connection) one channel handle may hold.
/// Receivers past this cap poll instead of connecting, so N idle consumers cost at most this
/// many sockets rather than one new TCP connection per wait.
const MAX_WAIT_CONNECTIONS: usize = 8;
/// How long a receiver that found no free blocking connection waits before it claims again.
const SURPLUS_POLL: Duration = Duration::from_millis(100);
/// Wake tokens kept per channel; extra tokens only cost a spurious wake-up.
const WAKE_TOKENS: i64 = 256;

/// Adds a message: `KEYS = ready, data, seq, wake, claims`, `ARGV = max_unsettled, body`.
/// Returns the new id, or -1 when the channel is full.
const SEND: &str = r#"
local limit = tonumber(ARGV[1])
if limit > 0 and redis.call('ZCARD', KEYS[1]) + redis.call('ZCARD', KEYS[5]) >= limit then
  return -1
end
local seq = redis.call('INCR', KEYS[3])
local id = string.format('%d', seq)
redis.call('HSET', KEYS[2], id, ARGV[2])
redis.call('ZADD', KEYS[1], seq, id)
redis.call('RPUSH', KEYS[4], '1')
redis.call('LTRIM', KEYS[4], -tonumber(ARGV[3]), -1)
return id
"#;

/// Releases expired leases, then claims messages. The expiry sweep and the claim run in this one
/// script with one `now`, so an expired lease is never handed out again without its
/// `delivery_count + 1` and retry-budget check:
/// `KEYS = ready, claims, data, dc, dead`, `ARGV = now, count, visibility_ms, max_retries, dlq`.
/// Returns `{released, dead_lettered, dropped, next_expiry_or_-1, id, body, count, ...}`.
const CLAIM: &str = r#"
local now = tonumber(ARGV[1])
local max = tonumber(ARGV[4])
local released, dead, dropped = 0, 0, 0
for _, id in ipairs(redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', now)) do
  redis.call('ZREM', KEYS[2], id)
  local delivered = tonumber(redis.call('HGET', KEYS[4], id)) or 0
  if delivered < max then
    redis.call('HSET', KEYS[4], id, delivered + 1)
    redis.call('ZADD', KEYS[1], tonumber(id), id)
    released = released + 1
  else
    if ARGV[5] == '1' then
      redis.call('RPUSH', KEYS[5], redis.call('HGET', KEYS[3], id))
      redis.call('LTRIM', KEYS[5], -1000, -1)
      dead = dead + 1
    else
      dropped = dropped + 1
    end
    redis.call('HDEL', KEYS[3], id)
    redis.call('HDEL', KEYS[4], id)
  end
end
local out = {released, dead, dropped, -1}
for _, id in ipairs(redis.call('ZRANGE', KEYS[1], 0, tonumber(ARGV[2]) - 1)) do
  redis.call('ZREM', KEYS[1], id)
  redis.call('ZADD', KEYS[2], now + tonumber(ARGV[3]), id)
  out[#out + 1] = id
  out[#out + 1] = redis.call('HGET', KEYS[3], id)
  out[#out + 1] = tonumber(redis.call('HGET', KEYS[4], id)) or 0
end
local next = redis.call('ZRANGE', KEYS[2], 0, 0, 'WITHSCORES')
if next[2] then out[4] = tonumber(next[2]) end
return out
"#;

/// Deletes a live claim: `KEYS = claims, data, dc`, `ARGV = id, now`. Returns 1, or 0 without one.
const ACK: &str = r#"
local expiry = redis.call('ZSCORE', KEYS[1], ARGV[1])
if not expiry or tonumber(expiry) <= tonumber(ARGV[2]) then return 0 end
redis.call('ZREM', KEYS[1], ARGV[1])
redis.call('HDEL', KEYS[2], ARGV[1])
redis.call('HDEL', KEYS[3], ARGV[1])
return 1
"#;

/// Settles a live claim negatively: `KEYS = ready, claims, data, dc, dead`,
/// `ARGV = id, now, requeue, max_retries, dlq`. Returns `{0, 0}` without a live claim, else
/// `{1 requeued | 2 dead-lettered | 3 dropped, new delivery count}`.
const NACK: &str = r#"
local expiry = redis.call('ZSCORE', KEYS[2], ARGV[1])
if not expiry or tonumber(expiry) <= tonumber(ARGV[2]) then return {0, 0} end
local delivered = tonumber(redis.call('HGET', KEYS[4], ARGV[1])) or 0
redis.call('ZREM', KEYS[2], ARGV[1])
if ARGV[3] == '1' and delivered < tonumber(ARGV[4]) then
  redis.call('HSET', KEYS[4], ARGV[1], delivered + 1)
  redis.call('ZADD', KEYS[1], tonumber(ARGV[1]), ARGV[1])
  return {1, delivered + 1}
end
local outcome = 3
if ARGV[5] == '1' then
  redis.call('RPUSH', KEYS[5], redis.call('HGET', KEYS[3], ARGV[1]))
  redis.call('LTRIM', KEYS[5], -1000, -1)
  outcome = 2
end
redis.call('HDEL', KEYS[3], ARGV[1])
redis.call('HDEL', KEYS[4], ARGV[1])
return {outcome, delivered + 1}
"#;

/// A bounded set of reusable connections for blocking commands.
///
/// A connection that is mid-`BLPOP` serves nothing else, so waits cannot share the channel's
/// multiplexed connection. Opening one per wait made every idle poll a TCP (and possibly TLS)
/// handshake; this keeps up to `capacity` connections and hands them out one wait at a time.
struct BlockingPool<C> {
    idle: std::sync::Mutex<Vec<C>>,
    permits: Arc<tokio::sync::Semaphore>,
}

/// A connection checked out of a [`BlockingPool`]; the pool's slot frees when it is dropped.
struct Lease<'a, C> {
    pool: &'a BlockingPool<C>,
    conn: Option<C>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl<C> BlockingPool<C> {
    fn new(capacity: usize) -> Self {
        Self {
            idle: std::sync::Mutex::new(Vec::new()),
            permits: Arc::new(tokio::sync::Semaphore::new(capacity)),
        }
    }

    /// Claims one of the `capacity` slots, waiting at most `wait`. The lease holds an idle
    /// connection when one is available; otherwise the caller connects and attaches one.
    async fn checkout(&self, wait: Duration) -> Option<Lease<'_, C>> {
        let permit = tokio::time::timeout(wait, self.permits.clone().acquire_owned())
            .await
            .ok()?
            .ok()?;
        let conn = self.idle.lock().expect("blocking pool lock").pop();
        Some(Lease {
            pool: self,
            conn,
            _permit: permit,
        })
    }
}

impl<C> Lease<'_, C> {
    /// Takes the connection out for use; it is only returned to the pool by [`Lease::release`].
    fn take(&mut self) -> Option<C> {
        self.conn.take()
    }

    /// Returns a connection that finished its command cleanly for reuse. A connection whose
    /// command failed or was cancelled mid-flight may still have a reply in flight, so callers
    /// drop it instead.
    fn release(self, conn: C) {
        self.pool
            .idle
            .lock()
            .expect("blocking pool lock")
            .push(conn);
    }
}

/// The prepared Lua scripts of a channel.
struct Scripts {
    send: Script,
    claim: Script,
    ack: Script,
    nack: Script,
}

/// Names of the Redis keys of one channel.
struct Keys {
    ready: String,
    claims: String,
    data: String,
    dc: String,
    seq: String,
    wake: String,
    dead: String,
    events: String,
}

impl Keys {
    fn new(scope: &ChannelScope, name: &str) -> Self {
        let base = tagged_base(scope, name);
        Self {
            ready: format!("{base}:ready"),
            claims: format!("{base}:claims"),
            data: format!("{base}:data"),
            dc: format!("{base}:dc"),
            seq: format!("{base}:seq"),
            wake: format!("{base}:wake"),
            dead: format!("{base}:dead"),
            events: format!("{base}:events"),
        }
    }
}

/// Redis channel implementation: leases on sorted sets
///
/// Distributed channel backend for competing consumers across nodes with at-least-once
/// delivery (see the module docs for the data model and scripts).
///
/// ## Invariants
/// - Key names are derived from the creating scope (see [`ChannelScope::key`]).
/// - A message id is in exactly one of `ready`, `claims`, or neither (settled).
/// - Message ids handed to callers are sequence numbers; the sender's id is in
///   `headers["original_id"]`.
pub struct RedisChannel {
    config: ChannelConfig,
    redis_config: RedisConfig,
    client: Client,
    connection: ConnectionManager,
    keys: Keys,
    scripts: Scripts,
    clock: Arc<dyn Clock>,
    visibility_ms: i64,
    max_retries: u32,
    telemetry: ChannelTelemetry,
    /// Connections for the blocking wait of `receive`.
    waiters: BlockingPool<redis::aio::Connection>,
    /// Wakes blocked receivers when the channel closes.
    close_signal: Notify,
    closed: AtomicBool,
}

fn redis_error(what: &str, e: redis::RedisError) -> ChannelError {
    ChannelError::BackendError(format!("{what}: {e}"))
}

/// `{channel:tenant:namespace:name}`: the hash-tagged prefix of every key of a channel.
fn tagged_base(scope: &ChannelScope, name: &str) -> String {
    format!("{{channel:{}}}", scope.key(name))
}

fn encode(message: &Message) -> Vec<u8> {
    message.encode_to_vec()
}

/// Decodes a stored message; the queue id becomes the message id.
fn decode(id: &str, delivery_count: u32, bytes: &[u8]) -> ChannelResult<Message> {
    let mut message = Message::decode(bytes)
        .map_err(|e| ChannelError::SerializationError(format!("Failed to decode message: {e}")))?;
    if !message.id.is_empty() {
        let original = std::mem::take(&mut message.id);
        message.headers.insert("original_id".to_string(), original);
    }
    message.id = id.to_string();
    message.delivery_count = delivery_count;
    Ok(message)
}

fn int(value: &Value) -> ChannelResult<i64> {
    match value {
        Value::Int(n) => Ok(*n),
        other => Err(ChannelError::BackendError(format!(
            "unexpected Redis reply {other:?}"
        ))),
    }
}

fn text(value: &Value) -> ChannelResult<&[u8]> {
    match value {
        Value::Data(bytes) => Ok(bytes),
        other => Err(ChannelError::BackendError(format!(
            "unexpected Redis reply {other:?}"
        ))),
    }
}

/// Parsed reply of the claim script.
struct Claimed {
    messages: Vec<Message>,
    released: u64,
    dead_lettered: u64,
    dropped: u64,
    /// Epoch milliseconds at which the earliest live claim expires.
    next_expiry: Option<i64>,
}

fn parse_claimed(reply: &Value) -> ChannelResult<Claimed> {
    let Value::Bulk(items) = reply else {
        return Err(ChannelError::BackendError(format!(
            "unexpected Redis reply {reply:?}"
        )));
    };
    let [released, dead_lettered, dropped, next_expiry, rest @ ..] = items.as_slice() else {
        return Err(ChannelError::BackendError("short claim reply".to_string()));
    };
    let mut messages = Vec::with_capacity(rest.len() / 3);
    for triple in rest.chunks_exact(3) {
        let id = String::from_utf8_lossy(text(&triple[0])?).into_owned();
        messages.push(decode(
            &id,
            int(&triple[2])?.max(0) as u32,
            text(&triple[1])?,
        )?);
    }
    Ok(Claimed {
        messages,
        released: int(released)?.max(0) as u64,
        dead_lettered: int(dead_lettered)?.max(0) as u64,
        dropped: int(dropped)?.max(0) as u64,
        next_expiry: Some(int(next_expiry)?).filter(|expiry| *expiry >= 0),
    })
}

impl RedisChannel {
    /// Create a new Redis channel on the system clock
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: Missing Redis config or bad
    ///   `visibility_timeout`
    /// - [`ChannelError::BackendError`]: Failed to connect to Redis
    pub async fn new(scope: &ChannelScope, config: ChannelConfig) -> ChannelResult<Self> {
        Self::with_clock(scope, config, Arc::new(SystemClock)).await
    }

    /// Like [`RedisChannel::new`] with an explicit time source for lease expiry; tests inject a
    /// clock they advance instead of sleeping.
    pub async fn with_clock(
        scope: &ChannelScope,
        config: ChannelConfig,
        clock: Arc<dyn Clock>,
    ) -> ChannelResult<Self> {
        let Some(channel_config::BackendConfig::Redis(redis_config)) =
            config.backend_config.clone()
        else {
            return Err(ChannelError::InvalidConfiguration(
                "Missing Redis configuration".to_string(),
            ));
        };
        scope.validate()?;
        let visibility_ms = visibility_timeout_from_config(&config)?.as_millis() as i64;
        let client = Client::open(redis_config.url.as_str())
            .map_err(|e| redis_error("Failed to create Redis client", e))?;
        let connection = ConnectionManager::new(client.clone())
            .await
            .map_err(|e| redis_error("Failed to connect to Redis", e))?;
        let name = if redis_config.stream_key.is_empty() {
            config.name.as_str()
        } else {
            redis_config.stream_key.as_str()
        };
        Ok(Self {
            keys: Keys::new(scope, name),
            scripts: Scripts {
                send: Script::new(SEND),
                claim: Script::new(CLAIM),
                ack: Script::new(ACK),
                nack: Script::new(NACK),
            },
            max_retries: max_retries_from_config(&config),
            telemetry: ChannelTelemetry::new(config.provider(), scope, &config.name),
            visibility_ms,
            connection,
            client,
            redis_config,
            config,
            clock,
            waiters: BlockingPool::new(MAX_WAIT_CONNECTIONS),
            close_signal: Notify::new(),
            closed: AtomicBool::new(false),
        })
    }

    fn block_ms(&self) -> u64 {
        self.redis_config
            .claim_timeout
            .as_ref()
            .map(|t| (t.seconds.max(0) as u64) * 1000 + (t.nanos.max(0) as u64) / 1_000_000)
            .filter(|ms| *ms > 0)
            .unwrap_or(DEFAULT_BLOCK_MS)
    }

    fn ensure_open(&self) -> ChannelResult<()> {
        if self.is_closed() {
            Err(ChannelError::ChannelClosed(self.config.name.clone()))
        } else {
            Ok(())
        }
    }

    fn dlq_flag(&self) -> &'static str {
        if self.config.dlq_enabled {
            "1"
        } else {
            "0"
        }
    }

    /// Runs the claim script: releases expired leases, then claims up to `max` messages.
    async fn claim(&self, max: u32) -> ChannelResult<Claimed> {
        let mut conn = self.connection.clone();
        let reply: Value = self
            .scripts
            .claim
            .key(&self.keys.ready)
            .key(&self.keys.claims)
            .key(&self.keys.data)
            .key(&self.keys.dc)
            .key(&self.keys.dead)
            .arg(self.clock.now_ms())
            .arg(max)
            .arg(self.visibility_ms)
            .arg(self.max_retries)
            .arg(self.dlq_flag())
            .invoke_async(&mut conn)
            .await
            .map_err(|e| redis_error("Failed to claim messages", e))?;
        let claimed = parse_claimed(&reply)?;
        self.telemetry
            .expired(claimed.released, claimed.dead_lettered, claimed.dropped);
        self.telemetry.received(claimed.messages.len());
        self.telemetry.redelivered(
            claimed
                .messages
                .iter()
                .filter(|m| m.delivery_count > 0)
                .count(),
        );
        Ok(claimed)
    }

    /// Waits on the wake list for at most `wait`; returns when a send happened, time is up, or
    /// no blocking connection was free for a moment (the caller claims again either way).
    ///
    /// ## Errors
    /// - [`ChannelError::ChannelClosed`]: the channel was closed while waiting
    async fn wait_for_wake(&self, wait: Duration) -> ChannelResult<()> {
        // Registered before the closed check so a `close` racing with it cannot be missed.
        let closed = self.close_signal.notified();
        tokio::pin!(closed);
        closed.as_mut().enable();
        self.ensure_open()?;
        tokio::select! {
            _ = &mut closed => Err(ChannelError::ChannelClosed(self.config.name.clone())),
            result = self.blpop_wake(wait) => result,
        }
    }

    async fn blpop_wake(&self, wait: Duration) -> ChannelResult<()> {
        let Some(mut lease) = self.waiters.checkout(wait.min(SURPLUS_POLL)).await else {
            return Ok(());
        };
        let mut conn = match lease.take() {
            Some(conn) => conn,
            None => self
                .client
                .get_async_connection()
                .await
                .map_err(|e| redis_error("Failed to connect to Redis", e))?,
        };
        let _: Option<(String, String)> = redis::cmd("BLPOP")
            .arg(&self.keys.wake)
            .arg(wait.as_secs_f64().max(0.001))
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_error("Failed to wait for messages", e))?;
        lease.release(conn);
        Ok(())
    }
}

#[async_trait]
impl Channel for RedisChannel {
    async fn send(&self, message: Message) -> ChannelResult<String> {
        self.ensure_open()?;
        let start = Instant::now();
        let mut conn = self.connection.clone();
        let reply: Result<Value, _> = self
            .scripts
            .send
            .key(&self.keys.ready)
            .key(&self.keys.data)
            .key(&self.keys.seq)
            .key(&self.keys.wake)
            .key(&self.keys.claims)
            .arg(self.redis_config.max_length)
            .arg(encode(&message))
            .arg(WAKE_TOKENS)
            .invoke_async(&mut conn)
            .await;
        let id = match reply {
            Ok(Value::Data(id)) => String::from_utf8_lossy(&id).into_owned(),
            Ok(_) => {
                self.telemetry.failed(ChannelOperation::Send);
                return Err(ChannelError::ChannelFull(self.config.name.clone()));
            }
            Err(e) => {
                self.telemetry.failed(ChannelOperation::Send);
                return Err(redis_error("Failed to append to queue", e));
            }
        };
        self.telemetry.sent(ChannelOperation::Send, start);
        Ok(id)
    }

    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.ensure_open()?;
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.block_ms());
        loop {
            let claimed = self.claim(max_messages).await?;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if !claimed.messages.is_empty() || remaining.is_zero() {
                return Ok(claimed.messages);
            }
            let until_expiry = claimed
                .next_expiry
                .map(|expiry| Duration::from_millis((expiry - self.clock.now_ms()).max(1) as u64));
            self.wait_for_wake(until_expiry.map_or(remaining, |wait| wait.min(remaining)))
                .await?;
        }
    }

    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.ensure_open()?;
        if max_messages == 0 {
            return Ok(Vec::new());
        }
        Ok(self.claim(max_messages).await?.messages)
    }

    /// Subscribes to `publish`ed events of this channel; the consumer group is not used because
    /// every subscriber receives every event.
    async fn subscribe(
        &self,
        _consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>> {
        self.ensure_open()?;
        let connection = self
            .client
            .get_async_connection()
            .await
            .map_err(|e| redis_error("Failed to connect to Redis", e))?;
        let mut pubsub = connection.into_pubsub();
        pubsub
            .subscribe(&self.keys.events)
            .await
            .map_err(|e| redis_error("Failed to subscribe", e))?;
        let stream = pubsub.into_on_message().filter_map(|event| async move {
            let payload: Vec<u8> = event.get_payload().ok()?;
            Message::decode(payload.as_slice()).ok()
        });
        Ok(Box::pin(stream))
    }

    /// Fans the event out to every current subscriber (not stored); returns how many received it.
    async fn publish(&self, message: Message) -> ChannelResult<u32> {
        self.ensure_open()?;
        let start = Instant::now();
        let mut conn = self.connection.clone();
        let receivers: u32 = redis::cmd("PUBLISH")
            .arg(&self.keys.events)
            .arg(encode(&message))
            .query_async(&mut conn)
            .await
            .map_err(|e| {
                self.telemetry.failed(ChannelOperation::Publish);
                redis_error("Failed to publish", e)
            })?;
        self.telemetry.sent(ChannelOperation::Publish, start);
        Ok(receivers)
    }

    async fn ack(&self, message_id: &str) -> ChannelResult<()> {
        let mut conn = self.connection.clone();
        let acked: i64 = self
            .scripts
            .ack
            .key(&self.keys.claims)
            .key(&self.keys.data)
            .key(&self.keys.dc)
            .arg(message_id)
            .arg(self.clock.now_ms())
            .invoke_async(&mut conn)
            .await
            .map_err(|e| {
                self.telemetry.failed(ChannelOperation::Ack);
                redis_error("Failed to ack message", e)
            })?;
        if acked == 0 {
            self.telemetry.failed(ChannelOperation::Ack);
            return Err(ChannelError::MessageNotFound(message_id.to_string()));
        }
        self.telemetry.acked(message_id);
        Ok(())
    }

    async fn nack(
        &self,
        message_id: &str,
        requeue: bool,
        _delay: Option<Duration>,
    ) -> ChannelResult<()> {
        let mut conn = self.connection.clone();
        let (outcome, delivered): (i64, u32) = self
            .scripts
            .nack
            .key(&self.keys.ready)
            .key(&self.keys.claims)
            .key(&self.keys.data)
            .key(&self.keys.dc)
            .key(&self.keys.dead)
            .arg(message_id)
            .arg(self.clock.now_ms())
            .arg(u8::from(requeue))
            .arg(self.max_retries)
            .arg(self.dlq_flag())
            .invoke_async(&mut conn)
            .await
            .map_err(|e| {
                self.telemetry.failed(ChannelOperation::Nack);
                redis_error("Failed to nack message", e)
            })?;
        match outcome {
            1 => self
                .telemetry
                .nacked(message_id, ChannelOutcome::Requeued, delivered),
            2 => {
                let reason = if requeue {
                    "max_retries_exceeded"
                } else {
                    "rejected"
                };
                self.telemetry.dead_lettered(message_id, delivered, reason);
            }
            3 => self
                .telemetry
                .nacked(message_id, ChannelOutcome::Dropped, delivered),
            _ => {
                self.telemetry.failed(ChannelOperation::Nack);
                return Err(ChannelError::MessageNotFound(message_id.to_string()));
            }
        }
        Ok(())
    }

    /// This backend has no deferral to clear.
    async fn expedite(&self) -> ChannelResult<u64> {
        Err(ChannelError::NotSupported("expedite".to_string()))
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        let mut conn = self.connection.clone();
        let (ready, claimed, dead): (u64, u64, u64) = redis::pipe()
            .cmd("ZCARD")
            .arg(&self.keys.ready)
            .cmd("ZCARD")
            .arg(&self.keys.claims)
            .cmd("LLEN")
            .arg(&self.keys.dead)
            .query_async(&mut conn)
            .await
            .map_err(|e| redis_error("Failed to read queue depth", e))?;
        let mut stats = self.telemetry.snapshot(ready + claimed);
        stats.backend_stats = HashMap::from([("dead_lettered".to_string(), dead.to_string())]);
        Ok(stats)
    }

    async fn close(&self) -> ChannelResult<()> {
        self.closed.store(true, Ordering::Release);
        self.close_signal.notify_waiters();
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn get_config(&self) -> &ChannelConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::conformance::{self, Fixture, Options};
    use plexspaces_proto::channel::v1::ChannelProvider;
    use plexspaces_proto::common::v1::RetryPolicy;
    use prost_types::Duration as ProtoDuration;

    #[test]
    fn keys_are_scoped_hash_tagged_and_collision_free() {
        let a = Keys::new(&ChannelScope::new("t", "n:x"), "q");
        let b = Keys::new(&ChannelScope::new("t:n", "x"), "q");
        assert_eq!(a.ready, "{channel:t:n%3Ax:q}:ready");
        assert_ne!(a.ready, b.ready);
        assert_eq!(a.dead, "{channel:t:n%3Ax:q}:dead");
    }

    #[test]
    fn every_key_a_script_touches_shares_one_cluster_slot() {
        // Keys of one Lua script must hash to one slot: the text between the first `{` and the
        // next `}` is what Redis Cluster hashes, so all keys must carry the same tag.
        let keys = Keys::new(&ChannelScope::new("t", "n"), "q");
        let tag = |key: &str| key[key.find('{').unwrap()..=key.find('}').unwrap()].to_string();
        for key in [
            &keys.claims,
            &keys.data,
            &keys.dc,
            &keys.seq,
            &keys.wake,
            &keys.dead,
            &keys.events,
        ] {
            assert_eq!(tag(key), tag(&keys.ready), "{key}");
        }
    }

    #[tokio::test]
    async fn the_blocking_pool_reuses_connections_and_never_exceeds_its_capacity() {
        let pool = BlockingPool::<u32>::new(2);
        let mut first = pool.checkout(Duration::from_millis(1)).await.unwrap();
        assert!(
            first.take().is_none(),
            "nothing idle yet: the caller connects"
        );
        first.release(7);
        let mut again = pool.checkout(Duration::from_millis(1)).await.unwrap();
        assert_eq!(again.take(), Some(7), "the finished connection is reused");
        let _second = pool.checkout(Duration::from_millis(1)).await.unwrap();
        assert!(
            pool.checkout(Duration::from_millis(1)).await.is_none(),
            "a third waiter does not get a connection of its own"
        );
        drop(again);
        assert!(
            pool.checkout(Duration::from_millis(1)).await.is_some(),
            "a dropped lease frees its slot"
        );
    }

    #[tokio::test]
    async fn a_connection_dropped_mid_command_is_not_returned_to_the_pool() {
        let pool = BlockingPool::<u32>::new(1);
        let mut lease = pool.checkout(Duration::from_millis(1)).await.unwrap();
        let _in_flight = lease.take();
        drop(lease);
        let mut next = pool.checkout(Duration::from_millis(1)).await.unwrap();
        assert!(next.take().is_none());
    }

    #[test]
    fn every_message_field_round_trips_and_the_queue_id_becomes_the_id() {
        let message = Message {
            id: "orig".into(),
            channel: "c".into(),
            sender_id: "s".into(),
            receiver_id: "r".into(),
            payload: b"Hello Redis".to_vec(),
            idempotency_key: "k".into(),
            conflict_resolution: 1,
            message_type: "t".into(),
            priority: 3,
            delivery_count: 0,
            uri_path: "/p".into(),
            headers: [("h".to_string(), "v".to_string())].into(),
            ..Default::default()
        };
        let decoded = decode("17", 2, &encode(&message)).unwrap();
        assert_eq!(decoded.id, "17");
        assert_eq!(decoded.headers["original_id"], "orig");
        assert_eq!(decoded.headers["h"], "v");
        assert_eq!(
            (
                decoded.idempotency_key.as_str(),
                decoded.conflict_resolution
            ),
            ("k", 1)
        );
        assert_eq!((decoded.priority, decoded.delivery_count), (3, 2));
        assert_eq!(decoded.payload, b"Hello Redis");
    }

    #[test]
    fn undecodable_entries_are_serialization_errors() {
        assert!(matches!(
            decode("1", 0, &[0xff, 0xff]),
            Err(ChannelError::SerializationError(_))
        ));
    }

    #[test]
    fn claim_replies_are_parsed_and_malformed_ones_rejected() {
        let body = Value::Data(encode(&Message {
            id: "m".into(),
            payload: b"p".to_vec(),
            ..Default::default()
        }));
        let reply = Value::Bulk(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(3),
            Value::Int(1_700_000_010_000),
            Value::Data(b"5".to_vec()),
            body,
            Value::Int(4),
        ]);
        let claimed = parse_claimed(&reply).unwrap();
        assert_eq!(
            (claimed.released, claimed.dead_lettered, claimed.dropped),
            (1, 2, 3)
        );
        assert_eq!(claimed.next_expiry, Some(1_700_000_010_000));
        assert_eq!(
            (
                claimed.messages[0].id.as_str(),
                claimed.messages[0].delivery_count
            ),
            ("5", 4)
        );
        let idle = parse_claimed(&Value::Bulk(vec![
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(-1),
        ]))
        .unwrap();
        assert!(idle.messages.is_empty() && idle.next_expiry.is_none());
        assert!(matches!(
            parse_claimed(&Value::Nil),
            Err(ChannelError::BackendError(m)) if m.starts_with("unexpected Redis reply")
        ));
        assert!(matches!(
            parse_claimed(&Value::Bulk(vec![Value::Int(0)])),
            Err(ChannelError::BackendError(m)) if m == "short claim reply"
        ));
    }

    struct RedisFixture {
        url: String,
        clock: Arc<ManualClock>,
    }

    impl RedisFixture {
        fn config(&self, name: &str, options: &Options) -> ChannelConfig {
            ChannelConfig {
                name: name.to_string(),
                provider: ChannelProvider::ChannelProviderRedis as i32,
                dlq_enabled: options.dead_letter_queue.is_some(),
                dead_letter_queue: options.dead_letter_queue.clone().unwrap_or_default(),
                retry_policy: options.max_retries.map(|n| RetryPolicy {
                    max_attempts: n,
                    ..Default::default()
                }),
                visibility_timeout: options.visibility_timeout.map(|t| ProtoDuration {
                    seconds: t.as_secs() as i64,
                    nanos: 0,
                }),
                backend_config: Some(channel_config::BackendConfig::Redis(RedisConfig {
                    url: self.url.clone(),
                    ..Default::default()
                })),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl Fixture for RedisFixture {
        fn provider(&self) -> ChannelProvider {
            ChannelProvider::ChannelProviderRedis
        }

        async fn open(
            &self,
            scope: &ChannelScope,
            name: &str,
            options: &Options,
        ) -> Arc<dyn Channel> {
            let channel =
                RedisChannel::with_clock(scope, self.config(name, options), self.clock.clone())
                    .await
                    .expect("connect to Redis");
            Arc::new(channel)
        }

        async fn dead_lettered(
            &self,
            _scope: &ChannelScope,
            _name: &str,
            channel: &dyn Channel,
        ) -> usize {
            channel.get_stats().await.unwrap().backend_stats["dead_lettered"]
                .parse()
                .unwrap()
        }

        async fn advance(&self, by: Duration) -> bool {
            self.clock.advance(by);
            true
        }
    }

    fn redis_url() -> String {
        std::env::var("PLEXSPACES_TEST_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:56381".to_string())
    }

    #[tokio::test]
    #[ignore = "needs Redis: PLEXSPACES_TEST_REDIS_URL (default redis://127.0.0.1:56381)"]
    async fn redis_conforms_to_the_channel_contract() {
        let fixture = RedisFixture {
            url: redis_url(),
            clock: Arc::new(ManualClock::new()),
        };
        conformance::run_all(&fixture).await;
    }

    #[tokio::test]
    #[ignore = "needs Redis: PLEXSPACES_TEST_REDIS_URL (default redis://127.0.0.1:56381)"]
    async fn full_queue_rejects_sends_until_a_message_is_acked() {
        let fixture = RedisFixture {
            url: redis_url(),
            clock: Arc::new(ManualClock::new()),
        };
        let mut config = fixture.config(
            &format!("bounded-{}", ulid::Ulid::new()),
            &Options::default(),
        );
        if let Some(channel_config::BackendConfig::Redis(redis)) = config.backend_config.as_mut() {
            redis.max_length = 1;
        }
        let channel =
            RedisChannel::with_clock(&ChannelScope::new("t", "n"), config, fixture.clock.clone())
                .await
                .unwrap();
        channel
            .send(Message {
                id: "a".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let full = channel
            .send(Message {
                id: "b".into(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(full, Err(ChannelError::ChannelFull(_))),
            "{full:?}"
        );
        let claimed = channel.try_receive(1).await.unwrap();
        let still_full = channel
            .send(Message {
                id: "b".into(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(still_full, Err(ChannelError::ChannelFull(_))),
            "claimed still counts: {still_full:?}"
        );
        channel.ack(&claimed[0].id).await.unwrap();
        channel
            .send(Message {
                id: "b".into(),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "needs Redis: PLEXSPACES_TEST_REDIS_URL (default redis://127.0.0.1:56381)"]
    async fn a_blocked_receive_wakes_on_a_send_from_another_handle() {
        let fixture = RedisFixture {
            url: redis_url(),
            clock: Arc::new(ManualClock::new()),
        };
        let (scope, name) = (
            ChannelScope::new("t", "n"),
            format!("wake-{}", ulid::Ulid::new()),
        );
        let consumer = fixture.open(&scope, &name, &Options::default()).await;
        let producer = fixture.open(&scope, &name, &Options::default()).await;
        let waiting = tokio::spawn(async move { consumer.receive(1).await });
        producer
            .send(Message {
                id: "m".into(),
                payload: b"late".to_vec(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(waiting.await.unwrap().unwrap()[0].payload, b"late");
    }

    #[tokio::test]
    #[ignore = "needs Redis: PLEXSPACES_TEST_REDIS_URL (default redis://127.0.0.1:56381)"]
    async fn close_wakes_a_blocked_receive_with_channel_closed() {
        let fixture = RedisFixture {
            url: redis_url(),
            clock: Arc::new(ManualClock::new()),
        };
        let (scope, name) = (
            ChannelScope::new("t", "n"),
            format!("close-{}", ulid::Ulid::new()),
        );
        let channel = fixture.open(&scope, &name, &Options::default()).await;
        let (blocked_tx, blocked_rx) = tokio::sync::oneshot::channel();
        let waiting = {
            let channel = channel.clone();
            tokio::spawn(async move {
                blocked_tx.send(()).unwrap();
                channel.receive(1).await
            })
        };
        blocked_rx.await.unwrap();
        channel.close().await.unwrap();
        assert!(matches!(
            waiting.await.unwrap(),
            Err(ChannelError::ChannelClosed(_))
        ));
    }

    #[tokio::test]
    #[ignore = "needs Redis: PLEXSPACES_TEST_REDIS_URL (default redis://127.0.0.1:56381)"]
    async fn many_idle_receivers_share_a_bounded_set_of_wait_connections() {
        let fixture = RedisFixture {
            url: redis_url(),
            clock: Arc::new(ManualClock::new()),
        };
        let (scope, name) = (
            ChannelScope::new("t", "n"),
            format!("pool-{}", ulid::Ulid::new()),
        );
        let channel = Arc::new(
            RedisChannel::with_clock(
                &scope,
                fixture.config(&name, &Options::default()),
                fixture.clock.clone(),
            )
            .await
            .unwrap(),
        );
        let receivers: Vec<_> = (0..MAX_WAIT_CONNECTIONS * 2)
            .map(|_| {
                let channel = channel.clone();
                tokio::spawn(async move { channel.receive(1).await })
            })
            .collect();
        for i in 0..receivers.len() {
            channel
                .send(Message {
                    id: format!("m{i}"),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        for receiver in receivers {
            assert_eq!(receiver.await.unwrap().unwrap().len(), 1);
        }
        assert!(channel.waiters.idle.lock().unwrap().len() <= MAX_WAIT_CONNECTIONS);
    }

    #[tokio::test]
    #[ignore = "needs Redis: PLEXSPACES_TEST_REDIS_URL (default redis://127.0.0.1:56381)"]
    async fn a_blocked_receive_wakes_when_a_lease_expires_on_the_system_clock() {
        let fixture = RedisFixture {
            url: redis_url(),
            clock: Arc::new(ManualClock::new()),
        };
        let options = Options {
            visibility_timeout: Some(Duration::from_secs(1)),
            ..Options::default()
        };
        let config = fixture.config(&format!("lease-{}", ulid::Ulid::new()), &options);
        let channel = RedisChannel::new(&ChannelScope::new("t", "n"), config)
            .await
            .unwrap();
        channel
            .send(Message {
                id: "m".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(channel.receive(1).await.unwrap().len(), 1);
        // Nothing is ready: the receive blocks on the wake list until the 1s lease expires.
        let again = channel.receive(1).await.unwrap();
        assert_eq!(again[0].delivery_count, 1);
    }
}
