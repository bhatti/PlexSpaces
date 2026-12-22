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

//! Kafka backend for high-throughput distributed channels
//!
//! Durable, partitioned, replicated queue on Apache Kafka with explicit acknowledgement,
//! bounded redelivery and dead-lettering.
//!
//! - Topic: `tenant.namespace.name` in Kafka's topic alphabet ([`ChannelScope::restricted_name`]);
//!   the dead-letter topic is derived the same way from `dead_letter_queue`. Topics are created
//!   at construction with the configured partitions and replication factor.
//! - Records carry the whole protobuf `Message` as payload (key = `partition_key`), so every
//!   field round-trips.
//! - One long-lived producer and one lazily created consumer per channel instance. The consumer
//!   is manually assigned every partition, starting at the group's committed offsets (or the
//!   beginning), so there is no rebalance to wait for. The group id is always prefixed with the
//!   scope, so tenants never share offsets. Competing consumers therefore need separate topics.
//! - `receive` hands out records and remembers `(partition, offset, delivery_count)` per message
//!   id (no payload copy). Kafka commits a single position per partition, so the channel only
//!   commits *contiguously settled* offsets: it tracks the lowest unsettled offset of each
//!   partition and commits up to it (or past the last delivered record when none is
//!   outstanding). Acking offset 7 while 6 is still unsettled therefore commits nothing yet;
//!   a crash then redelivers 6 and 7 (at-least-once) instead of silently losing 6. At most
//!   [`MAX_IN_FLIGHT`] records may be unsettled; `receive` fails with
//!   [`ChannelError::ChannelFull`] beyond that until some are acked or nacked.
//!   `nack` re-reads the record from the broker by offset when it needs the body (requeue or
//!   dead-letter), which keeps the in-flight table small.
//! - **Queue contract limits** (see [`Channel`]): Kafka has no per-message visibility timeout and
//!   no competing consumers on one topic. A received record is in flight in this process until
//!   it is acked or nacked and is never handed out twice by the same handle; records that were
//!   not acked are redelivered when the channel is reopened (the consumer restarts at the
//!   committed offset), which is Kafka's at-least-once. Scale out with more partitions and one
//!   channel (topic) per consumer, not with several handles on one topic: every handle assigns
//!   all partitions and would read every record.
//! - `nack(requeue = true)` re-produces the message with `delivery_count + 1` and commits the
//!   original, until `max_retries_from_config` is spent; then the message goes to the dead-letter
//!   topic when `dlq_enabled`, otherwise it is dropped. Kafka cannot delay redelivery, so the
//!   `delay` argument is ignored (`capabilities().delayed_redelivery == false`).
//! - Producer `acks` follow `KafkaConfig.acks` (the proto default, `NONE`, is fire-and-forget:
//!   set `LEADER` or `ALL` for channels that must not lose requeued or dead-lettered messages).

use crate::observability::{ChannelOperation, ChannelOutcome, ChannelTelemetry};
use crate::scope::ChannelScope;
use crate::{max_retries_from_config, Channel, ChannelError, ChannelResult};
use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::FutureExt;
use plexspaces_proto::channel::v1::kafka_config::{CompressionType, ProducerAcks};
use plexspaces_proto::channel::v1::{channel_config, ChannelConfig, ChannelStats, KafkaConfig};
use plexspaces_proto::common::v1::Message;
use prost::Message as _;
use rdkafka::admin::{AdminClient, AdminOptions, NewTopic, TopicReplication};
use rdkafka::client::DefaultClientContext;
use rdkafka::config::ClientConfig;
use rdkafka::consumer::{CommitMode, Consumer, StreamConsumer};
use rdkafka::error::RDKafkaErrorCode;
use rdkafka::message::{Header, OwnedHeaders};
use rdkafka::producer::{FutureProducer, FutureRecord};
use rdkafka::topic_partition_list::{Offset, TopicPartitionList};
use rdkafka::Message as KafkaRecord;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

/// How long `receive` waits for the first record before returning an empty batch.
const RECEIVE_WAIT: Duration = Duration::from_secs(5);

/// How long `try_receive` waits for the first record (one broker fetch round trip).
const TRY_RECEIVE_WAIT: Duration = Duration::from_secs(1);

/// Bound for broker metadata, offset and produce calls.
const BROKER_TIMEOUT: Duration = Duration::from_secs(10);

/// Kafka's maximum topic name length.
const MAX_TOPIC_BYTES: usize = 249;

/// Upper bound on records handed out and not yet acked or nacked by one channel handle.
const MAX_IN_FLIGHT: usize = 10_000;

