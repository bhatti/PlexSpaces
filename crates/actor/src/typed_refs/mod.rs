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

//! High-level typed actor references for OTP-style behaviors
//!
//! ## Purpose
//! Provides typed wrappers around [`ActorRef`](crate::ActorRef) for each behavior pattern:
//! - [`WorkflowRef`]: Durable workflow operations (run/signal/query)
//! - [`GenServerRef`]: Request-reply (call/cast) operations
//! - [`FsmRef`]: State machine transitions and queries
//! - [`EventRef`]: Fire-and-forget event emission
//!
//! ## Design Philosophy
//! These wrappers eliminate manual [`Message`](crate::Message) construction and provide:
//! - **Typed API**: Generic methods with automatic serialization
//! - **Clean Syntax**: `server.call("op", &req)` instead of manual Message
//! - **Per-operation timeouts**: Each method has sensible defaults with `*_with_timeout` variants
//! - **Consistent Error Handling**: Each ref type has its own error enum
//!
//! ## Example
//! ```ignore
//! use plexspaces_actor::{WorkflowRef, GenServerRef, FsmRef, EventRef};
//!
//! // Workflow: durable execution
//! let result: Output = workflow.run(&input).await?;
//! workflow.signal("approve", &data).await?;
//! let status: Status = workflow.query("status").await?;
//!
//! // GenServer: request-reply
//! let result: Response = server.call("process", &request).await?;
//! server.cast("log", &data).await?;
//!
//! // FSM: state transitions
//! fsm.transition("submit", &order).await?;
//! let state: State = fsm.query_state().await?;
//!
//! // Event: fire-and-forget
//! logger.emit("user_login", &event).await?;
//! ```
//!
//! ## Module map
//! - `timeouts`: default timeouts.
//! - `errors`: one error enum per reference type.
//! - `genserver`, `fsm`, `event`, `workflow`: the typed references.

mod errors;
mod event;
mod fsm;
mod genserver;
mod timeouts;
mod workflow;

#[cfg(test)]
mod tests;

pub use errors::{EventError, FsmError, GenServerError, WorkflowRefError};
pub use event::EventRef;
pub use fsm::FsmRef;
pub use genserver::GenServerRef;
pub use timeouts::{
    DEFAULT_CALL_TIMEOUT, DEFAULT_FSM_TIMEOUT, DEFAULT_OPERATION_TIMEOUT, DEFAULT_RUN_TIMEOUT,
};
pub use workflow::WorkflowRef;
