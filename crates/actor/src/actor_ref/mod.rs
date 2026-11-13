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

//! ActorRef - Type-safe reference to an actor for message passing
//!
//! ## Purpose
//! ActorRef is a lightweight, cloneable handle to an actor that enables location-transparent
//! message passing. It abstracts away the details of message delivery (local vs remote), providing
//! a unified interface for the "tell" pattern (fire-and-forget messaging).
//!
//! ## Design Philosophy
//! Following the Erlang/Akka pattern, ActorRef provides:
//! - **Location Transparency**: Same API for local and remote actors
//! - **Cheap Cloning**: ActorRef can be freely cloned (just a channel sender)
//! - **Type Safety**: Strongly typed actor IDs prevent addressing errors
//! - **Async-First**: Built on Tokio for efficient async message passing
//!
//! ## Key Concepts
//!
//! ### Tell vs Ask
//! - **tell()**: Fire-and-forget (async, no response expected)
//!   - Use for: Notifications, commands, one-way messages
//!   - Returns: Immediately after enqueueing
//!   - Example: Logging, metrics, state updates
//!
//! - **ask()**: Request-reply (async, waits for response)
//!   - Use for: Queries, RPC-style calls
//!   - Returns: After actor processes and responds
//!   - Example: Get state, compute value
//!
//! ### Ask Pattern Reply Routing
//!
//! `ask()` uses `PendingAsks` — a DashMap of ULID-keyed oneshot channels. No actor object or
//! mailbox is created per ask.
//!
//! Reply routing flow:
//! 1. **Request Phase**: `ask()` generates a ULID correlation_id and registers a oneshot channel
//!    in `PendingAsks`. A virtual temporary-sender `ActorId` carries the correlation_id in its name.
//! 2. **Routing Phase**: The request is dispatched to the target actor's mailbox.
//! 3. **Delivery Phase**: `dispatch_local_message` intercepts the reply by checking
//!    `ActorId::is_temporary_sender()` on the receiver_id, then calls `PendingAsks::resolve()`.
//! 4. **Waiting Phase**: `ask()` awaits the oneshot receiver and returns the reply.
//!
//! ### Local vs Remote
//! - **Local**: Same process, same memory space
//!   - Delivery: Direct mailbox send (a passivated virtual actor is reached through the
//!     registry, which activates it first)
//!   - Latency: Microseconds
//!   - Failure: Mailbox closed = actor terminated
//!
//! - **Remote**: Different process/machine
//!   - Delivery: Network (gRPC, TCP)
//!   - Latency: Milliseconds
//!   - Failure: Network errors, timeouts
//!
//! ## Architecture Integration
//!
//! ActorRef integrates with PlexSpaces core components:
//! - **ActorRegistry**: Resolves actor IDs to ActorRefs (like DNS for actors)
//! - **Mailbox**: a local ActorRef sends into the actor's mailbox
//! - **Supervision**: Supervisors hold ActorRefs to children
//!
//! ### Routing Architecture
//!
//! ActorRef uses a single unified routing path for all message delivery:
//!
//! - **Local tell()**: Direct mailbox delivery
//!   - `ActorRefInner::Local` → `mailbox.send(message)`
//!
//! - **Routed tell()** (passivated virtual actor) and **remote tell()**: delegate to
//!   `ActorRegistry::tell()`, which activates the actor or forwards to its node
//!
//! - **ask()**: Delegates to `ActorRegistry::ask()` (registers oneshot channel in `PendingAsks`)
//!   - Local: direct mailbox dispatch; reply intercepted by `dispatch_local_message`
//!   - Remote: via gRPC `AskReply` (no `PendingAsks` entry created)
//!
//! **ActorService's Role:**
//! - **gRPC Gateway**: Receives external gRPC requests and routes them into the local node
//! - **All Routing**: Routes messages via `ActorRegistry::tell()`/`ask()`
//!
//! ## Examples
//!
//! ### Basic Fire-and-Forget (Tell)
//! ```rust,ignore
//! use plexspaces_actor::{ActorRef, Message};
//!
//! // Get actor reference (from registry or creation)
//! let actor_ref: ActorRef = registry.get("my-actor").await?;
//!
//! // Send message (fire-and-forget)
//! let message = create_test_message(b"hello".to_vec());
//! actor_ref.tell(&ctx, message).await?;
//! // Returns immediately, actor processes asynchronously
//!
//! // Request-reply (ask pattern)
//! let request = create_test_message(b"get_state".to_vec());
//! let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
//! // Returns after actor processes and responds
//! ```
//!
//!
//! ### Location Transparency
//! ```rust,ignore
//! // Local actor
//! let local_ref = ActorRef::local(id, "tenant", "ns", mailbox, registry.clone(), visibility);
//! local_ref.tell(&ctx, message1).await?;  // Fast (microseconds)
//!
//! // Remote actor (same API!)
//! // The ActorRegistry routes remote sends (gRPC client caching and node address lookup)
//! let remote_ref = ActorRef::remote("actor-2@node-2", "tenant", "ns", "node-2", registry, visibility);
//! remote_ref.tell(&ctx, message2).await?;  // Slower (network), but same code
//! ```
//!
//! ### Cloning for Multi-Threaded Access
//! ```rust,ignore
//! let actor_ref = registry.get("counter").await?;
//!
//! // Spawn 10 tasks, each increments the counter
//! let mut handles = vec![];
//! for i in 0..10 {
//!     let ref_clone = actor_ref.clone();  // Cheap clone
//!     let handle = tokio::spawn(async move {
//!         let msg = create_test_message(format!("increment-{}", i).into_bytes());
//!         ref_clone.tell(&ctx, msg).await
//!     });
//!     handles.push(handle);
//! }
//!
//! // Wait for all
//! for handle in handles {
//!     handle.await??;
//! }
//! ```
//!
//! ## Error Handling
//!
//! ActorRef operations can fail for several reasons:
//!
//! ### MailboxFull
//! - **Cause**: Bounded mailbox capacity exceeded
//! - **Action**: Retry later, apply backpressure, or increase capacity
//! - **Prevention**: Use unbounded mailbox OR flow control
//!
//! ### ActorTerminated
//! - **Cause**: Actor stopped, channel closed
//! - **Action**: Check if actor should be restarted (supervision)
//! - **Prevention**: Supervision trees ensure actors auto-restart
//!
//! ### SendFailed
//! - **Cause**: Generic send error (network, serialization)
//! - **Action**: Log error, retry with backoff
//! - **Prevention**: Retry policies, circuit breakers
//!
//! ### Timeout (ask pattern)
//! - **Cause**: Actor didn't respond within deadline
//! - **Action**: Retry, fail-fast, or use default value
//! - **Prevention**: Realistic timeouts, actor health monitoring
//!
//! ## Performance Characteristics
//!
//! - **Clone**: O(1) - Just clones an Arc internally
//! - **tell()**: O(1) - Enqueue to channel (bounded SPSC queue)
//! - **Memory**: ~48 bytes (ActorId + Sender + Location)
//!
//! ## Design Decisions
//!
//! ### Why separate Local and Remote variants?
//! - **Optimization**: Local actors can use faster in-memory channels
//! - **Transparency**: Caller doesn't need to know (same API)
//! - **Future**: Remote variant can optimize for network (batching, compression)
//!
//! ### Ask Pattern Implementation
//! - **Implemented**: ask() pattern with correlation IDs, timeouts, and reply routing
//! - **Local actors**: Uses reply mailbox for correlation_id matching
//! - **Remote actors**: Uses ask-style remote delivery
//! - **No ActorContext required**: ActorRef is self-contained
//!
//! ### Why not type-safe messages (generics)?
//! - **Flexibility**: Actors handle multiple message types
//! - **Dynamic**: Actor types can change (facets added/removed)
//! - **Simplicity**: Avoid complex trait bounds
//! - **Future**: Consider typed ActorRef<M: Message> for specific use cases
//!
//! ## Comparison to Other Actor Systems
//!
//! | Feature | PlexSpaces ActorRef | Akka ActorRef | Erlang PID |
//! |---------|---------------------|---------------|------------|
//! | **Cloneable** | Yes | Yes | Yes (copy) |
//! | **Location transparency** | Yes | Yes | Yes |
//! | **Type-safe messages** | No (bytes) | Partial | No (any) |
//! | **ask() pattern** | Yes | Yes | Yes (!) |
//! | **Network-aware** | Yes | Yes | Yes |
//! | **Supervision** | Yes | Yes | Yes |
//!
//! ## Thread Safety
//!
//! ActorRef is `Send + Sync`, safe to share across threads:
//! - Cloning is cheap (Arc internally)
//! - A local send is a mailbox enqueue
//! - The only mutable state is the registration metadata, behind one shared lock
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
mod tell;

#[cfg(test)]
mod tests;

pub use error::{ActorRefError, ROUTING_FAILURE_REASONS};
pub use reference::ActorRef;