/// A received record that has not been acknowledged yet: just its position and attempt count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlight {
    partition: i32,
    offset: i64,
    delivery_count: u32,
}

/// Offsets of one partition.
#[derive(Default)]
struct PartitionOffsets {
    /// Delivered and not yet acked or nacked.
    unsettled: BTreeSet<i64>,
    /// Highest offset handed out so far.
    delivered_through: Option<i64>,
    /// Position (next offset to read) known to be committed: the first delivered offset until a
    /// commit succeeds, since the consumer started reading there.
    committed: Option<i64>,
}

/// Tracks, per partition, which delivered offsets are still unsettled so that only a contiguous
/// settled prefix is ever committed (Kafka stores one position per partition: committing past
/// an unsettled record would acknowledge it implicitly and lose it on a crash).
#[derive(Default)]
struct OffsetTracker {
    partitions: HashMap<i32, PartitionOffsets>,
    unsettled_total: usize,
}

impl OffsetTracker {
    /// Records that `offset` of `partition` was handed to a consumer.
    fn deliver(&mut self, partition: i32, offset: i64) {
        let p = self.partitions.entry(partition).or_default();
        if p.unsettled.insert(offset) {
            self.unsettled_total += 1;
        }
        p.committed.get_or_insert(offset);
        p.delivered_through = Some(p.delivered_through.map_or(offset, |d| d.max(offset)));
    }

    /// Records that `offset` was acked or nacked and returns the position to commit, if the
    /// settled prefix advanced beyond what is already committed: the lowest offset still
    /// unsettled, or one past the last delivered record when nothing is outstanding.
    fn settle(&mut self, partition: i32, offset: i64) -> Option<i64> {
        let p = self.partitions.get_mut(&partition)?;
        if p.unsettled.remove(&offset) {
            self.unsettled_total -= 1;
        }
        let position = p
            .unsettled
            .first()
            .copied()
            .or(p.delivered_through.map(|d| d + 1))?;
        p.committed.is_none_or(|c| position > c).then_some(position)
    }

    /// Remembers that `position` was committed for `partition`.
    fn committed(&mut self, partition: i32, position: i64) {
        if let Some(p) = self.partitions.get_mut(&partition) {
            p.committed = Some(position);
        }
    }
}

/// Unsettled deliveries of a channel handle.
#[derive(Default)]
struct Unsettled {
    /// Deliveries by message id, oldest first (the same id may be in flight more than once).
    by_id: HashMap<String, VecDeque<InFlight>>,
    offsets: OffsetTracker,
}

/// Kafka channel.
///
/// ## Invariants
/// - Topic and group names are derived from the creating scope.
/// - A record leaves `in_flight` exactly when it is acked, requeued, dead-lettered or dropped.
pub struct KafkaChannel {
    config: ChannelConfig,
    kafka: KafkaConfig,
    brokers: String,
    topic: String,
    dlq_topic: Option<String>,
    group_id: String,
    producer: FutureProducer,
    consumer: OnceCell<Arc<StreamConsumer>>,
    in_flight: Mutex<Unsettled>,
    /// Serialises commits so a stale position can never overwrite a newer one.
    commit_gate: tokio::sync::Mutex<()>,
    /// Wakes a blocked `receive` when the channel closes.
    close_signal: tokio::sync::Notify,
    telemetry: Arc<ChannelTelemetry>,
    scope_key: String,
    closed: AtomicBool,
}

fn encode(message: &Message) -> Vec<u8> {
    message.encode_to_vec()
}

fn decode(payload: Option<&[u8]>) -> ChannelResult<Message> {
    let payload = payload.ok_or_else(|| {
        ChannelError::SerializationError("Kafka record without payload".to_string())
    })?;
    Message::decode(payload)
        .map_err(|e| ChannelError::SerializationError(format!("Failed to decode message: {e}")))
}

fn backend_error(what: &str, e: impl std::fmt::Display) -> ChannelError {
    ChannelError::BackendError(format!("{what}: {e}"))
}

fn topic_name(scope: &ChannelScope, name: &str) -> ChannelResult<String> {
    let topic = scope.restricted_name(name);
    if topic.len() > MAX_TOPIC_BYTES {
        return Err(ChannelError::InvalidConfiguration(format!(
            "derived Kafka topic is {} bytes; the limit is {MAX_TOPIC_BYTES}",
            topic.len()
        )));
    }
    Ok(topic)
}

