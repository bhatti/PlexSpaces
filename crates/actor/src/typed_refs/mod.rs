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

//! Typed wrappers around [`ActorRef`](crate::ActorRef), one per behavior kind, so callers do
//! not build [`Message`](crate::Message) values by hand.
//!
//! - [`GenServerRef`]: `call` (request-reply) and `cast` (fire-and-forget).
//! - [`FsmRef`]: state transitions and state queries.
//! - [`EventRef`]: fire-and-forget events.
//! - [`WorkflowRef`]: `run`, `signal` and `query` on a durable workflow.
//!
//! Each method takes the caller's `RequestContext`, serializes the payload as JSON, and sets
//! `message_type` to the operation name (FSM and workflow add a prefix such as `fsm_event:` or
//! `workflow_signal:`). Calls that wait use `ask` with a default timeout and have a
//! `*_with_timeout` variant. Each ref has its own error enum.
//!
//! ```ignore
//! let result: Response = server.call(&ctx, "process", &request).await?;
//! server.cast(&ctx, "log", &data).await?;
//! fsm.transition(&ctx, "submit", &order).await?;
//! let state: State = fsm.query_state(&ctx).await?;
//! logger.emit(&ctx, "user_login", &event).await?;
//! let out: Output = workflow.run(&ctx, &input).await?;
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
