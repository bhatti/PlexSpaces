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

//! `ActorRef`: the cloneable handle you use to send messages to an actor, local or remote.
//!
//! Callers hold an `ActorRef` instead of the actor; the same `tell`/`ask` calls work wherever
//! the actor runs. Refs are created by the node when an actor is spawned or looked up, and the
//! `ActorRegistry` and supervisors hold them too.
//!
//! ## Tell and ask
//! - `tell`: fire-and-forget. Returns once the message is queued (local) or handed to the
//!   registry (remote or passivated actor).
//! - `ask`: request-reply with a timeout. It registers a one-shot channel in `PendingAsks`
//!   keyed by a ULID correlation id and sets `sender_id` to a virtual temporary-sender id (`ask_<correlation id>`), so no
//!   actor or mailbox is created per ask. The target answers with `ctx.send_reply()`; the
//!   registry sees the temporary-sender receiver, calls `PendingAsks::resolve()` and wakes the
//!   waiting `ask`. On timeout the entry is cancelled. See `pending_asks`.
//!
//! ## Where a send goes
//! - `Local`: `tell` enqueues straight into the actor's mailbox. A full or closed mailbox is
//!   reported as `MailboxFull` or `ActorStopping`.
//! - `Routed` (a passivated virtual actor with no live mailbox) and `Remote`: go through
//!   `ActorRegistry::tell`, which activates the actor or forwards to its node over gRPC.
//! - `ask` always goes through `ActorRegistry::ask`.
//!
//! ## Invariants
//! - Every `tell`/`ask` is checked against the caller's `RequestContext` (tenant, namespace
//!   grant, actor visibility) before anything is sent.
//! - A ref holds the registry weakly (the registry owns the refs, so a strong pointer would be
//!   a cycle). After the registry is dropped, sends fail with `SendFailed`.
//! - Refs are `Send + Sync`; cloning is cheap.
//!
//! ## Errors
//! See [`ActorRefError`]. The ones callers act on: `MailboxFull` (back off for
//! `retry_after_ms`), `ActorStopping` / `ActorTerminated` (the actor is gone or draining; a
//! supervisor may restart it) and `Timeout` (an `ask` got no reply in time).
//!
//! ```rust,ignore
//! // `actor_ref` comes from a spawn helper or the registry.
//! actor_ref.tell(&ctx, message).await?;
//! let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
//! ```
//!
//! ## Module map
//! - `error`: [`ActorRefError`].
//! - `reference`: the [`ActorRef`] struct, constructors and accessors.
//! - `tell`: fire-and-forget delivery (local mailbox or remote through the registry).
//! - `ask`: request-reply through the registry's pending-ask table.
//! - `message_sender`: the [`MessageSender`](crate::MessageSender) implementation.
//! - `request_id`: the `req-` message id convention shared by tell and ask.

mod ask;
mod error;
mod message_sender;
mod reference;
mod request_id;
pub(crate) use request_id::{mark_id, prefixed_ulid};
mod tell;

#[cfg(test)]
mod tests;

pub use error::{ActorRefError, ROUTING_FAILURE_REASONS};
pub use reference::ActorRef;