fn kafka_settings(config: &ChannelConfig) -> ChannelResult<KafkaConfig> {
    match &config.backend_config {
        Some(channel_config::BackendConfig::Kafka(cfg)) if !cfg.brokers.is_empty() => {
            Ok(cfg.clone())
        }
        Some(channel_config::BackendConfig::Kafka(_)) => Err(ChannelError::InvalidConfiguration(
            "Kafka configuration needs at least one broker".to_string(),
        )),
        _ => Err(ChannelError::InvalidConfiguration(
            "Missing Kafka configuration".to_string(),
        )),
    }
}

fn client_config(brokers: &str) -> ClientConfig {
    let mut cfg = ClientConfig::new();
    cfg.set("bootstrap.servers", brokers);
    cfg
}

fn producer_config(brokers: &str, kafka: &KafkaConfig) -> ClientConfig {
    let mut cfg = client_config(brokers);
    cfg.set("message.timeout.ms", "5000");
    cfg.set(
        "compression.type",
        match kafka.compression() {
            CompressionType::CompressionTypeNone => "none",
            CompressionType::CompressionTypeGzip => "gzip",
            CompressionType::CompressionTypeSnappy => "snappy",
            CompressionType::CompressionTypeLz4 => "lz4",
            CompressionType::CompressionTypeZstd => "zstd",
        },
    );
    cfg.set(
        "acks",
        match kafka.acks() {
            ProducerAcks::ProducerAcksNone => "0",
            ProducerAcks::ProducerAcksLeader => "1",
            ProducerAcks::ProducerAcksAll => "all",
        },
    );
    if let Some(linger) = &kafka.linger_ms {
        let ms = linger.seconds * 1000 + i64::from(linger.nanos / 1_000_000);
        cfg.set("linger.ms", ms.max(0).to_string());
    }
    if kafka.batch_size > 0 {
        cfg.set("batch.size", kafka.batch_size.to_string());
    }
    cfg
}

/// Runs a blocking librdkafka call off the async worker threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> ChannelResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| backend_error("blocking Kafka call failed", e))
}

impl KafkaChannel {
    /// Create a new Kafka channel in `scope`, creating its topics when they do not exist.
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: missing Kafka config or brokers, or a derived
    ///   topic longer than Kafka allows
    /// - [`ChannelError::BackendError`]: producer or topic creation failed
    pub async fn new(scope: &ChannelScope, config: ChannelConfig) -> ChannelResult<Self> {
        scope.validate()?;
        let kafka = kafka_settings(&config)?;
        let brokers = kafka.brokers.join(",");
        let base = if kafka.topic.is_empty() {
            &config.name
        } else {
            &kafka.topic
        };
        let topic = topic_name(scope, base)?;
        let dlq_topic = (config.dlq_enabled && !config.dead_letter_queue.is_empty())
            .then(|| topic_name(scope, &config.dead_letter_queue))
            .transpose()?;
        let producer = producer_config(&brokers, &kafka)
            .create()
            .map_err(|e| backend_error("Failed to create Kafka producer", e))?;
        let group = if kafka.consumer_group.is_empty() {
            scope.key(&format!("channel/{}", config.name))
        } else {
            scope.key(&kafka.consumer_group)
        };
        let channel = Self {
            telemetry: Arc::new(ChannelTelemetry::new(
                config.provider(),
                scope,
                &config.name,
            )),
            scope_key: scope.key(""),
            group_id: group,
            config,
            kafka,
            brokers,
            topic,
            dlq_topic,
            producer,
            consumer: OnceCell::new(),
            in_flight: Mutex::new(Unsettled::default()),
            commit_gate: tokio::sync::Mutex::new(()),
            close_signal: tokio::sync::Notify::new(),
            closed: AtomicBool::new(false),
        };
        channel.ensure_topics().await?;
        Ok(channel)
    }

    async fn ensure_topics(&self) -> ChannelResult<()> {
        let admin: AdminClient<DefaultClientContext> = client_config(&self.brokers)
            .create()
            .map_err(|e| backend_error("Failed to create Kafka admin client", e))?;
        let partitions = self.kafka.partitions.max(1) as i32;
        let replication = self.kafka.replication_factor.max(1) as i32;
        let names: Vec<&str> = std::iter::once(self.topic.as_str())
            .chain(self.dlq_topic.as_deref())
            .collect();
        let topics: Vec<NewTopic> = names
            .iter()
            .map(|name| NewTopic::new(name, partitions, TopicReplication::Fixed(replication)))
            .collect();
        let results = admin
            .create_topics(&topics, &AdminOptions::new())
            .await
            .map_err(|e| backend_error("Failed to create Kafka topics", e))?;
        for result in results {
            match result {
                Ok(_) | Err((_, RDKafkaErrorCode::TopicAlreadyExists)) => {}
                Err((topic, code)) => {
                    return Err(backend_error(
                        &format!("Failed to create topic {topic}"),
                        code,
                    ))
                }
            }
        }
        Ok(())
    }

