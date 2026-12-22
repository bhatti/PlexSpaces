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

//! Actor mailboxes for PlexSpaces (feature `mailbox`).
//!
//! Every actor owns one [`Mailbox`] (sender half, shared) and one [`MailboxReceiver`] (consumer
//! half, owned by the actor task). Data messages flow through a bounded, ordered queue
//! (FIFO, LIFO, priority, or random) with configurable backpressure (`Error`, `DropOldest`,
//! `DropNewest`); control messages (`message_type` starting with `__`) use a separate lane that
//! is never back-pressured and is always read first.
//!
//! ## Module map
//! | Module | Responsibility |
//! |--------|----------------|
//! | `sender` | `Mailbox`, the sender half: enqueue pipeline, ack/nack, shutdown |
//! | `receiver` | Consumer half: ctrl-first dequeue |
//! | `queue` | Bounded ordered queue with atomic admission |
//! | `ordering` | Dequeue-order storage and the priority scale |
//! | `backpressure` | Full-queue policy decision |
//! | `config` | Proto defaults and validated runtime settings |
//! | `persistence` | What backs a mailbox; the persistence rule and outcome table |
//! | `durable` | Writer and pump tasks: at-least-once delivery for persistent backends |
//! | `dedup`, `tracked` | Idempotency claim / peek / complete / abort around the node store, keyed per mailbox |
//! | `metrics`, `stats` | Bounded-label counters and the observability snapshot |
//! | `message` | `new_message`, EXIT and TTL helpers |
//! | `error` | [`MailboxError`] |
//! | `builder` | [`MailboxBuilder`] fluent construction |
//! | `in_memory_idempotency_store`, `sqlite_idempotency_store` | [`IdempotencyStore`] backends |
//! | `idempotency_config` | `create_idempotency_store`: an actor's opt-in store from `IdempotencyConfig` (none by default) |
//!
//! [`IdempotencyStore`]: plexspaces_service_traits::IdempotencyStore

mod backpressure;
mod builder;
mod config;
mod dedup;
mod durable;
mod error;
mod idempotency_config;
pub mod in_memory_idempotency_store;
mod message;
mod metrics;
mod ordering;
mod persistence;
mod queue;
mod receiver;
mod sender;
#[cfg(feature = "mailbox-sqlite")]
pub mod sqlite_idempotency_store;
mod stats;
mod tracked;

#[cfg(test)]
mod idempotency_conformance;

pub use builder::MailboxBuilder;
pub use config::mailbox_config_default;
pub use dedup::idempotency_store_key;
pub use error::MailboxError;
pub use idempotency_config::create_idempotency_store;
pub use in_memory_idempotency_store::InMemoryIdempotencyStore;
pub use message::{get_ttl, is_exit, is_expired, new_message, try_parse_exit};
pub use ordering::{priority_from_int, priority_to_int};
pub use receiver::MailboxReceiver;
pub use sender::Mailbox;
#[cfg(feature = "mailbox-sqlite")]
pub use sqlite_idempotency_store::SqliteIdempotencyStore;
pub use stats::MailboxObservabilityStats;

// Proto types that appear in this crate's public API.
pub use plexspaces_proto::common::v1::Message;
pub use plexspaces_proto::mailbox::v1::{
    MailboxConfig, MailboxError as MailboxErrorProto, MessagePriority, OrderingStrategy,
};
pub use plexspaces_proto::v1::common::{BackpressureStrategy, ConflictResolutionPolicy};