    fn ensure_open(&self) -> ChannelResult<()> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        Ok(())
    }

    /// The channel's consumer, created on first use and positioned at its committed offsets.
    async fn consumer(&self) -> ChannelResult<&Arc<StreamConsumer>> {
        self.consumer
            .get_or_try_init(|| async {
                let consumer = Arc::new(build_consumer(&self.brokers, &self.group_id, false)?);
                assign_partitions(consumer.clone(), &self.topic, Start::Committed).await?;
                Ok(consumer)
            })
            .await
    }

    /// Produces `message` to `topic` with the given headers and waits for the delivery report.
    async fn produce(
        &self,
        topic: &str,
        message: &Message,
        headers: OwnedHeaders,
    ) -> ChannelResult<()> {
        let payload = encode(message);
        let record = FutureRecord::to(topic)
            .payload(&payload)
            .key(message.partition_key.as_str())
            .headers(headers);
        self.producer
            .send(record, BROKER_TIMEOUT)
            .await
            .map(|_| ())
            .map_err(|(e, _)| backend_error("Failed to send to Kafka", e))
    }

    /// Decodes `record` and tracks it as in flight.
    fn admit(&self, record: &impl KafkaRecord, out: &mut Vec<Message>) {
        match decode(record.payload()) {
            Ok(mut message) => {
                if message.id.is_empty() {
                    message.id = format!("{}:{}", record.partition(), record.offset());
                }
                let delivery = InFlight {
                    partition: record.partition(),
                    offset: record.offset(),
                    delivery_count: message.delivery_count,
                };
                let mut unsettled = self.in_flight.lock().expect("in_flight lock");
                unsettled
                    .offsets
                    .deliver(delivery.partition, delivery.offset);
                unsettled
                    .by_id
                    .entry(message.id.clone())
                    .or_default()
                    .push_back(delivery);
                drop(unsettled);
                out.push(message);
            }
            Err(e) => {
                tracing::warn!(channel = %self.config.name, error = %e, "skipping undecodable Kafka record");
                self.telemetry.failed(ChannelOperation::Receive);
            }
        }
    }

    /// Takes up to `max` records, waiting up to `first_wait` for the first.
    async fn poll(&self, max: u32, first_wait: Duration) -> ChannelResult<Vec<Message>> {
        // Registered before the closed check so a `close` racing with it is not missed.
        let closed = self.close_signal.notified();
        tokio::pin!(closed);
        closed.as_mut().enable();
        self.ensure_open()?;
        let room = MAX_IN_FLIGHT.saturating_sub(
            self.in_flight
                .lock()
                .expect("in_flight lock")
                .offsets
                .unsettled_total,
        );
        if room == 0 {
            return Err(ChannelError::ChannelFull(format!(
                "{}: {MAX_IN_FLIGHT} records are unsettled; ack or nack before receiving more",
                self.config.name
            )));
        }
        let max = max.min(room.min(u32::MAX as usize) as u32);
        let consumer = self.consumer().await?;
        let mut out = Vec::new();
        let first = tokio::select! {
            first = tokio::time::timeout(first_wait, consumer.recv()) => first,
            _ = &mut closed => return Err(ChannelError::ChannelClosed(self.config.name.clone())),
        };
        match first {
            Ok(Ok(record)) => self.admit(&record, &mut out),
            Ok(Err(e)) => return Err(backend_error("Failed to receive from Kafka", e)),
            Err(_) => return Ok(out),
        }
        while out.len() < max as usize {
            match consumer.recv().now_or_never() {
                Some(Ok(record)) => self.admit(&record, &mut out),
                _ => break,
            }
        }
        self.telemetry.received(out.len());
        Ok(out)
    }

    /// The oldest unsettled delivery of `message_id`; it stays tracked until [`Self::settle`].
    fn peek_in_flight(&self, message_id: &str) -> ChannelResult<InFlight> {
        self.in_flight
            .lock()
            .expect("in_flight lock")
            .by_id
            .get(message_id)
            .and_then(|deliveries| deliveries.front().copied())
            .ok_or_else(|| ChannelError::MessageNotFound(message_id.to_string()))
    }

    /// Marks `entry` settled and commits the contiguous settled prefix of its partition, if it
    /// advanced, waiting for the broker off the async worker threads.
    async fn settle(
        &self,
        consumer: &Arc<StreamConsumer>,
        message_id: &str,
        entry: InFlight,
    ) -> ChannelResult<()> {
        let _gate = self.commit_gate.lock().await;
        let position = {
            let mut unsettled = self.in_flight.lock().expect("in_flight lock");
            if let Some(deliveries) = unsettled.by_id.get_mut(message_id) {
                deliveries.pop_front();
                if deliveries.is_empty() {
                    unsettled.by_id.remove(message_id);
                }
            }
            unsettled.offsets.settle(entry.partition, entry.offset)
        };
        let Some(position) = position else {
            return Ok(());
        };
        let mut offsets = TopicPartitionList::new();
        offsets
            .add_partition_offset(&self.topic, entry.partition, Offset::Offset(position))
            .map_err(|e| backend_error("Failed to build offsets", e))?;
        let consumer = consumer.clone();
        blocking(move || consumer.commit(&offsets, CommitMode::Sync))
            .await?
            .map_err(|e| backend_error("Failed to commit offset", e))?;
        self.in_flight
            .lock()
            .expect("in_flight lock")
            .offsets
            .committed(entry.partition, position);
        Ok(())
    }

    /// Reads the record at `entry` again from the broker (a nack needs its body, an ack does
    /// not, so the in-flight table keeps positions only).
    async fn reread(&self, entry: &InFlight) -> ChannelResult<Message> {
        let consumer = Arc::new(build_consumer(&self.brokers, &self.group_id, false)?);
        let mut assignment = TopicPartitionList::new();
        assignment
            .add_partition_offset(&self.topic, entry.partition, Offset::Offset(entry.offset))
            .map_err(|e| backend_error("Failed to build assignment", e))?;
        consumer
            .assign(&assignment)
            .map_err(|e| backend_error("Failed to assign partition", e))?;
        let record = tokio::time::timeout(BROKER_TIMEOUT, consumer.recv())
            .await
            .map_err(|_| backend_error("Failed to re-read record", "timed out"))?
            .map_err(|e| backend_error("Failed to re-read record", e))?;
        if record.offset() != entry.offset {
            return Err(backend_error(
                "Failed to re-read record",
                format!("offset {} is no longer available", entry.offset),
            ));
        }
        let mut message = decode(record.payload())?;
        message.delivery_count = entry.delivery_count;
        Ok(message)
    }

    fn origin_headers(&self, entry: &InFlight, reason: &str) -> OwnedHeaders {
        let partition = entry.partition.to_string();
        let offset = entry.offset.to_string();
        OwnedHeaders::new()
            .insert(Header {
                key: "x-original-topic",
                value: Some(self.topic.as_str()),
            })
            .insert(Header {
                key: "x-original-partition",
                value: Some(partition.as_str()),
            })
            .insert(Header {
                key: "x-original-offset",
                value: Some(offset.as_str()),
            })
            .insert(Header {
                key: "x-dead-letter-reason",
                value: Some(reason),
            })
    }
}

/// Where a manually assigned consumer starts.
enum Start {
    /// The group's committed offset, or the beginning when it has none.
    Committed,
    /// The current end of each partition (only messages produced from now on).
    End,
}

fn build_consumer(
    brokers: &str,
    group_id: &str,
    auto_commit: bool,
) -> ChannelResult<StreamConsumer> {
    client_config(brokers)
        .set("group.id", group_id)
        .set("enable.auto.commit", auto_commit.to_string())
        .set("auto.offset.reset", "earliest")
        .create()
        .map_err(|e| backend_error("Failed to create Kafka consumer", e))
}

/// Assigns every partition of `topic` to `consumer` at the requested start position, off the
/// async worker threads (metadata and offset lookups block).
async fn assign_partitions(
    consumer: Arc<StreamConsumer>,
    topic: &str,
    start: Start,
) -> ChannelResult<()> {
    let topic = topic.to_string();
    blocking(move || assign_blocking(&consumer, &topic, start)).await?
}

fn assign_blocking(consumer: &StreamConsumer, topic: &str, start: Start) -> ChannelResult<()> {
    let metadata = consumer
        .fetch_metadata(Some(topic), BROKER_TIMEOUT)
        .map_err(|e| backend_error("Failed to fetch Kafka metadata", e))?;
    let mut partitions = TopicPartitionList::new();
    for t in metadata.topics().iter().filter(|t| t.name() == topic) {
        for p in t.partitions() {
            partitions.add_partition(topic, p.id());
        }
    }
    let positions = match start {
        Start::Committed => consumer
            .committed_offsets(partitions, BROKER_TIMEOUT)
            .map_err(|e| backend_error("Failed to read committed offsets", e))?,
        Start::End => end_offsets(consumer, topic, &partitions)?,
    };
    let mut assignment = TopicPartitionList::new();
    for e in positions.elements() {
        let offset = match (&start, e.offset()) {
            (Start::Committed, Offset::Offset(o)) => Offset::Offset(o),
            (Start::Committed, _) => Offset::Beginning,
            (Start::End, other) => other,
        };
        assignment
            .add_partition_offset(topic, e.partition(), offset)
            .map_err(|e| backend_error("Failed to build assignment", e))?;
    }
    consumer
        .assign(&assignment)
        .map_err(|e| backend_error("Failed to assign partitions", e))
}

fn end_offsets(
    consumer: &StreamConsumer,
    topic: &str,
    partitions: &TopicPartitionList,
) -> ChannelResult<TopicPartitionList> {
    let mut ends = TopicPartitionList::new();
    for e in partitions.elements() {
        let (_, high) = consumer
            .fetch_watermarks(topic, e.partition(), BROKER_TIMEOUT)
            .map_err(|e| backend_error("Failed to fetch watermarks", e))?;
        ends.add_partition_offset(topic, e.partition(), Offset::Offset(high))
            .map_err(|e| backend_error("Failed to build offsets", e))?;
    }
    Ok(ends)
}

#[async_trait]
impl Channel for KafkaChannel {
    async fn send(&self, message: Message) -> ChannelResult<String> {
        self.ensure_open()?;
        let start = Instant::now();
        match self
            .produce(&self.topic, &message, OwnedHeaders::new())
            .await
        {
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

    /// Waits up to five seconds for the first record; an empty batch means none arrived.
    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.poll(max_messages, RECEIVE_WAIT).await
    }

    /// Waits one broker fetch (one second at most) for the first record.
    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.poll(max_messages, TRY_RECEIVE_WAIT).await
    }

    /// Without a `consumer_group` every subscriber is independent and sees only records produced
    /// after it subscribed; with one, the group's committed offsets are used and advanced.
    async fn subscribe(
        &self,
        consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>> {
        self.ensure_open()?;
        let (group, start, auto_commit) = match consumer_group {
            Some(g) => (format!("{}{}", self.scope_key, g), Start::Committed, true),
            None => (
                format!("{}sub/{}", self.scope_key, ulid::Ulid::new()),
                Start::End,
                false,
            ),
        };
        let consumer = Arc::new(build_consumer(&self.brokers, &group, auto_commit)?);
        assign_partitions(consumer.clone(), &self.topic, start).await?;
        let telemetry = self.telemetry.clone();
        let stream = async_stream::stream! {
            loop {
                let Ok(record) = consumer.recv().await else { break };
                match decode(record.payload()) {
                    Ok(message) => {
                        telemetry.received(1);
                        yield message;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "skipping undecodable Kafka record");
                        telemetry.failed(ChannelOperation::Receive);
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }

    /// Produces to the topic; the count is the number of records written (one), since Kafka
    /// consumers are decoupled from producers.
    async fn publish(&self, message: Message) -> ChannelResult<u32> {
        self.send(message).await?;
        Ok(1)
    }

    async fn ack(&self, message_id: &str) -> ChannelResult<()> {
        let entry = self.peek_in_flight(message_id)?;
        let consumer = self.consumer().await?;
        self.settle(consumer, message_id, entry)
            .await
            .inspect_err(|_| self.telemetry.failed(ChannelOperation::Ack))?;
        self.telemetry.acked(message_id);
        Ok(())
    }

    async fn nack(
        &self,
        message_id: &str,
        requeue: bool,
        _delay: Option<Duration>,
    ) -> ChannelResult<()> {
        let entry = self.peek_in_flight(message_id)?;
        let consumer = self.consumer().await?;
        let delivered = entry.delivery_count;
        if requeue && delivered < max_retries_from_config(&self.config) {
            let mut copy = self.reread(&entry).await?;
            copy.delivery_count = delivered + 1;
            self.produce(&self.topic, &copy, OwnedHeaders::new())
                .await?;
            self.telemetry
                .nacked(message_id, ChannelOutcome::Requeued, copy.delivery_count);
        } else if let Some(dlq) = &self.dlq_topic {
            let reason = if requeue {
                "max_retries_exceeded"
            } else {
                "rejected"
            };
            let message = self.reread(&entry).await?;
            self.produce(dlq, &message, self.origin_headers(&entry, reason))
                .await?;
            self.telemetry
                .dead_lettered(message_id, delivered + 1, reason);
        } else {
            self.telemetry
                .nacked(message_id, ChannelOutcome::Dropped, delivered + 1);
        }
        self.settle(consumer, message_id, entry).await
    }

    /// This backend has no deferral to clear.
    async fn expedite(&self) -> ChannelResult<u64> {
        Err(ChannelError::NotSupported("expedite".to_string()))
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        let in_flight = self
            .in_flight
            .lock()
            .expect("in_flight lock")
            .offsets
            .unsettled_total;
        Ok(self.telemetry.snapshot(in_flight as u64))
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
    use crate::conformance::{self, Fixture, Options};
    use plexspaces_proto::channel::v1::ChannelProvider;

    fn config(brokers: &str) -> ChannelConfig {
        ChannelConfig {
            name: "orders".to_string(),
            provider: ChannelProvider::ChannelProviderKafka as i32,
            backend_config: Some(channel_config::BackendConfig::Kafka(KafkaConfig {
                brokers: brokers
                    .split(',')
                    .filter(|b| !b.is_empty())
                    .map(str::to_string)
                    .collect(),
                acks: ProducerAcks::ProducerAcksAll as i32,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[test]
    fn the_offset_tracker_commits_only_the_contiguous_settled_prefix() {
        let mut t = OffsetTracker::default();
        for offset in 4..=7 {
            t.deliver(0, offset);
        }
        // 6 and 7 settle first: 4 and 5 are still outstanding, so nothing may be committed.
        assert_eq!(t.settle(0, 7), None);
        assert_eq!(t.settle(0, 6), None);
        // 5 settles: 4 is still the lowest unsettled offset, so the position stays at 4.
        assert_eq!(t.settle(0, 5), None);
        // 4 settles: everything delivered is settled, so commit one past the last record (8).
        assert_eq!(t.settle(0, 4), Some(8));
        t.committed(0, 8);
        assert_eq!(t.unsettled_total, 0);
    }

    #[test]
    fn the_offset_tracker_keeps_partitions_apart_and_never_commits_backwards() {
        let mut t = OffsetTracker::default();
        t.deliver(0, 0);
        t.deliver(1, 0);
        t.deliver(1, 1);
        assert_eq!(t.settle(1, 1), None);
        assert_eq!(
            t.settle(0, 0),
            Some(1),
            "partition 0 is independent of partition 1"
        );
        t.committed(0, 1);
        assert_eq!(t.settle(1, 0), Some(2));
        t.committed(1, 2);
        // A repeated settle of an old offset cannot move the position back.
        assert_eq!(t.settle(1, 0), None);
        assert_eq!(t.settle(9, 0), None, "unknown partition");
        t.deliver(0, 5);
        assert_eq!(t.settle(0, 5), Some(6));
    }

    #[test]
    fn a_failed_commit_is_retried_by_the_next_settle() {
        let mut t = OffsetTracker::default();
        t.deliver(0, 0);
        t.deliver(0, 1);
        assert_eq!(t.settle(0, 0), Some(1));
        // The broker rejected the commit, so `committed` was not called: settling the next
        // record commits the whole prefix.
        assert_eq!(t.settle(0, 1), Some(2));
    }

    #[test]
    fn missing_or_empty_broker_config_is_rejected() {
        assert!(matches!(
            kafka_settings(&config("")),
            Err(ChannelError::InvalidConfiguration(_))
        ));
        let mut cfg = config("b:9092");
        cfg.backend_config = None;
        assert!(matches!(
            kafka_settings(&cfg),
            Err(ChannelError::InvalidConfiguration(_))
        ));
        assert!(kafka_settings(&config("b:9092")).is_ok());
    }

    #[test]
    fn topics_are_scoped_legal_and_length_checked() {
        let a = topic_name(&ChannelScope::new("tenant-a", "ns"), "orders").unwrap();
        let b = topic_name(&ChannelScope::new("tenant-b", "ns"), "orders").unwrap();
        assert_ne!(a, b);
        assert_eq!(a, "tenant-a.ns.orders");
        let long = "x".repeat(300);
        assert!(matches!(
            topic_name(&ChannelScope::new("t", "n"), &long),
            Err(ChannelError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn message_round_trips_every_field() {
        let message = Message {
            id: "id".into(),
            payload: b"body".to_vec(),
            partition_key: "p".into(),
            delivery_count: 3,
            headers: [("h".to_string(), "v".to_string())].into(),
            ..Default::default()
        };
        assert_eq!(decode(Some(&encode(&message))).unwrap(), message);
        assert!(matches!(
            decode(None),
            Err(ChannelError::SerializationError(m)) if m == "Kafka record without payload"
        ));
        assert!(matches!(
            decode(Some(&[0xff, 0xff])),
            Err(ChannelError::SerializationError(m)) if m.starts_with("Failed to decode message")
        ));
    }

    #[test]
    fn producer_settings_follow_the_config() {
        let kafka = KafkaConfig {
            acks: ProducerAcks::ProducerAcksLeader as i32,
            compression: CompressionType::CompressionTypeZstd as i32,
            batch_size: 4096,
            ..Default::default()
        };
        let cfg = producer_config("b:9092", &kafka);
        assert_eq!(cfg.get("acks"), Some("1"));
        assert_eq!(cfg.get("compression.type"), Some("zstd"));
        assert_eq!(cfg.get("batch.size"), Some("4096"));
    }

    fn brokers() -> String {
        std::env::var("PLEXSPACES_TEST_KAFKA_BROKERS")
            .unwrap_or_else(|_| "127.0.0.1:59092".to_string())
    }

    struct KafkaFixture;

    #[async_trait]
    impl Fixture for KafkaFixture {
        fn provider(&self) -> ChannelProvider {
            ChannelProvider::ChannelProviderKafka
        }

        async fn open(
            &self,
            scope: &ChannelScope,
            name: &str,
            options: &Options,
        ) -> Arc<dyn Channel> {
            let mut cfg = config(&brokers());
            cfg.name = name.to_string();
            if let Some(dlq) = &options.dead_letter_queue {
                cfg.dlq_enabled = true;
                cfg.dead_letter_queue = dlq.clone();
            }
            // Kafka has no visibility timeout (see the module docs), so that option is unused.
            if let Some(attempts) = options.max_retries {
                cfg.retry_policy = Some(plexspaces_proto::common::v1::RetryPolicy {
                    max_attempts: attempts,
                    ..Default::default()
                });
            }
            Arc::new(
                KafkaChannel::new(scope, cfg)
                    .await
                    .expect("connect to Kafka"),
            )
        }

        async fn dead_lettered(
            &self,
            scope: &ChannelScope,
            name: &str,
            channel: &dyn Channel,
        ) -> usize {
            let dlq = topic_name(scope, &channel.get_config().dead_letter_queue).unwrap();
            let _ = name;
            let consumer =
                build_consumer(&brokers(), &format!("probe-{}", ulid::Ulid::new()), false).unwrap();
            let meta = consumer.fetch_metadata(Some(&dlq), BROKER_TIMEOUT).unwrap();
            let mut count = 0;
            for t in meta.topics().iter().filter(|t| t.name() == dlq) {
                for p in t.partitions() {
                    let (low, high) = consumer
                        .fetch_watermarks(&dlq, p.id(), BROKER_TIMEOUT)
                        .unwrap();
                    count += (high - low) as usize;
                }
            }
            count
        }
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker (PLEXSPACES_TEST_KAFKA_BROKERS, default 127.0.0.1:59092)"]
    async fn kafka_conforms_to_the_channel_contract() {
        conformance::run_all(&KafkaFixture).await;
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker (PLEXSPACES_TEST_KAFKA_BROKERS, default 127.0.0.1:59092)"]
    async fn ack_of_an_unknown_message_is_not_found() {
        let channel = KafkaFixture
            .open(
                &ChannelScope::new("t", "ns"),
                "unknown-ack",
                &Options::default(),
            )
            .await;
        assert!(matches!(
            channel.ack("nope").await,
            Err(ChannelError::MessageNotFound(_))
        ));
    }

    async fn collect(channel: &dyn Channel, count: usize) -> Vec<Message> {
        let mut got = Vec::new();
        while got.len() < count {
            got.extend(channel.receive(count as u32).await.expect("receive"));
        }
        got
    }

    #[tokio::test]
    #[ignore = "needs a Kafka broker (PLEXSPACES_TEST_KAFKA_BROKERS, default 127.0.0.1:59092)"]
    async fn ack_commits_and_unacked_records_return_when_the_channel_is_reopened() {
        let (scope, name) = (
            ChannelScope::new("t", "ns"),
            format!("restart-{}", ulid::Ulid::new()),
        );
        let first = KafkaFixture.open(&scope, &name, &Options::default()).await;
        for payload in ["m1", "m2"] {
            first
                .send(Message {
                    id: payload.into(),
                    payload: payload.into(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        let received = collect(first.as_ref(), 2).await;
        assert_eq!(received[0].payload, b"m1");
        first.ack(&received[0].id).await.unwrap();
        drop(first);

        let restarted = KafkaFixture.open(&scope, &name, &Options::default()).await;
        let redelivered = collect(restarted.as_ref(), 1).await;
        assert_eq!(
            redelivered[0].payload, b"m2",
            "the acked record is gone, the unacked one is back"
        );
        restarted.ack(&redelivered[0].id).await.unwrap();
    }
}
