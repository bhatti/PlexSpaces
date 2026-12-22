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

//! PlexSpaces host function bindings for WASM components
//!
//! This module implements the plexspaces host interfaces using wasmtime::component::bindgen!

#[cfg(feature = "component-model")]
use crate::HostFunctions;
use plexspaces_actor::{ActorId, RequestContext, RequestContextExt};
use std::sync::Arc;
use wasmtime::Result as WasmtimeResult;

use crate::channel_metrics::{self, ChannelOperation, ChannelOutcome, ACK_UNSUPPORTED};

// Note: bindgen! macro generates types under plexspaces::actor::registry
// These are used in conversion functions below

/// Structured WIT `actor-error` text: JSON `{"code","message","details"}`. A JSON string rather
/// than a WIT record because componentize-py does not handle complex variant types well.
#[cfg(feature = "component-model")]
fn make_actor_error(code: &str, message: impl Into<String>) -> String {
    let msg = message.into();
    // Simple JSON format - no external dependencies needed
    format!(
        r#"{{"code":"{}","message":"{}"}}"#,
        code,
        msg.replace('"', "\\\"")
    )
}

/// The `actor-error` code a guest sees for a failed channel call.
///
/// A full channel is `resource-exhausted` and an expired wait is `timeout`, so a guest can retry
/// or back off; a rejected message or a closed channel is not retryable and says so; everything
/// else is `internal`.
#[cfg(feature = "component-model")]
pub(crate) fn channel_error_code(
    code: plexspaces_proto::channel::v1::ChannelErrorCode,
) -> &'static str {
    use plexspaces_proto::channel::v1::ChannelErrorCode as Code;
    match code {
        Code::ChannelErrorFull => "resource-exhausted",
        Code::ChannelErrorTimeout => "timeout",
        Code::ChannelErrorPayloadTooLarge | Code::ChannelErrorInvalidConfiguration => {
            "invalid-message"
        }
        Code::ChannelErrorClosed => "delivery-failed",
        Code::ChannelErrorNotSupported => "not-supported",
        _ => "internal",
    }
}

/// The `actor-error` code a guest sees for a failed tell or ask: backpressure is
/// `resource-exhausted` (retry later), so a guest can tell it from a fault.
#[cfg(feature = "component-model")]
fn send_error_code(error: &crate::host_functions::GuestSendError) -> &'static str {
    use crate::host_functions::SendErrorKind;
    match error.kind {
        SendErrorKind::ResourceExhausted => "resource-exhausted",
        SendErrorKind::Timeout => "timeout",
        SendErrorKind::ActorNotFound => "actor-not-found",
        SendErrorKind::Internal => "internal",
    }
}

/// Longest prefix of guest-supplied text that is written to logs.
#[cfg(feature = "component-model")]
const MAX_LOGGED_GUEST_CHARS: usize = 64;

/// `text` cut to [`MAX_LOGGED_GUEST_CHARS`] characters, for logging guest-controlled strings.
#[cfg(feature = "component-model")]
fn truncated_for_log(text: &str) -> &str {
    match text.char_indices().nth(MAX_LOGGED_GUEST_CHARS) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

#[cfg(feature = "component-model")]
/// Host implementation for plexspaces host interfaces
///
/// This struct holds the state needed to implement plexspaces host functions.
pub struct PlexspacesHost {
    /// Actor ID of the component instance
    pub actor_id: ActorId,

    /// Host functions implementation
    pub host_functions: Arc<HostFunctions>,
}

#[cfg(feature = "component-model")]
impl PlexspacesHost {
    /// Binds the actor's identity and node services to the host.
    pub fn new(actor_id: ActorId, host_functions: Arc<HostFunctions>) -> Self {
        Self {
            actor_id,
            host_functions,
        }
    }
}

// Generate bindings from WIT files using bindgen! macro
// Path is relative to Cargo.toml (crates/wasm-runtime/)
// This generates the plexspaces::actor::* module with all WIT types
// The bindgen macro generates types like PlexspacesActor, plexspaces::actor::registry::ObjectType, etc.
// Every host impl ignores the guest's `context` record (`_ctx`): the actor's host-set tenant and
// namespace apply, so a guest cannot pick another scope.
// Why: generated items cannot carry docs, so the macro expands inside a module that opts out of
// `missing_docs`; the glob re-export keeps `crate::component_host::*` paths unchanged.
#[cfg(feature = "component-model")]
#[allow(missing_docs)] // generated bindings cannot carry docs
mod generated {
    wasmtime::component::bindgen!({
        world: "plexspaces-actor",
        path: "../../wit/plexspaces-actor",
        imports: { default: async },
        exports: { default: async },
    });
}
#[cfg(feature = "component-model")]
pub use generated::*;

// Note: The bindgen macro generates types directly in this module:
// - PlexspacesActor: Main instantiation type (available as PlexspacesActor in this module)
// - plexspaces::actor::*: Interface types (registry::ObjectType, registry::HealthStatus, etc.)
// These types are available after macro expansion. PlexspacesActor is used via crate::component_host::PlexspacesActor
// The registry types must use full paths: plexspaces::actor::registry::ObjectType

/// Add plexspaces host function bindings to component linker
///
/// Implements the following interfaces:
/// - `plexspaces:actor/logging@0.1.0` - Logging functions
/// - `plexspaces:actor/messaging@0.1.0` - Messaging functions
/// - `plexspaces:actor/tuplespace@0.1.0` - TupleSpace functions
/// - `plexspaces:actor/channels@0.1.0` - Channel functions
/// - `plexspaces:actor/durability@0.1.0` - Durability functions
/// - `plexspaces:actor/workflow@0.1.0` - Workflow orchestration functions
/// - `plexspaces:actor/blob@0.1.0` - Blob storage functions
///
/// This version works with ComponentContext which stores the implementations.
#[cfg(feature = "component-model")]
pub fn add_plexspaces_host_to_linker(
    linker: &mut wasmtime::component::Linker<crate::instance::ComponentContext>,
) -> WasmtimeResult<()> {
    use crate::instance::ComponentContext;
    use wasmtime::component::HasSelf;

    // Implement logging interface - use stored implementation from context
    plexspaces::actor::logging::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.logging_impl,
    )?;

    // Implement messaging interface
    plexspaces::actor::messaging::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.messaging_impl,
    )?;

    // Implement tuplespace interface (placeholder)
    plexspaces::actor::tuplespace::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.tuplespace_impl,
    )?;

    // Implement channels interface
    plexspaces::actor::channels::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.channels_impl,
    )?;

    // Implement durability interface (placeholder)
    plexspaces::actor::durability::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.durability_impl,
    )?;

    // Implement workflow interface (placeholder)
    plexspaces::actor::workflow::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.workflow_impl,
    )?;

    // Implement blob interface (placeholder)
    plexspaces::actor::blob::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.blob_impl,
    )?;

    // Implement keyvalue interface
    plexspaces::actor::keyvalue::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.keyvalue_impl,
    )?;

    // Implement process-groups interface
    plexspaces::actor::process_groups::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.process_groups_impl,
    )?;

    // Implement locks interface
    plexspaces::actor::locks::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.locks_impl,
    )?;

    // Implement registry interface
    plexspaces::actor::registry::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.registry_impl,
    )?;

    // Implement outbox interface
    plexspaces::actor::outbox::add_to_linker::<ComponentContext, HasSelf<_>>(
        linker,
        |ctx: &mut ComponentContext| &mut ctx.outbox_impl,
    )?;

    Ok(())
}

#[cfg(feature = "component-model")]
/// `logging` interface: forwards guest log lines to the node's tracing, tagged with the actor id.
pub struct LoggingImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::logging::Host for LoggingImpl {
    async fn trace(&mut self, message: String) {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %self.actor_id, "{}", message);
        }
    }

    async fn debug(&mut self, message: String) {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %self.actor_id, "{}", message);
        }
    }

    async fn info(&mut self, message: String) {
        tracing::info!(actor_id = %self.actor_id, "{}", message);
    }

    async fn warn(&mut self, message: String) {
        tracing::warn!(actor_id = %self.actor_id, "{}", message);
    }

    async fn error(&mut self, message: String) {
        tracing::error!(actor_id = %self.actor_id, "{}", message);
    }

    async fn log(&mut self, level: plexspaces::actor::logging::LogLevel, message: String) {
        match level {
            plexspaces::actor::logging::LogLevel::Trace => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(actor_id = %self.actor_id, "{}", message);
                }
            }
            plexspaces::actor::logging::LogLevel::Debug => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(actor_id = %self.actor_id, "{}", message);
                }
            }
            plexspaces::actor::logging::LogLevel::Info => {
                tracing::info!(actor_id = %self.actor_id, "{}", message)
            }
            plexspaces::actor::logging::LogLevel::Warn => {
                tracing::warn!(actor_id = %self.actor_id, "{}", message)
            }
            plexspaces::actor::logging::LogLevel::Error => {
                tracing::error!(actor_id = %self.actor_id, "{}", message)
            }
        }
    }

    async fn log_with_fields(
        &mut self,
        level: plexspaces::actor::logging::LogLevel,
        message: String,
        _fields: Vec<(String, String)>,
    ) {
        match level {
            plexspaces::actor::logging::LogLevel::Trace => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(actor_id = %self.actor_id, "{}", message);
                }
            }
            plexspaces::actor::logging::LogLevel::Debug => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(actor_id = %self.actor_id, "{}", message);
                }
            }
            plexspaces::actor::logging::LogLevel::Info => {
                tracing::info!(actor_id = %self.actor_id, "{}", message);
            }
            plexspaces::actor::logging::LogLevel::Warn => {
                tracing::warn!(actor_id = %self.actor_id, "{}", message);
            }
            plexspaces::actor::logging::LogLevel::Error => {
                tracing::error!(actor_id = %self.actor_id, "{}", message);
            }
        }
    }

    async fn start_span(&mut self, _name: String) -> u64 {
        // Placeholder - return a span ID
        0
    }

    async fn end_span(&mut self, _span_id: u64) {
        // Placeholder
    }

    async fn add_span_event(&mut self, _name: String, _attributes: Vec<(String, String)>) {
        // Placeholder
    }
}

#[cfg(feature = "component-model")]
type PendingAsksMap = Arc<
    tokio::sync::RwLock<
        std::collections::HashMap<String, (String, tokio::sync::oneshot::Sender<Vec<u8>>)>,
    >,
>;

#[cfg(feature = "component-model")]
/// `messaging` interface: tell/ask/timers on behalf of one guest actor.
pub struct MessagingImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
    /// Active timers: timer_id -> join handle for cancellation
    timers: Arc<tokio::sync::RwLock<std::collections::HashMap<u64, tokio::task::JoinHandle<()>>>>,
    /// Pending ask requests: correlation_id -> (sender_id, reply_tx)
    pending_asks: PendingAsksMap,
}

#[cfg(feature = "component-model")]
impl MessagingImpl {
    /// Creates the interface with no active timers or pending asks.
    pub fn new(actor_id: ActorId, host_functions: Arc<HostFunctions>) -> Self {
        Self {
            actor_id,
            host_functions,
            timers: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            pending_asks: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        }
    }
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::messaging::Host for MessagingImpl {
    async fn tell(
        &mut self,
        to: plexspaces::actor::types::ActorId,
        msg_type: String,
        payload: plexspaces::actor::types::Payload,
    ) -> Result<plexspaces::actor::types::MessageId, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_tell_total").increment(1);

        match self
            .host_functions
            .send_message(&self.actor_id, &to, &msg_type, &payload)
            .await
        {
            Ok(_) => {
                let message_id = ulid::Ulid::new().to_string();
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_tell_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_tell_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        to = %to,
                        msg_type = %msg_type,
                        message_id = %message_id,
                        payload_size = payload.len(),
                        "Message sent via tell"
                    );
                }
                Ok(message_id)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_tell_errors_total").increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    to = %to,
                    error = %e,
                    "Failed to send message via tell"
                );
                Err(make_actor_error(send_error_code(&e), e.message))
            }
        }
    }

    async fn ask(
        &mut self,
        to: plexspaces::actor::types::ActorId,
        msg_type: String,
        payload: plexspaces::actor::types::Payload,
        timeout_ms: u64,
    ) -> Result<plexspaces::actor::types::Payload, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_ask_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_ask",
            actor_id = %self.actor_id,
            to = %to,
            msg_type = %msg_type,
            timeout_ms = timeout_ms
        )
        .entered();

        // Use default timeout if 0 provided
        let effective_timeout = if timeout_ms == 0 {
            5000 // 5 seconds default
        } else {
            timeout_ms
        };

        // Drop span before await to ensure Send
        drop(_span);
        match self
            .host_functions
            .ask(
                &self.actor_id,
                &to,
                &msg_type,
                payload.clone(),
                effective_timeout,
            )
            .await
        {
            Ok(reply_payload) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_ask_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_ask_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        to = %to,
                        msg_type = %msg_type,
                        reply_size = reply_payload.len(),
                        duration_ms = duration.as_millis(),
                        "Ask request completed successfully"
                    );
                }
                Ok(reply_payload)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_ask_errors_total").increment(1);
                let error_code = send_error_code(&e);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    to = %to,
                    msg_type = %msg_type,
                    error = %e,
                    "Ask request failed"
                );
                Err(make_actor_error(error_code, e.message))
            }
        }
    }

    async fn reply(
        &mut self,
        correlation_id: plexspaces::actor::types::CorrelationId,
        payload: plexspaces::actor::types::Payload,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_reply_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_reply",
            actor_id = %self.actor_id,
            correlation_id = %correlation_id
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Look up the original sender from pending_asks
        // When a message with correlation_id arrives, we should store it in pending_asks
        // For now, we'll try to find it, and if not found, we'll log a warning
        let reply_result = {
            let mut pending_asks = self.pending_asks.write().await;
            if let Some((sender_id, reply_tx)) = pending_asks.remove(&correlation_id) {
                Some((sender_id, reply_tx))
            } else {
                None
            }
        };

        if let Some((sender_id, reply_tx)) = reply_result {
            if reply_tx.send(payload.clone()).is_ok() {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        correlation_id = %correlation_id,
                        sender_id = %sender_id,
                        payload_size = payload.len(),
                        "Reply sent via pending ask channel"
                    );
                }

                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_reply_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_reply_success_total").increment(1);
                Ok(())
            } else {
                tracing::warn!(
                    actor_id = %self.actor_id,
                    correlation_id = %correlation_id,
                    "Failed to send reply via channel (receiver dropped)"
                );
                metrics::counter!("plexspaces_wasm_messaging_reply_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    "Reply channel receiver dropped".to_string(),
                ))
            }
        } else {
            // No pending ask found - this might be a reply to a message that wasn't tracked
            // Try to send via message routing with correlation_id
            // Note: This requires the original sender to be in the message context
            // For now, we'll log a warning and return an error
            tracing::warn!(
                actor_id = %self.actor_id,
                correlation_id = %correlation_id,
                "Reply called but no pending ask found - original sender not tracked"
            );
            metrics::counter!("plexspaces_wasm_messaging_reply_errors_total").increment(1);
            Err(make_actor_error(
                "internal",
                format!(
                    "No pending ask found for correlation_id: {}",
                    correlation_id
                ),
            ))
        }
    }

    async fn forward(
        &mut self,
        to: plexspaces::actor::types::ActorId,
        msg_type: String,
        payload: plexspaces::actor::types::Payload,
        original_sender: plexspaces::actor::types::ActorId,
        _correlation_id: Option<plexspaces::actor::types::CorrelationId>,
    ) -> Result<plexspaces::actor::types::MessageId, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_forward_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_forward",
            actor_id = %self.actor_id,
            to = %to,
            msg_type = %msg_type
        )
        .entered();

        // The sender is always this actor, so `forward` is a plain send: the receiving side
        // derives tenancy and routing from `from`, and a guest-named `original_sender` must not
        // be able to impersonate another actor. The name is guest-controlled text, so it is
        // only logged, truncated, at debug level.
        // Drop span before await to ensure Send
        drop(_span);
        match self
            .host_functions
            .send_message(&self.actor_id, &to, &msg_type, &payload)
            .await
        {
            Ok(_) => {
                let message_id = ulid::Ulid::new().to_string();
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_forward_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_forward_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        to = %to,
                        original_sender = %truncated_for_log(&original_sender),
                        msg_type = %msg_type,
                        message_id = %message_id,
                        payload_size = payload.len(),
                        "Message forwarded"
                    );
                }
                Ok(message_id)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_forward_errors_total").increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    to = %to,
                    error = %e,
                    "Failed to forward message"
                );
                Err(make_actor_error(
                    "internal",
                    format!("Failed to forward message: {}", e),
                ))
            }
        }
    }

    async fn spawn(
        &mut self,
        module_ref: String,
        _initial_state: plexspaces::actor::types::Payload,
        options: plexspaces::actor::types::SpawnOptions,
    ) -> Result<plexspaces::actor::types::ActorId, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_spawn_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_spawn",
            actor_id = %self.actor_id,
            module_ref = %module_ref
        )
        .entered();

        let labels: Vec<(String, String)> = options
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let role = labels
            .iter()
            .find(|(k, _)| k == "role")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let args: Vec<(String, String)> = labels.into_iter().filter(|(k, _)| k != "role").collect();

        // Drop span before await to ensure Send
        drop(_span);
        match self
            .host_functions
            .spawn_actor(
                &self.actor_id,
                &module_ref,
                role,
                args,
                options.actor_id.clone(),
            )
            .await
        {
            Ok(spawned_actor_id) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_spawn_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_spawn_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        module_ref = %module_ref,
                        spawned_actor_id = %spawned_actor_id,
                        duration_ms = duration.as_millis(),
                        "Actor spawned successfully"
                    );
                }
                Ok(spawned_actor_id)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_spawn_errors_total").increment(1);
                let error_code = if e.contains("not found") || e.contains("ActorNotFound") {
                    "actor-not-found"
                } else if e.contains("resource") || e.contains("limit") {
                    "resource-exhausted"
                } else {
                    "internal"
                };
                tracing::warn!(
                    actor_id = %self.actor_id,
                    module_ref = %module_ref,
                    error = %e,
                    "Actor spawn failed"
                );
                Err(make_actor_error(error_code, e))
            }
        }
    }

    async fn stop(
        &mut self,
        actor_id: plexspaces::actor::types::ActorId,
        timeout_ms: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_stop_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_stop",
            actor_id = %self.actor_id,
            target_actor_id = %actor_id,
            timeout_ms = timeout_ms
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Use default timeout if 0 provided
        let effective_timeout = if timeout_ms == 0 {
            5000 // 5 seconds default
        } else {
            timeout_ms
        };

        match self
            .host_functions
            .stop_actor(&self.actor_id, &actor_id, effective_timeout)
            .await
        {
            Ok(_) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_stop_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_stop_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        target_actor_id = %actor_id,
                        duration_ms = duration.as_millis(),
                        "Actor stopped successfully"
                    );
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_stop_errors_total").increment(1);
                let error_code = if e.contains("not found") || e.contains("ActorNotFound") {
                    "actor-not-found"
                } else if e.contains("Timeout") || e.contains("timeout") {
                    "timeout"
                } else {
                    "internal"
                };
                tracing::warn!(
                    actor_id = %self.actor_id,
                    target_actor_id = %actor_id,
                    error = %e,
                    "Actor stop failed"
                );
                Err(make_actor_error(error_code, e))
            }
        }
    }

    async fn link(
        &mut self,
        actor_id: plexspaces::actor::types::ActorId,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_link_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_link",
            actor_id = %self.actor_id,
            target_actor_id = %actor_id
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        match self
            .host_functions
            .link_actor(&self.actor_id, &self.actor_id, &actor_id)
            .await
        {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_link_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_link_success_total").increment(1);
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_link_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Failed to link actor: {}", e),
                ))
            }
        }
    }

    async fn unlink(
        &mut self,
        actor_id: plexspaces::actor::types::ActorId,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_unlink_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_unlink",
            actor_id = %self.actor_id,
            target_actor_id = %actor_id
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        match self
            .host_functions
            .unlink_actor(&self.actor_id, &self.actor_id, &actor_id)
            .await
        {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_unlink_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_unlink_success_total").increment(1);
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_unlink_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Failed to unlink actor: {}", e),
                ))
            }
        }
    }

    async fn monitor(
        &mut self,
        actor_id: plexspaces::actor::types::ActorId,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_monitor_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_monitor",
            actor_id = %self.actor_id,
            target_actor_id = %actor_id
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        match self
            .host_functions
            .monitor_actor(&self.actor_id, &actor_id)
            .await
        {
            Ok(monitor_ref) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_monitor_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_monitor_success_total").increment(1);
                Ok(monitor_ref)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_monitor_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Failed to monitor actor: {}", e),
                ))
            }
        }
    }

    async fn demonitor(
        &mut self,
        monitor_ref: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_demonitor_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_demonitor",
            actor_id = %self.actor_id,
            monitor_ref = monitor_ref
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // The message sender owns the reference table and keeps it when the call fails.
        match self
            .host_functions
            .demonitor_actor(&self.actor_id, monitor_ref)
            .await
        {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_messaging_demonitor_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_messaging_demonitor_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        monitor_ref = monitor_ref,
                        "Demonitor successful"
                    );
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_messaging_demonitor_errors_total").increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    monitor_ref = monitor_ref,
                    error = %e,
                    "Demonitor failed"
                );
                Err(make_actor_error(
                    "internal",
                    format!("Failed to demonitor actor: {}", e),
                ))
            }
        }
    }

    async fn self_id(&mut self) -> plexspaces::actor::types::ActorId {
        metrics::counter!("plexspaces_wasm_messaging_self_id_total").increment(1);
        self.actor_id.to_string()
    }

    async fn parent_id(&mut self) -> Option<plexspaces::actor::types::ActorId> {
        // NOTE: Parent ID lookup requires ActorRegistry access which is not currently
        // available in HostFunctions. This is acceptable for now as parent relationships
        // are primarily used for supervision trees which are managed at the Rust level.
        // Future enhancement: Add ActorRegistry to HostFunctions to enable parent_id lookup.
        None
    }

    async fn now(&mut self) -> u64 {
        metrics::counter!("plexspaces_wasm_messaging_now_total").increment(1);
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    async fn sleep(&mut self, duration_ms: u64) {
        let duration_ms = crate::host_functions::clamp_guest_sleep_ms(duration_ms);
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_sleep_total").increment(1);
        metrics::histogram!("plexspaces_wasm_messaging_sleep_duration_ms")
            .record(duration_ms as f64);

        tokio::time::sleep(tokio::time::Duration::from_millis(duration_ms)).await;

        let actual_duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_messaging_sleep_actual_duration_ms")
            .record(actual_duration.as_millis() as f64);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                actor_id = %self.actor_id,
                requested_ms = duration_ms,
                actual_ms = actual_duration.as_millis(),
                "Actor slept"
            );
        }
    }

    async fn send_after(
        &mut self,
        delay_ms: u64,
        msg_type: String,
        payload: plexspaces::actor::types::Payload,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_send_after_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_send_after",
            actor_id = %self.actor_id,
            delay_ms = delay_ms,
            msg_type = %msg_type
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        let timer_slot = self.host_functions.reserve_timer(delay_ms).map_err(|err| {
            let code = match err {
                crate::host_functions::TimerError::TooManyPending { .. } => "resource-exhausted",
                crate::host_functions::TimerError::DelayTooLong { .. } => "invalid-input",
            };
            make_actor_error(code, err.to_string())
        })?;
        let timer_id = self.host_functions.next_timer_id();

        // Schedule message to self after delay
        let actor_id_str = self.actor_id.to_string();
        let actor_id_clone = self.actor_id.clone();
        let msg_type_clone = msg_type.clone();
        let payload_clone = payload.clone();
        let host_functions_clone = self.host_functions.clone();
        let timers_clone = self.timers.clone();

        // The map lock is taken before the task exists and held until its handle is inserted:
        // the task removes its own entry when it finishes, and a delay-0 timer could otherwise
        // finish (and find nothing to remove) before the insert, leaving a finished handle in
        // the map forever.
        let mut timers = self.timers.write().await;

        // Create abortable task
        let join_handle = tokio::spawn(async move {
            // Held until the timer fires or the task is aborted, so it counts as pending.
            let _timer_slot = timer_slot;
            tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;

            // Send message to actor's mailbox
            if let Err(e) = host_functions_clone
                .send_message(
                    &actor_id_str,
                    &actor_id_str,
                    &msg_type_clone,
                    &payload_clone,
                )
                .await
            {
                tracing::warn!(
                    actor_id = %actor_id_clone,
                    timer_id = timer_id,
                    error = %e,
                    "Failed to deliver scheduled message"
                );
            } else if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    actor_id = %actor_id_clone,
                    timer_id = timer_id,
                    msg_type = %msg_type_clone,
                    "Scheduled message delivered"
                );
            }

            // Remove timer from tracking when it completes
            let mut timers = timers_clone.write().await;
            timers.remove(&timer_id);
        });

        // Store join handle for cancellation
        timers.insert(timer_id, join_handle);
        drop(timers);

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                actor_id = %self.actor_id,
                timer_id = timer_id,
                delay_ms = delay_ms,
                msg_type = %msg_type,
                "Scheduled message"
            );
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_messaging_send_after_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_messaging_send_after_success_total").increment(1);
        Ok(timer_id)
    }

    async fn cancel_timer(
        &mut self,
        timer_id: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_messaging_cancel_timer_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_messaging_cancel_timer",
            actor_id = %self.actor_id,
            timer_id = timer_id
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Cancel timer by aborting the task
        let mut timers = self.timers.write().await;
        if let Some(join_handle) = timers.remove(&timer_id) {
            join_handle.abort();
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    actor_id = %self.actor_id,
                    timer_id = timer_id,
                    "Timer cancelled"
                );
            }
            let duration = start_time.elapsed();
            metrics::histogram!("plexspaces_wasm_messaging_cancel_timer_duration_seconds")
                .record(duration.as_secs_f64());
            metrics::counter!("plexspaces_wasm_messaging_cancel_timer_success_total").increment(1);
            Ok(())
        } else {
            tracing::warn!(
                actor_id = %self.actor_id,
                timer_id = timer_id,
                "Timer not found for cancellation"
            );
            metrics::counter!("plexspaces_wasm_messaging_cancel_timer_errors_total").increment(1);
            Err(make_actor_error(
                "actor-not-found",
                format!("Timer {} not found", timer_id),
            ))
        }
    }
}

#[cfg(feature = "component-model")]
/// `tuplespace` interface: coordination space access scoped to the guest's tenant and namespace.
pub struct TuplespaceImpl {
    /// `None` when the node has no tuplespace provider; calls then fail with an error.
    pub tuplespace_provider: Option<Arc<dyn plexspaces_actor::TupleSpaceProvider>>,
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
}

#[cfg(feature = "component-model")]
impl TuplespaceImpl {
    /// Creates the interface; `tuplespace_provider` may be `None`.
    pub fn new(
        tuplespace_provider: Option<Arc<dyn plexspaces_actor::TupleSpaceProvider>>,
        actor_id: ActorId,
    ) -> Self {
        Self {
            tuplespace_provider,
            actor_id,
        }
    }

    /// Map tuplespace error to ActorError
    fn map_tuplespace_error(
        &self,
        error: plexspaces_tuplespace::TupleSpaceError,
    ) -> plexspaces::actor::types::ActorError {
        use plexspaces_tuplespace::TupleSpaceError;
        match error {
            TupleSpaceError::BackendError(msg) => make_actor_error("internal", msg),
            TupleSpaceError::PatternError(msg) => make_actor_error("invalid-message", msg),
            TupleSpaceError::NotFound => {
                make_actor_error("actor-not-found", "Tuple not found".to_string())
            }
            _ => make_actor_error("internal", format!("Tuplespace error: {:?}", error)),
        }
    }

    /// Convert WIT TupleData to tuplespace Tuple
    fn convert_wit_tuple_to_internal(
        &self,
        tuple_data: &plexspaces::actor::types::TupleData,
    ) -> Result<plexspaces_tuplespace::Tuple, String> {
        use plexspaces_tuplespace::{OrderedFloat, Tuple, TupleField};

        let mut fields = Vec::new();
        for field in tuple_data {
            let tuple_field = match field {
                plexspaces::actor::types::TupleField::StringVal(s) => TupleField::String(s.clone()),
                plexspaces::actor::types::TupleField::IntVal(i) => TupleField::Integer(*i),
                plexspaces::actor::types::TupleField::FloatVal(f) => {
                    TupleField::Float(OrderedFloat::new(*f))
                }
                plexspaces::actor::types::TupleField::BytesVal(b) => TupleField::Binary(b.clone()),
                plexspaces::actor::types::TupleField::BoolVal(b) => TupleField::Boolean(*b),
                plexspaces::actor::types::TupleField::NullVal => TupleField::Null,
            };
            fields.push(tuple_field);
        }

        Ok(Tuple::new(fields))
    }

    /// Convert tuplespace Tuple to WIT TupleData
    fn convert_internal_tuple_to_wit(
        &self,
        tuple: &plexspaces_tuplespace::Tuple,
    ) -> plexspaces::actor::types::TupleData {
        use plexspaces_tuplespace::TupleField;

        tuple
            .fields()
            .iter()
            .map(|field| match field {
                TupleField::String(s) => plexspaces::actor::types::TupleField::StringVal(s.clone()),
                TupleField::Integer(i) => plexspaces::actor::types::TupleField::IntVal(*i),
                TupleField::Float(f) => plexspaces::actor::types::TupleField::FloatVal(f.get()),
                TupleField::Binary(b) => plexspaces::actor::types::TupleField::BytesVal(b.clone()),
                TupleField::Boolean(b) => plexspaces::actor::types::TupleField::BoolVal(*b),
                TupleField::Null => plexspaces::actor::types::TupleField::NullVal,
            })
            .collect()
    }

    /// Convert WIT Pattern to tuplespace Pattern
    fn convert_wit_pattern_to_internal(
        &self,
        pattern_data: &plexspaces::actor::types::Pattern,
    ) -> Result<plexspaces_tuplespace::Pattern, String> {
        use plexspaces_tuplespace::{FieldType, OrderedFloat, Pattern, PatternField, TupleField};

        let mut fields = Vec::new();
        for field in pattern_data {
            let pattern_field = match field {
                plexspaces::actor::types::PatternField::Exact(tuple_field) => {
                    let internal_field = match tuple_field {
                        plexspaces::actor::types::TupleField::StringVal(s) => {
                            TupleField::String(s.clone())
                        }
                        plexspaces::actor::types::TupleField::IntVal(i) => TupleField::Integer(*i),
                        plexspaces::actor::types::TupleField::FloatVal(f) => {
                            TupleField::Float(OrderedFloat::new(*f))
                        }
                        plexspaces::actor::types::TupleField::BytesVal(b) => {
                            TupleField::Binary(b.clone())
                        }
                        plexspaces::actor::types::TupleField::BoolVal(b) => TupleField::Boolean(*b),
                        plexspaces::actor::types::TupleField::NullVal => TupleField::Null,
                    };
                    PatternField::Exact(internal_field)
                }
                plexspaces::actor::types::PatternField::Any => PatternField::Wildcard,
                plexspaces::actor::types::PatternField::Typed(field_type) => {
                    let internal_type = match field_type {
                        plexspaces::actor::types::FieldType::StringType => FieldType::String,
                        plexspaces::actor::types::FieldType::IntType => FieldType::Integer,
                        plexspaces::actor::types::FieldType::FloatType => FieldType::Float,
                        plexspaces::actor::types::FieldType::BytesType => FieldType::Binary,
                        plexspaces::actor::types::FieldType::BoolType => FieldType::Boolean,
                        plexspaces::actor::types::FieldType::NullType => FieldType::Null,
                        plexspaces::actor::types::FieldType::TupleType => {
                            return Err("Nested tuple types not supported".to_string());
                        }
                    };
                    PatternField::Type(internal_type)
                }
                plexspaces::actor::types::PatternField::Predicate(pred_str) => {
                    // For now, predicate matching is not supported
                    // Could be implemented by parsing the predicate string
                    return Err(format!(
                        "Predicate patterns not yet supported: {}",
                        pred_str
                    ));
                }
            };
            fields.push(pattern_field);
        }

        Ok(Pattern::new(fields))
    }
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::tuplespace::Host for TuplespaceImpl {
    async fn write(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        tuple_data: plexspaces::actor::types::TupleData,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_write_total").increment(1);

        // Convert WIT tuple to internal tuple
        let tuple = match self.convert_wit_tuple_to_internal(&tuple_data) {
            Ok(t) => t,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_write_errors_total").increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert tuple: {}", e),
                ));
            }
        };

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_write_errors_total").increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Write tuple
        match provider.write(tuple).await {
            Ok(_) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_write_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_write_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        "Tuplespace write succeeded"
                    );
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_write_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace write failed: {}", e),
                ))
            }
        }
    }

    async fn write_with_ttl(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        tuple_data: plexspaces::actor::types::TupleData,
        ttl_ms: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_write_with_ttl_total").increment(1);

        // Convert WIT tuple to internal tuple
        let mut tuple = match self.convert_wit_tuple_to_internal(&tuple_data) {
            Ok(t) => t,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_write_with_ttl_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert tuple: {}", e),
                ));
            }
        };

        // Add lease if TTL is specified
        if ttl_ms > 0 {
            use chrono::Duration;
            use plexspaces_tuplespace::Lease;
            let lease_duration = Duration::milliseconds(ttl_ms as i64);
            tuple = tuple.with_lease(Lease::new(lease_duration));
        }

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_write_with_ttl_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Write tuple
        match provider.write(tuple).await {
            Ok(_) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_write_with_ttl_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_write_with_ttl_success_total")
                    .increment(1);
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_write_with_ttl_errors_total")
                    .increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace write_with_ttl failed: {}", e),
                ))
            }
        }
    }

    async fn read(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        pattern_data: plexspaces::actor::types::Pattern,
    ) -> Result<Option<plexspaces::actor::types::TupleData>, plexspaces::actor::types::ActorError>
    {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_read_total").increment(1);

        // Convert WIT pattern to internal pattern
        let pattern = match self.convert_wit_pattern_to_internal(&pattern_data) {
            Ok(p) => p,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_errors_total").increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert pattern: {}", e),
                ));
            }
        };

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_errors_total").increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Read tuples
        match provider.read(&pattern).await {
            Ok(tuples) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_read_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_read_success_total").increment(1);

                // Return first matching tuple, or None if no matches
                if let Some(tuple) = tuples.first() {
                    Ok(Some(self.convert_internal_tuple_to_wit(tuple)))
                } else {
                    Ok(None)
                }
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace read failed: {}", e),
                ))
            }
        }
    }

    async fn read_blocking(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        pattern_data: plexspaces::actor::types::Pattern,
        timeout_ms: u64,
    ) -> Result<Option<plexspaces::actor::types::TupleData>, plexspaces::actor::types::ActorError>
    {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_read_blocking_total").increment(1);

        // Convert WIT pattern to internal pattern
        let pattern = match self.convert_wit_pattern_to_internal(&pattern_data) {
            Ok(p) => p,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_blocking_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert pattern: {}", e),
                ));
            }
        };

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_blocking_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Read with timeout
        let timeout = if timeout_ms > 0 {
            Some(std::time::Duration::from_millis(timeout_ms))
        } else {
            None // Wait forever
        };

        // Use a timeout future if timeout is specified
        let read_future = provider.read(&pattern);
        let result = if let Some(timeout_duration) = timeout {
            match tokio::time::timeout(timeout_duration, read_future).await {
                Ok(Ok(tuple)) => Ok(tuple),
                Ok(Err(e)) => Err(self.map_tuplespace_error(e)),
                Err(_) => Err(make_actor_error("timeout", "Read timeout".to_string())),
            }
        } else {
            read_future.await.map_err(|e| self.map_tuplespace_error(e))
        };

        match result {
            Ok(tuples) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_read_blocking_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_read_blocking_success_total")
                    .increment(1);

                if let Some(tuple) = tuples.first() {
                    Ok(Some(self.convert_internal_tuple_to_wit(tuple)))
                } else {
                    Ok(None)
                }
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_blocking_errors_total")
                    .increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace read_blocking failed: {}", e),
                ))
            }
        }
    }

    async fn read_all(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        pattern_data: plexspaces::actor::types::Pattern,
        limit: u32,
    ) -> Result<Vec<plexspaces::actor::types::TupleData>, plexspaces::actor::types::ActorError>
    {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_read_all_total").increment(1);

        // Convert WIT pattern to internal pattern
        let pattern = match self.convert_wit_pattern_to_internal(&pattern_data) {
            Ok(p) => p,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_all_errors_total").increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert pattern: {}", e),
                ));
            }
        };

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_all_errors_total").increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Read all matching tuples
        match provider.read(&pattern).await {
            Ok(mut tuples) => {
                // Apply limit if specified
                if limit > 0 && tuples.len() > limit as usize {
                    tuples.truncate(limit as usize);
                }

                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_read_all_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::histogram!("plexspaces_wasm_tuplespace_read_all_count")
                    .record(tuples.len() as f64);
                metrics::counter!("plexspaces_wasm_tuplespace_read_all_success_total").increment(1);

                // Convert all tuples to WIT format
                Ok(tuples
                    .iter()
                    .map(|t| self.convert_internal_tuple_to_wit(t))
                    .collect())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_read_all_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace read_all failed: {}", e),
                ))
            }
        }
    }

    async fn take(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        pattern_data: plexspaces::actor::types::Pattern,
    ) -> Result<Option<plexspaces::actor::types::TupleData>, plexspaces::actor::types::ActorError>
    {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_take_total").increment(1);

        // Convert WIT pattern to internal pattern
        let pattern = match self.convert_wit_pattern_to_internal(&pattern_data) {
            Ok(p) => p,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_take_errors_total").increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert pattern: {}", e),
                ));
            }
        };

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_take_errors_total").increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Take tuple (destructive read)
        match provider.take(&pattern).await {
            Ok(Some(tuple)) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_take_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_take_success_total").increment(1);
                Ok(Some(self.convert_internal_tuple_to_wit(&tuple)))
            }
            Ok(None) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_take_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_take_success_total").increment(1);
                Ok(None)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_take_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace take failed: {}", e),
                ))
            }
        }
    }

    async fn take_blocking(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        pattern_data: plexspaces::actor::types::Pattern,
        timeout_ms: u64,
    ) -> Result<Option<plexspaces::actor::types::TupleData>, plexspaces::actor::types::ActorError>
    {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_take_blocking_total").increment(1);

        // Convert WIT pattern to internal pattern
        let pattern = match self.convert_wit_pattern_to_internal(&pattern_data) {
            Ok(p) => p,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_take_blocking_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert pattern: {}", e),
                ));
            }
        };

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_take_blocking_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Take with timeout
        let timeout = if timeout_ms > 0 {
            Some(std::time::Duration::from_millis(timeout_ms))
        } else {
            None // Wait forever
        };

        let take_future = provider.take(&pattern);
        let result = if let Some(timeout_duration) = timeout {
            match tokio::time::timeout(timeout_duration, take_future).await {
                Ok(Ok(tuple)) => Ok(tuple),
                Ok(Err(e)) => Err(self.map_tuplespace_error(e)),
                Err(_) => Err(make_actor_error("timeout", "Take timeout".to_string())),
            }
        } else {
            take_future.await.map_err(|e| self.map_tuplespace_error(e))
        };

        match result {
            Ok(Some(tuple)) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_take_blocking_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_take_blocking_success_total")
                    .increment(1);
                Ok(Some(self.convert_internal_tuple_to_wit(&tuple)))
            }
            Ok(None) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_take_blocking_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_tuplespace_take_blocking_success_total")
                    .increment(1);
                Ok(None)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_take_blocking_errors_total")
                    .increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace take_blocking failed: {}", e),
                ))
            }
        }
    }

    async fn count(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        pattern_data: plexspaces::actor::types::Pattern,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_tuplespace_count_total").increment(1);

        // Convert WIT pattern to internal pattern
        let pattern = match self.convert_wit_pattern_to_internal(&pattern_data) {
            Ok(p) => p,
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_count_errors_total").increment(1);
                return Err(make_actor_error(
                    "invalid-message",
                    format!("Failed to convert pattern: {}", e),
                ));
            }
        };

        // Get tuplespace provider
        let provider = match &self.tuplespace_provider {
            Some(p) => p,
            None => {
                metrics::counter!("plexspaces_wasm_tuplespace_count_errors_total").increment(1);
                return Err(make_actor_error(
                    "not-implemented",
                    "TupleSpaceProvider not available".to_string(),
                ));
            }
        };

        // Count tuples matching pattern
        match provider.count(&pattern).await {
            Ok(count) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_tuplespace_count_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::histogram!("plexspaces_wasm_tuplespace_count_result").record(count as f64);
                metrics::counter!("plexspaces_wasm_tuplespace_count_success_total").increment(1);
                Ok(count as u64)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_tuplespace_count_errors_total").increment(1);
                Err(make_actor_error(
                    "internal",
                    format!("Tuplespace count failed: {}", e),
                ))
            }
        }
    }

    async fn subscribe(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        _pattern_data: plexspaces::actor::types::Pattern,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        // Guests get `not-implemented`: the TupleSpace backend has no distributed watchers.
        Err(make_actor_error(
            "not-implemented",
            "subscribe not yet implemented - requires distributed watchers (Phase 3 Week 6)"
                .to_string(),
        ))
    }

    async fn unsubscribe(
        &mut self,
        _subscription_id: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        // Guests get `not-implemented`: the TupleSpace backend has no distributed watchers.
        Err(make_actor_error(
            "not-implemented",
            "unsubscribe not yet implemented - requires distributed watchers (Phase 3 Week 6)"
                .to_string(),
        ))
    }

    async fn compare_and_swap(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        _pattern_data: plexspaces::actor::types::Pattern,
        _expected: plexspaces::actor::types::TupleData,
        _new_tuple: plexspaces::actor::types::TupleData,
    ) -> Result<bool, plexspaces::actor::types::ActorError> {
        // NOTE: TupleSpace compare_and_swap is not yet implemented in the backend.
        // This is an acceptable limitation - compare_and_swap requires atomic tuple operations
        // which will be added in a future backend enhancement.
        Err(make_actor_error(
            "not-implemented",
            "compare_and_swap not yet implemented - requires atomic tuple operations in backend"
                .to_string(),
        ))
    }
}

#[cfg(feature = "component-model")]
/// `channels` interface: channel publish/subscribe for one guest actor.
pub struct ChannelsImpl {
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
    subscriptions: crate::channel_subscriptions::ChannelSubscriptions,
}

#[cfg(feature = "component-model")]
impl ChannelsImpl {
    /// Creates the interface with an empty subscription table for `actor_id`.
    pub fn new(actor_id: ActorId, host_functions: Arc<HostFunctions>) -> Self {
        Self {
            host_functions,
            subscriptions: crate::channel_subscriptions::ChannelSubscriptions::new(actor_id),
        }
    }
}

/// Error for the channel operations the guest ABI declares but this host cannot honour.
///
/// Refusing is deliberate: a no-op that reports success would let a guest believe it
/// acknowledged, nacked or subscribed while nothing happened.
#[cfg(feature = "component-model")]
fn channel_unsupported(
    operation: ChannelOperation,
    host_functions: &HostFunctions,
    reason: &str,
) -> String {
    channel_metrics::record(host_functions, operation, ChannelOutcome::Unsupported);
    make_actor_error("not-supported", reason)
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::channels::Host for ChannelsImpl {
    // The WIT `ctx` string is ignored: the tenant and namespace of every channel call come from
    // the actor's `HostFunctions` (injected at deploy time), never from the guest.
    async fn channel_send(
        &mut self,
        _ctx: String,
        channel_name: String,
        msg_type: String,
        payload: plexspaces::actor::types::Payload,
    ) -> Result<plexspaces::actor::types::MessageId, plexspaces::actor::types::ActorError> {
        let payload_bytes = payload.len();
        let result = self
            .host_functions
            .send_to_queue(&channel_name, &msg_type, payload)
            .await;
        channel_metrics::record_result(&self.host_functions, ChannelOperation::Send, &result);
        match result {
            Ok(message_id) => {
                tracing::debug!(
                    channel = %channel_name,
                    msg_type = %msg_type,
                    message_id = %message_id,
                    payload_bytes,
                    "channel_send: message enqueued"
                );
                Ok(message_id)
            }
            Err(e) => {
                tracing::warn!(channel = %channel_name, error = %e, "channel_send failed");
                Err(make_actor_error(channel_error_code(e.code), e.message))
            }
        }
    }

    async fn channel_send_with_options(
        &mut self,
        ctx: String,
        channel_name: String,
        msg_type: String,
        payload: plexspaces::actor::types::Payload,
        _delay_ms: u64,
        _ttl_ms: u64,
        _headers: String,
    ) -> Result<plexspaces::actor::types::MessageId, plexspaces::actor::types::ActorError> {
        // delay_ms / ttl_ms / headers forwarded to ChannelService once it gains that support;
        // for now delegate to the basic send path.
        self.channel_send(ctx, channel_name, msg_type, payload)
            .await
    }

    async fn channel_receive(
        &mut self,
        _ctx: String,
        channel_name: String,
        timeout_ms: u64,
    ) -> Result<
        Option<plexspaces::actor::channels::ChannelMessage>,
        plexspaces::actor::types::ActorError,
    > {
        let result = self
            .host_functions
            .receive_from_queue(&channel_name, timeout_ms)
            .await;
        let outcome = match &result {
            Ok(Some(_)) => ChannelOutcome::Success,
            Ok(None) => ChannelOutcome::Empty,
            Err(_) => ChannelOutcome::Error,
        };
        channel_metrics::record(&self.host_functions, ChannelOperation::Receive, outcome);
        match result {
            Ok(Some((msg_type, payload))) => {
                let message_id = ulid::Ulid::new().to_string();
                tracing::debug!(
                    channel = %channel_name,
                    message_id = %message_id,
                    msg_type = %msg_type,
                    payload_bytes = payload.len(),
                    "channel_receive: message dequeued"
                );
                Ok(Some(plexspaces::actor::channels::ChannelMessage {
                    id: message_id,
                    msg_type,
                    payload,
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                    delivery_count: 1,
                    headers: vec![],
                }))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::warn!(channel = %channel_name, error = %e, "channel_receive failed");
                Err(make_actor_error(channel_error_code(e.code), e.message))
            }
        }
    }

    async fn channel_ack(
        &mut self,
        _ctx: String,
        _channel_name: String,
        _message_id: plexspaces::actor::types::MessageId,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        Err(channel_unsupported(
            ChannelOperation::Ack,
            &self.host_functions,
            ACK_UNSUPPORTED,
        ))
    }

    async fn channel_nack(
        &mut self,
        _ctx: String,
        _channel_name: String,
        _message_id: plexspaces::actor::types::MessageId,
        _requeue: bool,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        Err(channel_unsupported(
            ChannelOperation::Nack,
            &self.host_functions,
            ACK_UNSUPPORTED,
        ))
    }

    async fn channel_publish(
        &mut self,
        _ctx: String,
        channel_name: String,
        msg_type: String,
        payload: plexspaces::actor::types::Payload,
    ) -> Result<plexspaces::actor::types::MessageId, plexspaces::actor::types::ActorError> {
        let result = self
            .host_functions
            .publish_to_topic(&channel_name, &msg_type, payload)
            .await;
        channel_metrics::record_result(&self.host_functions, ChannelOperation::Publish, &result);
        match result {
            Ok(message_id) => {
                tracing::debug!(
                    channel = %channel_name,
                    msg_type = %msg_type,
                    message_id = %message_id,
                    "channel_publish: message broadcast"
                );
                Ok(message_id)
            }
            Err(e) => {
                tracing::warn!(channel = %channel_name, error = %e, "channel_publish failed");
                Err(make_actor_error(channel_error_code(e.code), e.message))
            }
        }
    }

    async fn channel_subscribe(
        &mut self,
        _ctx: String,
        channel_name: String,
        filter: String,
    ) -> Result<String, plexspaces::actor::types::ActorError> {
        let result = self
            .subscriptions
            .subscribe(&self.host_functions, &channel_name, &filter)
            .await;
        channel_metrics::record_result(&self.host_functions, ChannelOperation::Subscribe, &result);
        result.map_err(|e| make_actor_error(channel_error_code(e.code), e.message))
    }

    async fn channel_unsubscribe(
        &mut self,
        subscription_id: String,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let ended = self.subscriptions.unsubscribe(&subscription_id);
        let outcome = if ended {
            ChannelOutcome::Success
        } else {
            ChannelOutcome::Error
        };
        channel_metrics::record(&self.host_functions, ChannelOperation::Unsubscribe, outcome);
        if ended {
            Ok(())
        } else {
            Err(make_actor_error(
                "not-found",
                format!("unknown subscription '{subscription_id}'"),
            ))
        }
    }

    async fn channel_create(
        &mut self,
        _ctx: String,
        _channel_name: String,
        _max_size: u32,
        _message_ttl_ms: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        // Channels are created on first use by ChannelServiceImpl; explicit creation is a no-op.
        Ok(())
    }

    async fn channel_delete(
        &mut self,
        _ctx: String,
        _channel_name: String,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        // Channel deletion is an administrative operation handled at the node/service level.
        Err(make_actor_error(
            "not-implemented",
            "channel_delete is a node-level administrative operation".to_string(),
        ))
    }

    async fn channel_depth(
        &mut self,
        _ctx: String,
        _channel_name: String,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        // Channel depth query is not yet exposed by ChannelService; returns 0 as a safe default.
        Ok(0)
    }
}

#[cfg(feature = "component-model")]
/// `blob` interface: blob storage scoped to the guest's tenant and namespace.
pub struct BlobImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::blob::Host for BlobImpl {
    async fn upload(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        bucket: String,
        key: String,
        data: plexspaces::actor::types::Payload,
        content_type: Option<String>,
    ) -> Result<plexspaces::actor::blob::BlobMetadata, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_blob_upload_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_blob_upload",
            bucket = %bucket,
            key = %key
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Get BlobService from host_functions
        let blob_service = self.host_functions.blob_service();
        if let Some(blob_service) = blob_service {
            // Guest-supplied ctx tenant/namespace are ignored; the actor's deploy-time scope is trusted
            let request_ctx = self.host_functions.request_context();

            // Upload blob using BlobService
            match blob_service
                .upload_blob(
                    &request_ctx,
                    plexspaces_common::blob::UploadBlobParams {
                        name: key.clone(),
                        data: data.clone().into(),
                        content_type: content_type.clone(),
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(metadata) => {
                    // Convert BlobMetadata (proto) to WIT BlobMetadata
                    let last_modified = metadata
                        .created_at
                        .map(|ts| ts.seconds as u64 * 1000 + (ts.nanos as u64 / 1_000_000))
                        .unwrap_or_else(|| {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_millis() as u64
                        });

                    let duration = start_time.elapsed();
                    metrics::histogram!("plexspaces_wasm_blob_upload_duration_seconds")
                        .record(duration.as_secs_f64());
                    metrics::counter!("plexspaces_wasm_blob_upload_success_total").increment(1);

                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            bucket = %bucket,
                            key = %key,
                            blob_id = %metadata.blob_id,
                            size = metadata.content_length,
                            "Blob uploaded successfully"
                        );
                    }

                    Ok(plexspaces::actor::blob::BlobMetadata {
                        blob_id: metadata.blob_id,
                        bucket,
                        key,
                        size: metadata.content_length as u64,
                        content_type: if metadata.content_type.is_empty() {
                            None
                        } else {
                            Some(metadata.content_type)
                        },
                        etag: if metadata.etag.is_empty() {
                            None
                        } else {
                            Some(metadata.etag)
                        },
                        last_modified,
                        tenant_id: metadata.tenant_id,
                        namespace: metadata.namespace,
                    })
                }
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_blob_upload_errors_total").increment(1);
                    tracing::warn!(
                        bucket = %bucket,
                        key = %key,
                        error = %e,
                        "Blob upload failed"
                    );
                    Err(make_actor_error(
                        "internal",
                        format!("Blob upload failed: {}", e),
                    ))
                }
            }
        } else {
            metrics::counter!("plexspaces_wasm_blob_upload_errors_total").increment(1);
            Err(make_actor_error(
                "not-implemented",
                "BlobService not available".to_string(),
            ))
        }
    }

    async fn download(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        blob_id: String,
        bucket: String,
        key: String,
    ) -> Result<plexspaces::actor::types::Payload, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_blob_download_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_blob_download",
            blob_id = %blob_id,
            bucket = %bucket,
            key = %key
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Get BlobService from host_functions
        let blob_service = self.host_functions.blob_service();
        if let Some(blob_service) = blob_service {
            // Use blob_id if provided, otherwise we'd need to look up by bucket+key
            // NOTE: Blob lookup by bucket+key is not yet implemented. blob_id is required
            // for download operations. This is an acceptable limitation - bucket+key lookup
            // will be added when blob metadata indexing is implemented.
            let effective_blob_id = if blob_id.is_empty() {
                return Err(make_actor_error(
                    "invalid-message",
                    "blob_id is required for download".to_string(),
                ));
            } else {
                blob_id
            };

            // Build RequestContext from caller's context for tenant-isolated lookup
            let request_ctx = self.host_functions.request_context();

            // Download blob using BlobService with caller's context
            match blob_service
                .download_blob(&request_ctx, &effective_blob_id)
                .await
            {
                Ok(data) => {
                    let duration = start_time.elapsed();
                    metrics::histogram!("plexspaces_wasm_blob_download_duration_seconds")
                        .record(duration.as_secs_f64());
                    metrics::counter!("plexspaces_wasm_blob_download_success_total").increment(1);

                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            blob_id = %effective_blob_id,
                            size = data.len(),
                            "Blob downloaded successfully"
                        );
                    }

                    Ok(data)
                }
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_blob_download_errors_total").increment(1);
                    let error_code = if e.is_not_found() {
                        "actor-not-found"
                    } else {
                        "internal"
                    };
                    tracing::warn!(
                        blob_id = %effective_blob_id,
                        error = %e,
                        "Blob download failed"
                    );
                    Err(make_actor_error(
                        error_code,
                        format!("Blob download failed: {}", e),
                    ))
                }
            }
        } else {
            metrics::counter!("plexspaces_wasm_blob_download_errors_total").increment(1);
            Err(make_actor_error(
                "not-implemented",
                "BlobService not available".to_string(),
            ))
        }
    }

    async fn delete(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        blob_id: String,
        bucket: String,
        key: String,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_blob_delete_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_blob_delete",
            blob_id = %blob_id,
            bucket = %bucket,
            key = %key
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Get BlobService from host_functions
        let blob_service = self.host_functions.blob_service();
        if let Some(blob_service) = blob_service {
            // Use blob_id if provided
            let effective_blob_id = if blob_id.is_empty() {
                return Err(make_actor_error(
                    "invalid-message",
                    "blob_id is required for delete".to_string(),
                ));
            } else {
                blob_id
            };

            // Build RequestContext from caller's context for tenant-isolated lookup
            let request_ctx = self.host_functions.request_context();

            // Delete blob using BlobService with caller's context
            match blob_service
                .delete_blob(&request_ctx, &effective_blob_id)
                .await
            {
                Ok(()) => {
                    let duration = start_time.elapsed();
                    metrics::histogram!("plexspaces_wasm_blob_delete_duration_seconds")
                        .record(duration.as_secs_f64());
                    metrics::counter!("plexspaces_wasm_blob_delete_success_total").increment(1);

                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            blob_id = %effective_blob_id,
                            "Blob deleted successfully"
                        );
                    }

                    Ok(())
                }
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_blob_delete_errors_total").increment(1);
                    let error_code = if e.is_not_found() {
                        "actor-not-found"
                    } else {
                        "internal"
                    };
                    tracing::warn!(
                        blob_id = %effective_blob_id,
                        error = %e,
                        "Blob delete failed"
                    );
                    Err(make_actor_error(
                        error_code,
                        format!("Blob delete failed: {}", e),
                    ))
                }
            }
        } else {
            metrics::counter!("plexspaces_wasm_blob_delete_errors_total").increment(1);
            Err(make_actor_error(
                "not-implemented",
                "BlobService not available".to_string(),
            ))
        }
    }

    async fn exists(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        blob_id: String,
        _bucket: String,
        _key: String,
    ) -> Result<bool, plexspaces::actor::types::ActorError> {
        metrics::counter!("plexspaces_wasm_blob_exists_total").increment(1);

        // Get BlobService from host_functions
        let blob_service = self.host_functions.blob_service();
        if let Some(blob_service) = blob_service {
            // Use blob_id if provided
            let effective_blob_id = if blob_id.is_empty() {
                return Err(make_actor_error(
                    "invalid-message",
                    "blob_id is required for exists check".to_string(),
                ));
            } else {
                blob_id
            };

            // Build RequestContext from caller's context for tenant-isolated lookup
            let request_ctx = self.host_functions.request_context();
            match blob_service
                .get_metadata(&request_ctx, &effective_blob_id)
                .await
            {
                Ok(_metadata) => Ok(true),
                Err(e) => {
                    if e.is_not_found() {
                        Ok(false)
                    } else {
                        Err(make_actor_error(
                            "internal",
                            format!("Blob exists check failed: {}", e),
                        ))
                    }
                }
            }
        } else {
            Err(make_actor_error(
                "not-implemented",
                "BlobService not available".to_string(),
            ))
        }
    }

    async fn list_blobs(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        bucket: String,
        prefix: String,
        limit: u32,
    ) -> Result<Vec<plexspaces::actor::blob::BlobMetadata>, plexspaces::actor::types::ActorError>
    {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_blob_list_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_blob_list",
            bucket = %bucket,
            prefix = %prefix
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Get BlobService from host_functions
        let blob_service = self.host_functions.blob_service();
        if let Some(blob_service) = blob_service {
            use plexspaces_common::blob::ListFilters;

            // Guest-supplied ctx tenant/namespace are ignored; the actor's deploy-time scope is trusted
            let request_ctx = self.host_functions.request_context();

            // Create filters
            let mut filters = ListFilters::default();
            if !prefix.is_empty() {
                filters.name_prefix = Some(prefix.clone());
            }

            // List blobs using BlobService
            let page_size = if limit == 0 {
                plexspaces_common::DEFAULT_PAGE_SIZE as i64
            } else {
                limit as i64
            }
            .min(plexspaces_common::MAX_PAGE_SIZE as i64);
            match blob_service
                .list_blobs(&request_ctx, &filters, page_size, 0)
                .await
            {
                Ok((metadata_list, _total)) => {
                    // Convert proto BlobMetadata to WIT BlobMetadata
                    let wit_metadata: Vec<plexspaces::actor::blob::BlobMetadata> = metadata_list
                        .into_iter()
                        .map(|m| {
                            let last_modified = m
                                .created_at
                                .map(|ts| ts.seconds as u64 * 1000 + (ts.nanos as u64 / 1_000_000))
                                .unwrap_or_else(|| {
                                    std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap()
                                        .as_millis() as u64
                                });

                            plexspaces::actor::blob::BlobMetadata {
                                blob_id: m.blob_id,
                                bucket: bucket.clone(),
                                key: m.name,
                                size: m.content_length as u64,
                                content_type: if m.content_type.is_empty() {
                                    None
                                } else {
                                    Some(m.content_type)
                                },
                                etag: if m.etag.is_empty() {
                                    None
                                } else {
                                    Some(m.etag)
                                },
                                last_modified,
                                tenant_id: m.tenant_id,
                                namespace: m.namespace,
                            }
                        })
                        .collect();

                    let duration = start_time.elapsed();
                    metrics::histogram!("plexspaces_wasm_blob_list_duration_seconds")
                        .record(duration.as_secs_f64());
                    metrics::counter!("plexspaces_wasm_blob_list_success_total").increment(1);

                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            bucket = %bucket,
                            prefix = %prefix,
                            count = wit_metadata.len(),
                            "List blobs completed successfully"
                        );
                    }

                    Ok(wit_metadata)
                }
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_blob_list_errors_total").increment(1);
                    tracing::warn!(
                        bucket = %bucket,
                        prefix = %prefix,
                        error = %e,
                        "List blobs failed"
                    );
                    Err(make_actor_error(
                        "internal",
                        format!("List blobs failed: {}", e),
                    ))
                }
            }
        } else {
            metrics::counter!("plexspaces_wasm_blob_list_errors_total").increment(1);
            Err(make_actor_error(
                "not-implemented",
                "BlobService not available".to_string(),
            ))
        }
    }

    async fn metadata(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        blob_id: String,
        bucket: String,
        _key: String,
    ) -> Result<plexspaces::actor::blob::BlobMetadata, plexspaces::actor::types::ActorError> {
        metrics::counter!("plexspaces_wasm_blob_metadata_total").increment(1);

        // Get BlobService from host_functions
        let blob_service = self.host_functions.blob_service();
        if let Some(blob_service) = blob_service {
            // Use blob_id if provided
            let effective_blob_id = if blob_id.is_empty() {
                return Err(make_actor_error(
                    "invalid-message",
                    "blob_id is required for metadata".to_string(),
                ));
            } else {
                blob_id
            };

            // Build RequestContext from caller's context for tenant-isolated lookup
            let request_ctx = self.host_functions.request_context();
            match blob_service
                .get_metadata(&request_ctx, &effective_blob_id)
                .await
            {
                Ok(m) => {
                    let last_modified = m
                        .created_at
                        .map(|ts| ts.seconds as u64 * 1000 + (ts.nanos as u64 / 1_000_000))
                        .unwrap_or_else(|| {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_millis() as u64
                        });

                    Ok(plexspaces::actor::blob::BlobMetadata {
                        blob_id: m.blob_id,
                        bucket,
                        key: m.name,
                        size: m.content_length as u64,
                        content_type: if m.content_type.is_empty() {
                            None
                        } else {
                            Some(m.content_type)
                        },
                        etag: if m.etag.is_empty() {
                            None
                        } else {
                            Some(m.etag)
                        },
                        last_modified,
                        tenant_id: m.tenant_id,
                        namespace: m.namespace,
                    })
                }
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_blob_metadata_errors_total").increment(1);
                    let error_code = if e.is_not_found() {
                        "actor-not-found"
                    } else {
                        "internal"
                    };
                    tracing::warn!(
                        blob_id = %effective_blob_id,
                        error = %e,
                        "Get blob metadata failed"
                    );
                    Err(make_actor_error(
                        error_code,
                        format!("Get blob metadata failed: {}", e),
                    ))
                }
            }
        } else {
            metrics::counter!("plexspaces_wasm_blob_metadata_errors_total").increment(1);
            Err(make_actor_error(
                "not-implemented",
                "BlobService not available".to_string(),
            ))
        }
    }

    async fn copy(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        source_blob_id: String,
        source_bucket: String,
        source_key: String,
        dest_bucket: String,
        dest_key: String,
    ) -> Result<plexspaces::actor::blob::BlobMetadata, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_blob_copy_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_blob_copy",
            source_bucket = %source_bucket,
            source_key = %source_key,
            dest_bucket = %dest_bucket,
            dest_key = %dest_key
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        // Get BlobService from host_functions
        let blob_service = self.host_functions.blob_service();
        if let Some(blob_service) = blob_service {
            // Use source_blob_id if provided, otherwise we'd need to look up by bucket+key
            let effective_source_blob_id = if source_blob_id.is_empty() {
                return Err(make_actor_error(
                    "invalid-message",
                    "source_blob_id is required for copy".to_string(),
                ));
            } else {
                source_blob_id
            };

            // Build RequestContext from caller's context for tenant-isolated lookup
            let request_ctx = self.host_functions.request_context();

            // Get source blob metadata to preserve content_type and other properties
            let source_metadata = blob_service
                .get_metadata(&request_ctx, &effective_source_blob_id)
                .await
                .map_err(|e| {
                    let error_code = if e.is_not_found() {
                        "actor-not-found"
                    } else {
                        "internal"
                    };
                    make_actor_error(
                        error_code,
                        format!("Failed to get source blob metadata: {}", e),
                    )
                })?;

            // Download source blob using proper context
            let data = blob_service
                .download_blob(&request_ctx, &effective_source_blob_id)
                .await
                .map_err(|e| {
                    make_actor_error("internal", format!("Failed to download source blob: {}", e))
                })?;

            // Upload to destination with same content_type
            let content_type = if source_metadata.content_type.is_empty() {
                None
            } else {
                Some(source_metadata.content_type)
            };

            match blob_service
                .upload_blob(
                    &request_ctx,
                    plexspaces_common::blob::UploadBlobParams {
                        name: dest_key.clone(),
                        data: data.into(),
                        content_type,
                        metadata: source_metadata.metadata.clone(),
                        tags: source_metadata.tags.clone(),
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(dest_metadata) => {
                    let last_modified = dest_metadata
                        .created_at
                        .map(|ts| ts.seconds as u64 * 1000 + (ts.nanos as u64 / 1_000_000))
                        .unwrap_or_else(|| {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_millis() as u64
                        });

                    let duration = start_time.elapsed();
                    metrics::histogram!("plexspaces_wasm_blob_copy_duration_seconds")
                        .record(duration.as_secs_f64());
                    metrics::counter!("plexspaces_wasm_blob_copy_success_total").increment(1);

                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(
                            source_blob_id = %effective_source_blob_id,
                            dest_blob_id = %dest_metadata.blob_id,
                            "Blob copied successfully"
                        );
                    }

                    Ok(plexspaces::actor::blob::BlobMetadata {
                        blob_id: dest_metadata.blob_id,
                        bucket: dest_bucket,
                        key: dest_key,
                        size: dest_metadata.content_length as u64,
                        content_type: if dest_metadata.content_type.is_empty() {
                            None
                        } else {
                            Some(dest_metadata.content_type)
                        },
                        etag: if dest_metadata.etag.is_empty() {
                            None
                        } else {
                            Some(dest_metadata.etag)
                        },
                        last_modified,
                        tenant_id: dest_metadata.tenant_id,
                        namespace: dest_metadata.namespace,
                    })
                }
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_blob_copy_errors_total").increment(1);
                    tracing::warn!(
                        source_blob_id = %effective_source_blob_id,
                        dest_key = %dest_key,
                        error = %e,
                        "Blob copy failed"
                    );
                    Err(make_actor_error(
                        "internal",
                        format!("Blob copy failed: {}", e),
                    ))
                }
            }
        } else {
            metrics::counter!("plexspaces_wasm_blob_copy_errors_total").increment(1);
            Err(make_actor_error(
                "not-implemented",
                "BlobService not available".to_string(),
            ))
        }
    }
}

#[cfg(feature = "component-model")]
/// `workflow` interface: placeholder; calls return stub values and run no workflow.
pub struct WorkflowImpl;

#[cfg(feature = "component-model")]
impl plexspaces::actor::workflow::Host for WorkflowImpl {
    async fn start_workflow(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        workflow_type: String,
        workflow_id: Option<String>,
        input: plexspaces::actor::types::Payload,
        _options: plexspaces::actor::workflow::WorkflowOptions,
    ) -> Result<String, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_workflow_start_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_workflow_start",
            workflow_type = %workflow_type
        )
        .entered();

        // NOTE: Workflow functions are placeholder implementations. Full workflow orchestration
        // requires WorkflowService/WorkflowExecutor integration which will be added in a future phase.
        // For now, these functions return placeholder values to maintain API compatibility.
        let execution_id = workflow_id.unwrap_or_else(|| ulid::Ulid::new().to_string());

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                workflow_type = %workflow_type,
                execution_id = %execution_id,
                input_size = input.len(),
                "Start workflow called (placeholder implementation)"
            );
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_workflow_start_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_workflow_start_success_total").increment(1);
        Ok(execution_id)
    }

    async fn signal_workflow(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        workflow_id: String,
        signal_name: String,
        payload: plexspaces::actor::types::Payload,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_workflow_signal_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_workflow_signal",
            workflow_id = %workflow_id,
            signal_name = %signal_name
        )
        .entered();

        // NOTE: Workflow functions are placeholder implementations. Full workflow orchestration
        // requires WorkflowService integration which will be added in a future phase.
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                workflow_id = %workflow_id,
                signal_name = %signal_name,
                payload_size = payload.len(),
                "Signal workflow called (placeholder implementation)"
            );
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_workflow_signal_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_workflow_signal_success_total").increment(1);
        Ok(())
    }

    async fn query_workflow(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        workflow_id: String,
        query_type: String,
    ) -> Result<plexspaces::actor::types::Payload, plexspaces::actor::types::ActorError> {
        metrics::counter!("plexspaces_wasm_workflow_query_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_workflow_query",
            workflow_id = %workflow_id,
            query_type = %query_type
        )
        .entered();

        // NOTE: Workflow functions are placeholder implementations. Full workflow orchestration
        // requires WorkflowService integration which will be added in a future phase.
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                workflow_id = %workflow_id,
                query_type = %query_type,
                "Query workflow called (placeholder implementation)"
            );
        }

        metrics::counter!("plexspaces_wasm_workflow_query_success_total").increment(1);
        Ok(vec![]) // Empty result for placeholder
    }

    async fn await_workflow(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        workflow_id: String,
        timeout_ms: u64,
    ) -> Result<plexspaces::actor::types::Payload, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_workflow_await_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_workflow_await",
            workflow_id = %workflow_id,
            timeout_ms = timeout_ms
        )
        .entered();

        // NOTE: Workflow functions are placeholder implementations. Full workflow orchestration
        // requires WorkflowService integration which will be added in a future phase.
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                workflow_id = %workflow_id,
                timeout_ms = timeout_ms,
                "Await workflow called (placeholder implementation)"
            );
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_workflow_await_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_workflow_await_success_total").increment(1);
        Ok(vec![]) // Empty result for placeholder
    }

    async fn schedule_activity(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        activity_type: String,
        input: plexspaces::actor::types::Payload,
        _options: plexspaces::actor::workflow::ActivityOptions,
    ) -> Result<plexspaces::actor::types::Payload, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_workflow_schedule_activity_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_workflow_schedule_activity",
            activity_type = %activity_type
        )
        .entered();

        // NOTE: Workflow functions are placeholder implementations. Full workflow orchestration
        // requires WorkflowService integration which will be added in a future phase./ActivityExecutor
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                activity_type = %activity_type,
                input_size = input.len(),
                "Schedule activity called (placeholder implementation)"
            );
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_workflow_schedule_activity_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_workflow_schedule_activity_success_total").increment(1);
        Ok(vec![]) // Empty result for placeholder
    }

    async fn sleep(&mut self, duration_ms: u64) {
        metrics::counter!("plexspaces_wasm_workflow_sleep_total").increment(1);
        // Use deterministic sleep (same as messaging::sleep)
        let duration_ms = crate::host_functions::clamp_guest_sleep_ms(duration_ms);
        tokio::time::sleep(tokio::time::Duration::from_millis(duration_ms)).await;
    }

    async fn get_workflow_context(
        &mut self,
    ) -> Result<plexspaces::actor::workflow::WorkflowContext, plexspaces::actor::types::ActorError>
    {
        metrics::counter!("plexspaces_wasm_workflow_get_context_total").increment(1);

        // WASM actors have no workflow context yet; durable steps are exposed to native
        // actors through `ActorContext::run`.
        Err(make_actor_error(
            "not-implemented",
            "get_workflow_context is not implemented".to_string(),
        ))
    }
}

#[cfg(feature = "component-model")]
/// `durability` interface: journal and checkpoint access for one guest actor.
pub struct DurabilityImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
    // Side effect cache for deterministic replay
    side_effect_cache: Arc<tokio::sync::RwLock<std::collections::HashMap<String, Vec<u8>>>>,
    // Replay mode flag (for future replay support)
    is_replaying: Arc<tokio::sync::RwLock<bool>>,
}

#[cfg(feature = "component-model")]
impl DurabilityImpl {
    /// Creates the interface for `actor_id`.
    pub fn new(actor_id: ActorId, host_functions: Arc<HostFunctions>) -> Self {
        Self {
            actor_id,
            host_functions,
            side_effect_cache: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            is_replaying: Arc::new(tokio::sync::RwLock::new(false)),
        }
    }
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::durability::Host for DurabilityImpl {
    async fn persist(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        event_type: String,
        payload: plexspaces::actor::types::Payload,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_durability_persist_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_durability_persist",
            actor_id = %self.actor_id,
            event_type = %event_type
        )
        .entered();

        let storage = match self.host_functions.journal_storage() {
            Some(storage) => storage,
            None => {
                metrics::counter!("plexspaces_wasm_durability_persist_errors_total").increment(1);
                return Err(make_actor_error(
                    "internal",
                    "Journal storage not configured".to_string(),
                ));
            }
        };

        // Create ActorEvent for event sourcing
        use plexspaces_journaling::ActorEvent;
        use plexspaces_proto::prost_types;
        use std::time::SystemTime;

        let event = ActorEvent {
            id: ulid::Ulid::new().to_string(),
            actor_id: self.actor_id.to_string(),
            sequence: 0, // Will be assigned by storage
            event_type: event_type.clone(),
            event_data: payload.clone(),
            timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
            caused_by: String::new(), // No correlation ID for direct persist
            metadata: std::collections::HashMap::new(),
        };

        // Drop span before await to ensure Send
        drop(_span);
        match storage
            .append_event(self.host_functions.request_context(), &event)
            .await
        {
            Ok(sequence) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_durability_persist_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_durability_persist_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        event_type = %event_type,
                        sequence = sequence,
                        payload_size = payload.len(),
                        "Event persisted successfully"
                    );
                }
                Ok(sequence)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_durability_persist_errors_total").increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    event_type = %event_type,
                    error = %e,
                    "Failed to persist event"
                );
                Err(make_actor_error(
                    "internal",
                    format!("Failed to persist event: {}", e),
                ))
            }
        }
    }

    async fn persist_batch(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        events: Vec<(String, plexspaces::actor::types::Payload)>,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_durability_persist_batch_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_durability_persist_batch",
            actor_id = %self.actor_id,
            event_count = events.len()
        )
        .entered();

        let storage = match self.host_functions.journal_storage() {
            Some(storage) => storage,
            None => {
                metrics::counter!("plexspaces_wasm_durability_persist_batch_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "internal",
                    "Journal storage not configured".to_string(),
                ));
            }
        };

        // Create ActorEvent batch for event sourcing
        use plexspaces_journaling::ActorEvent;
        use plexspaces_proto::prost_types;
        use std::time::SystemTime;

        let actor_events: Vec<ActorEvent> = events
            .into_iter()
            .map(|(event_type, payload)| ActorEvent {
                id: ulid::Ulid::new().to_string(),
                actor_id: self.actor_id.to_string(),
                sequence: 0, // Will be assigned by storage
                event_type,
                event_data: payload,
                timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
                caused_by: String::new(),
                metadata: std::collections::HashMap::new(),
            })
            .collect();

        // Drop span before await to ensure Send
        drop(_span);
        match storage
            .append_events_batch(self.host_functions.request_context(), &actor_events)
            .await
        {
            Ok((first_sequence, _, _)) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_durability_persist_batch_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_durability_persist_batch_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        event_count = actor_events.len(),
                        first_sequence = first_sequence,
                        "Batch events persisted successfully"
                    );
                }
                Ok(first_sequence)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_durability_persist_batch_errors_total")
                    .increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    error = %e,
                    "Failed to persist batch events"
                );
                Err(make_actor_error(
                    "internal",
                    format!("Failed to persist batch events: {}", e),
                ))
            }
        }
    }

    async fn checkpoint(
        &mut self,
        ctx: plexspaces::actor::types::Context,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_durability_checkpoint_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_durability_checkpoint",
            actor_id = %self.actor_id
        )
        .entered();

        // Clone values before borrowing self
        let actor_id = self.actor_id.clone();
        let host_functions = self.host_functions.clone();

        let storage = match host_functions.journal_storage() {
            Some(storage) => storage,
            None => {
                metrics::counter!("plexspaces_wasm_durability_checkpoint_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "internal",
                    "Journal storage not configured".to_string(),
                ));
            }
        };

        // Drop span before await to ensure Send
        drop(_span);

        // Get current sequence to use as checkpoint sequence
        // Use cloned values to avoid borrow conflicts
        let current_sequence = {
            let mut durability_impl = DurabilityImpl {
                actor_id: actor_id.clone(),
                host_functions: host_functions.clone(),
                side_effect_cache: self.side_effect_cache.clone(),
                is_replaying: self.is_replaying.clone(),
            };
            match durability_impl.get_sequence(ctx).await {
                Ok(seq) => seq,
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_durability_checkpoint_errors_total")
                        .increment(1);
                    return Err(e);
                }
            }
        };

        // Create checkpoint with empty state (WASM actors manage their own state)
        use plexspaces_journaling::Checkpoint;
        use plexspaces_proto::prost_types;
        use std::time::SystemTime;

        let checkpoint = Checkpoint {
            actor_id: self.actor_id.to_string(),
            sequence: current_sequence,
            state_data: vec![], // Empty - WASM actors manage state separately
            state_schema_version: 1,
            timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
            compression: plexspaces_proto::v1::journaling::CompressionType::CompressionTypeNone
                as i32,
            metadata: std::collections::HashMap::new(),
        };

        match storage
            .save_checkpoint(host_functions.request_context(), &checkpoint)
            .await
        {
            Ok(_) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_durability_checkpoint_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_durability_checkpoint_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        sequence = current_sequence,
                        "Checkpoint created successfully"
                    );
                }
                Ok(current_sequence)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_durability_checkpoint_errors_total")
                    .increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    error = %e,
                    "Failed to create checkpoint"
                );
                Err(make_actor_error(
                    "internal",
                    format!("Failed to create checkpoint: {}", e),
                ))
            }
        }
    }

    async fn get_sequence(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        metrics::counter!("plexspaces_wasm_durability_get_sequence_total").increment(1);

        let storage = match self.host_functions.journal_storage() {
            Some(storage) => storage,
            None => {
                return Ok(0); // No storage = no events = sequence 0
            }
        };

        // Get all events for this actor and find the max sequence
        // We use replay_events_from with sequence 0 to get all events, then find the max
        match storage
            .replay_events_from(self.host_functions.request_context(), &self.actor_id, 0)
            .await
        {
            Ok(events) => {
                let max_sequence = events.iter().map(|e| e.sequence).max().unwrap_or(0);
                Ok(max_sequence)
            }
            Err(e) => {
                tracing::warn!(
                    actor_id = %self.actor_id,
                    error = %e,
                    "Failed to get sequence from journal"
                );
                // Return 0 on error (no events yet)
                Ok(0)
            }
        }
    }

    async fn get_checkpoint_sequence(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        metrics::counter!("plexspaces_wasm_durability_get_checkpoint_sequence_total").increment(1);

        let storage = match self.host_functions.journal_storage() {
            Some(storage) => storage,
            None => {
                return Ok(0); // No storage = no checkpoint = sequence 0
            }
        };

        match storage
            .get_latest_checkpoint(self.host_functions.request_context(), &self.actor_id)
            .await
        {
            Ok(checkpoint) => Ok(checkpoint.sequence),
            Err(plexspaces_journaling::JournalError::CheckpointNotFound(_)) => {
                // No checkpoint exists yet
                Ok(0)
            }
            Err(e) => {
                tracing::warn!(
                    actor_id = %self.actor_id,
                    error = %e,
                    "Failed to get checkpoint sequence"
                );
                // Return 0 on error (no checkpoint yet)
                Ok(0)
            }
        }
    }

    async fn is_replaying(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
    ) -> Result<bool, plexspaces::actor::types::ActorError> {
        metrics::counter!("plexspaces_wasm_durability_is_replaying_total").increment(1);
        let replaying = *self.is_replaying.read().await;
        Ok(replaying)
    }

    async fn cache_side_effect(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
        result_value: plexspaces::actor::types::Payload,
    ) -> Result<plexspaces::actor::types::Payload, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_durability_cache_side_effect_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_durability_cache_side_effect",
            actor_id = %self.actor_id,
            key = %key
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        let is_replaying = *self.is_replaying.read().await;

        if is_replaying {
            // During replay, return cached result
            let cache = self.side_effect_cache.read().await;
            if let Some(cached) = cache.get(&key) {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        key = %key,
                        "Returning cached side effect result during replay"
                    );
                }
                return Ok(cached.clone());
            } else {
                // No cache found - this shouldn't happen in proper replay
                tracing::warn!(
                    actor_id = %self.actor_id,
                    key = %key,
                    "No cached side effect found during replay"
                );
                return Err(make_actor_error(
                    "internal",
                    format!("No cached side effect found for key: {}", key),
                ));
            }
        }

        // Normal execution: cache the result and return it
        {
            let mut cache = self.side_effect_cache.write().await;
            cache.insert(key.clone(), result_value.clone());
        }

        // Also persist the side effect to journal for future replay
        let storage = self.host_functions.journal_storage();
        if let Some(storage) = storage {
            use plexspaces_journaling::ActorEvent;
            use plexspaces_proto::prost_types;
            use std::time::SystemTime;

            let event = ActorEvent {
                id: ulid::Ulid::new().to_string(),
                actor_id: self.actor_id.to_string(),
                sequence: 0, // Will be assigned by storage
                event_type: format!("side_effect:{}", key),
                event_data: result_value.clone(),
                timestamp: Some(prost_types::Timestamp::from(SystemTime::now())),
                caused_by: String::new(),
                metadata: std::collections::HashMap::new(),
            };

            // Don't fail if journaling fails - side effect is already cached
            if let Err(e) = storage
                .append_event(self.host_functions.request_context(), &event)
                .await
            {
                tracing::warn!(
                    actor_id = %self.actor_id,
                    key = %key,
                    error = %e,
                    "Failed to journal side effect (result still cached)"
                );
            }
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_durability_cache_side_effect_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_durability_cache_side_effect_success_total")
            .increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                actor_id = %self.actor_id,
                key = %key,
                result_size = result_value.len(),
                "Side effect cached successfully"
            );
        }
        Ok(result_value)
    }

    async fn read_journal(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        from_sequence: u64,
        to_sequence: u64,
        limit: u32,
    ) -> Result<
        Vec<plexspaces::actor::durability::JournalEntry>,
        plexspaces::actor::types::ActorError,
    > {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_durability_read_journal_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_durability_read_journal",
            actor_id = %self.actor_id,
            from_sequence = from_sequence,
            to_sequence = to_sequence,
            limit = limit
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        let storage = match self.host_functions.journal_storage() {
            Some(storage) => storage,
            None => {
                metrics::counter!("plexspaces_wasm_durability_read_journal_errors_total")
                    .increment(1);
                return Err(make_actor_error(
                    "internal",
                    "Journal storage not configured".to_string(),
                ));
            }
        };

        // Replay events from the specified sequence
        match storage
            .replay_events_from(
                self.host_functions.request_context(),
                &self.actor_id,
                from_sequence,
            )
            .await
        {
            Ok(events) => {
                // Filter by to_sequence if specified (0 means no limit)
                let filtered_events: Vec<_> = if to_sequence > 0 {
                    events
                        .into_iter()
                        .take_while(|e| e.sequence < to_sequence)
                        .take(limit as usize)
                        .collect()
                } else {
                    events.into_iter().take(limit as usize).collect()
                };

                // Convert ActorEvent to WIT JournalEntry
                let journal_entries: Vec<plexspaces::actor::durability::JournalEntry> =
                    filtered_events
                        .into_iter()
                        .map(|event| {
                            let timestamp_ms = event
                                .timestamp
                                .map(|ts| {
                                    (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000)
                                })
                                .unwrap_or_else(|| {
                                    std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap()
                                        .as_millis() as u64
                                });

                            plexspaces::actor::durability::JournalEntry {
                                sequence: event.sequence,
                                event_type: event.event_type,
                                payload: event.event_data,
                                timestamp: timestamp_ms,
                            }
                        })
                        .collect();

                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_durability_read_journal_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_durability_read_journal_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        from_sequence = from_sequence,
                        to_sequence = to_sequence,
                        limit = limit,
                        entries_returned = journal_entries.len(),
                        "Journal entries read successfully"
                    );
                }
                Ok(journal_entries)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_durability_read_journal_errors_total")
                    .increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    error = %e,
                    "Failed to read journal"
                );
                Err(make_actor_error(
                    "internal",
                    format!("Failed to read journal: {}", e),
                ))
            }
        }
    }

    async fn compact(
        &mut self,
        ctx: plexspaces::actor::types::Context,
        up_to_sequence: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_durability_compact_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::INFO,
            "wasm_durability_compact",
            actor_id = %self.actor_id,
            up_to_sequence = up_to_sequence
        )
        .entered();

        // Clone values before borrowing self
        let actor_id = self.actor_id.clone();
        let host_functions = self.host_functions.clone();

        let storage = match host_functions.journal_storage() {
            Some(storage) => storage,
            None => {
                metrics::counter!("plexspaces_wasm_durability_compact_errors_total").increment(1);
                return Err(make_actor_error(
                    "internal",
                    "Journal storage not configured".to_string(),
                ));
            }
        };

        // Drop span before await to ensure Send
        drop(_span);

        // Verify checkpoint exists at or after the sequence
        // Use cloned values to avoid borrow conflicts
        let checkpoint_sequence = {
            let mut durability_impl = DurabilityImpl {
                actor_id: actor_id.clone(),
                host_functions: host_functions.clone(),
                side_effect_cache: self.side_effect_cache.clone(),
                is_replaying: self.is_replaying.clone(),
            };
            match durability_impl.get_checkpoint_sequence(ctx).await {
                Ok(seq) => seq,
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_durability_compact_errors_total")
                        .increment(1);
                    return Err(make_actor_error(
                        "internal",
                        format!("Cannot compact: no checkpoint found. Error: {}", e),
                    ));
                }
            }
        };

        if checkpoint_sequence < up_to_sequence {
            metrics::counter!("plexspaces_wasm_durability_compact_errors_total").increment(1);
            return Err(make_actor_error(
                "internal",
                format!(
                    "Cannot compact: checkpoint sequence ({}) is before requested sequence ({})",
                    checkpoint_sequence, up_to_sequence
                ),
            ));
        }

        // Truncate journal entries up to the specified sequence
        match storage
            .truncate_to(
                host_functions.request_context(),
                &self.actor_id,
                up_to_sequence,
            )
            .await
        {
            Ok(deleted_count) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_durability_compact_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_durability_compact_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        up_to_sequence = up_to_sequence,
                        entries_deleted = deleted_count,
                        "Journal compacted successfully"
                    );
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_durability_compact_errors_total").increment(1);
                tracing::warn!(
                    actor_id = %self.actor_id,
                    error = %e,
                    "Failed to compact journal"
                );
                Err(make_actor_error(
                    "internal",
                    format!("Failed to compact journal: {}", e),
                ))
            }
        }
    }
}

#[cfg(feature = "component-model")]
/// `keyvalue` interface: key-value access scoped to the guest's tenant and namespace.
pub struct KeyValueImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::keyvalue::Host for KeyValueImpl {
    async fn get(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
    ) -> Result<Option<plexspaces::actor::types::Payload>, plexspaces::actor::types::ActorError>
    {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_get_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_get",
            actor_id = %self.actor_id,
            key = %key
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        // Guest-supplied ctx tenant/namespace are ignored; the actor's deploy-time scope is trusted
        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.get(&request_ctx, &key).await {
            Ok(Some(value)) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_get_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_get_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, value_size = value.len(), "KeyValue get succeeded");
                }
                Ok(Some(value))
            }
            Ok(None) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_get_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_get_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, "KeyValue get returned None");
                }
                Ok(None)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_get_errors_total").increment(1);
                tracing::warn!(key = %key, error = %e, "KeyValue get failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue get failed: {}", e),
                ))
            }
        }
    }

    async fn put(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
        value: plexspaces::actor::types::Payload,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_put_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_put",
            actor_id = %self.actor_id,
            key = %key,
            value_size = value.len()
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        // Guest-supplied ctx tenant/namespace are ignored; the actor's deploy-time scope is trusted
        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.put(&request_ctx, &key, value).await {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_put_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_put_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, "KeyValue put succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_put_errors_total").increment(1);
                tracing::warn!(key = %key, error = %e, "KeyValue put failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue put failed: {}", e),
                ))
            }
        }
    }

    async fn put_with_ttl(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
        value: plexspaces::actor::types::Payload,
        ttl_ms: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_put_with_ttl_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_put_with_ttl",
            actor_id = %self.actor_id,
            key = %key,
            ttl_ms = ttl_ms,
            value_size = value.len()
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        // Guest-supplied ctx tenant/namespace are ignored; the actor's deploy-time scope is trusted
        let request_ctx = self.host_functions.request_context();
        let ttl = std::time::Duration::from_millis(ttl_ms);

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.put_with_ttl(&request_ctx, &key, value, ttl).await {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_put_with_ttl_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_put_with_ttl_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, ttl_ms = ttl_ms, "KeyValue put_with_ttl succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_put_with_ttl_errors_total")
                    .increment(1);
                tracing::warn!(key = %key, ttl_ms = ttl_ms, error = %e, "KeyValue put_with_ttl failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue put_with_ttl failed: {}", e),
                ))
            }
        }
    }

    async fn delete(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_delete_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_delete",
            actor_id = %self.actor_id,
            key = %key
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.delete(&request_ctx, &key).await {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_delete_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_delete_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, "KeyValue delete succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_delete_errors_total").increment(1);
                tracing::warn!(key = %key, error = %e, "KeyValue delete failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue delete failed: {}", e),
                ))
            }
        }
    }

    async fn exists(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
    ) -> Result<bool, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_exists_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_exists",
            actor_id = %self.actor_id,
            key = %key
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.exists(&request_ctx, &key).await {
            Ok(exists) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_exists_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_exists_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, exists = exists, "KeyValue exists succeeded");
                }
                Ok(exists)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_exists_errors_total").increment(1);
                tracing::warn!(key = %key, error = %e, "KeyValue exists failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue exists failed: {}", e),
                ))
            }
        }
    }

    async fn list_keys(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        prefix: String,
        limit: u32,
    ) -> Result<Vec<String>, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_list_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_list",
            actor_id = %self.actor_id,
            prefix = %prefix,
            limit = limit
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.list(&request_ctx, &prefix).await {
            Ok(mut keys) => {
                // Apply limit if specified
                if limit > 0 && keys.len() > limit as usize {
                    keys.truncate(limit as usize);
                }
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_list_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_list_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(prefix = %prefix, limit = limit, count = keys.len(), "KeyValue list succeeded");
                }
                Ok(keys)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_list_errors_total").increment(1);
                tracing::warn!(prefix = %prefix, error = %e, "KeyValue list failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue list failed: {}", e),
                ))
            }
        }
    }

    async fn compare_and_swap(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
        expected: Option<plexspaces::actor::types::Payload>,
        new_value: plexspaces::actor::types::Payload,
    ) -> Result<bool, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_compare_and_swap_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_compare_and_swap",
            actor_id = %self.actor_id,
            key = %key
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.cas(&request_ctx, &key, expected, new_value).await {
            Ok(success) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_compare_and_swap_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_compare_and_swap_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, success = success, "KeyValue compare_and_swap succeeded");
                }
                Ok(success)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_compare_and_swap_errors_total")
                    .increment(1);
                tracing::warn!(key = %key, error = %e, "KeyValue compare_and_swap failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue compare_and_swap failed: {}", e),
                ))
            }
        }
    }

    async fn increment(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
        delta: i64,
    ) -> Result<i64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_increment_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_increment",
            actor_id = %self.actor_id,
            key = %key,
            delta = delta
        )
        .entered();

        let kv_store = self.host_functions.keyvalue_store().ok_or_else(|| {
            make_actor_error("internal", "KeyValue store not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match kv_store.increment(&request_ctx, &key, delta).await {
            Ok(new_value) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_keyvalue_increment_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_keyvalue_increment_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(key = %key, delta = delta, new_value = new_value, "KeyValue increment succeeded");
                }
                Ok(new_value)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_keyvalue_increment_errors_total").increment(1);
                tracing::warn!(key = %key, delta = delta, error = %e, "KeyValue increment failed");
                Err(make_actor_error(
                    "internal",
                    format!("KeyValue increment failed: {}", e),
                ))
            }
        }
    }

    async fn watch(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        key: String,
    ) -> Result<u64, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_watch_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_watch",
            actor_id = %self.actor_id,
            key = %key
        )
        .entered();

        // NOTE: KeyValue watch is not yet implemented in the KeyValueStore backend.
        // This is an acceptable limitation - watch/unwatch will be added when the backend
        // supports change notifications.
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(key = %key, "Watch called (not yet implemented in backend)");
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_keyvalue_watch_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_keyvalue_watch_success_total").increment(1);
        Err(make_actor_error(
            "not-implemented",
            "KeyValue watch not yet implemented".to_string(),
        ))
    }

    async fn unwatch(
        &mut self,
        subscription_id: u64,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_keyvalue_unwatch_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_keyvalue_unwatch",
            actor_id = %self.actor_id,
            subscription_id = subscription_id
        )
        .entered();

        // NOTE: KeyValue unwatch is not yet implemented in the KeyValueStore backend.
        // This is an acceptable limitation - watch/unwatch will be added when the backend
        // supports change notifications.
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                subscription_id = subscription_id,
                "Unwatch called (not yet implemented in backend)"
            );
        }

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_keyvalue_unwatch_duration_seconds")
            .record(duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_keyvalue_unwatch_success_total").increment(1);
        Err(make_actor_error(
            "not-implemented",
            "KeyValue unwatch not yet implemented".to_string(),
        ))
    }
}

#[cfg(feature = "component-model")]
/// `process-groups` interface: group membership and publish scoped to the guest's tenant and namespace.
pub struct ProcessGroupsImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::process_groups::Host for ProcessGroupsImpl {
    async fn create_group(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        group_name: String,
        namespace: String,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_create_group_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_create_group",
            actor_id = %self.actor_id,
            group_name = %group_name,
            namespace = %namespace
        )
        .entered();

        // Drop span before await to ensure Send
        drop(_span);

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();

        match registry.create_group(&request_ctx, &group_name).await {
            Ok(_) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_process_groups_create_group_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_create_group_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(group_name = %group_name, namespace = %namespace, "ProcessGroup create_group succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_create_group_errors_total")
                    .increment(1);
                let error_code = "internal";
                tracing::warn!(group_name = %group_name, namespace = %namespace, error = %e, "ProcessGroup create_group failed");
                Err(make_actor_error(
                    error_code,
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }

    async fn delete_group(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        group_name: String,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_delete_group_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_delete_group",
            actor_id = %self.actor_id,
            group_name = %group_name
        )
        .entered();

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match registry.delete_group(&request_ctx, &group_name).await {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_process_groups_delete_group_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_delete_group_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(group_name = %group_name, "ProcessGroup delete_group succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_delete_group_errors_total")
                    .increment(1);
                tracing::warn!(group_name = %group_name, error = %e, "ProcessGroup delete_group failed");
                Err(make_actor_error(
                    "internal",
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }

    async fn join_group(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        group_name: String,
        namespace: String,
        topics: Vec<String>,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_join_group_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_join_group",
            actor_id = %self.actor_id,
            group_name = %group_name,
            namespace = %namespace,
            topics = ?topics
        )
        .entered();

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();
        let actor_id = self.actor_id.clone();

        // Drop span before await to ensure Send
        drop(_span);
        match registry
            .join_group(&request_ctx, &group_name, &actor_id, topics)
            .await
        {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_process_groups_join_group_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_join_group_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(group_name = %group_name, namespace = %namespace, "ProcessGroup join_group succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_join_group_errors_total")
                    .increment(1);
                let error_code = if e.to_string().contains("not found") {
                    "actor-not-found"
                } else {
                    "internal"
                };
                tracing::warn!(group_name = %group_name, namespace = %namespace, error = %e, "ProcessGroup join_group failed");
                Err(make_actor_error(
                    error_code,
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }

    async fn leave_group(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        group_name: String,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_leave_group_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_leave_group",
            actor_id = %self.actor_id,
            group_name = %group_name
        )
        .entered();

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();
        let actor_id = self.actor_id.clone();

        // Drop span before await to ensure Send
        drop(_span);
        match registry
            .leave_group(&request_ctx, &group_name, &actor_id)
            .await
        {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_process_groups_leave_group_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_leave_group_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(group_name = %group_name, "ProcessGroup leave_group succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_leave_group_errors_total")
                    .increment(1);
                let error_code = if e.to_string().contains("not found")
                    || e.to_string().contains("not in group")
                {
                    "actor-not-found"
                } else {
                    "internal"
                };
                tracing::warn!(group_name = %group_name, error = %e, "ProcessGroup leave_group failed");
                Err(make_actor_error(
                    error_code,
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }

    async fn get_members(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        group_name: String,
    ) -> Result<Vec<plexspaces::actor::types::ActorId>, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_get_members_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_get_members",
            actor_id = %self.actor_id,
            group_name = %group_name
        )
        .entered();

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match registry.get_members(&request_ctx, &group_name).await {
            Ok(members) => {
                let actor_ids: Vec<plexspaces::actor::types::ActorId> =
                    members.into_iter().map(|id| id.to_string()).collect();
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_process_groups_get_members_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_get_members_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(group_name = %group_name, count = actor_ids.len(), "ProcessGroup get_members succeeded");
                }
                Ok(actor_ids)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_get_members_errors_total")
                    .increment(1);
                let error_code = if e.to_string().contains("not found") {
                    "actor-not-found"
                } else {
                    "internal"
                };
                tracing::warn!(group_name = %group_name, error = %e, "ProcessGroup get_members failed");
                Err(make_actor_error(
                    error_code,
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }

    async fn get_local_members(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        group_name: String,
    ) -> Result<Vec<plexspaces::actor::types::ActorId>, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_get_local_members_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_get_local_members",
            actor_id = %self.actor_id,
            group_name = %group_name
        )
        .entered();

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match registry.get_local_members(&request_ctx, &group_name).await {
            Ok(members) => {
                let actor_ids: Vec<plexspaces::actor::types::ActorId> =
                    members.into_iter().map(|id| id.to_string()).collect();
                let duration = start_time.elapsed();
                metrics::histogram!(
                    "plexspaces_wasm_process_groups_get_local_members_duration_seconds"
                )
                .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_get_local_members_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(group_name = %group_name, count = actor_ids.len(), "ProcessGroup get_local_members succeeded");
                }
                Ok(actor_ids)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_get_local_members_errors_total")
                    .increment(1);
                let error_code = if e.to_string().contains("not found") {
                    "actor-not-found"
                } else {
                    "internal"
                };
                tracing::warn!(group_name = %group_name, error = %e, "ProcessGroup get_local_members failed");
                Err(make_actor_error(
                    error_code,
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }

    async fn list_groups(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
    ) -> Result<Vec<String>, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_list_groups_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_list_groups",
            actor_id = %self.actor_id
        )
        .entered();

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match registry.list_groups(&request_ctx).await {
            Ok(groups) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_process_groups_list_groups_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_list_groups_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(count = groups.len(), "ProcessGroup list_groups succeeded");
                }
                Ok(groups)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_list_groups_errors_total")
                    .increment(1);
                tracing::warn!(error = %e, "ProcessGroup list_groups failed");
                Err(make_actor_error(
                    "internal",
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }

    async fn publish_to_group(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        group_name: String,
        topic: Option<String>,
        message: plexspaces::actor::types::Payload,
    ) -> Result<Vec<plexspaces::actor::types::ActorId>, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_process_groups_publish_to_group_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_process_groups_publish_to_group",
            actor_id = %self.actor_id,
            group_name = %group_name,
            topic = ?topic,
            message_size = message.len()
        )
        .entered();

        let registry = self
            .host_functions
            .process_group_registry()
            .ok_or_else(|| {
                make_actor_error(
                    "internal",
                    "ProcessGroupRegistry not configured".to_string(),
                )
            })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match registry
            .recipients_for_publish(&request_ctx, &group_name, topic.as_deref())
            .await
        {
            Ok(recipients) => {
                let actor_ids: Vec<plexspaces::actor::types::ActorId> =
                    recipients.into_iter().map(|id| id.to_string()).collect();
                let duration = start_time.elapsed();
                metrics::histogram!(
                    "plexspaces_wasm_process_groups_publish_to_group_duration_seconds"
                )
                .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_process_groups_publish_to_group_success_total")
                    .increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(group_name = %group_name, topic = ?topic, recipients = actor_ids.len(), "ProcessGroup publish_to_group succeeded");
                }
                Ok(actor_ids)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_process_groups_publish_to_group_errors_total")
                    .increment(1);
                let error_code = if e.to_string().contains("not found") {
                    "actor-not-found"
                } else {
                    "internal"
                };
                tracing::warn!(group_name = %group_name, topic = ?topic, error = %e, "ProcessGroup publish_to_group failed");
                Err(make_actor_error(
                    error_code,
                    crate::simple_component_host::guest_group_error(&e),
                ))
            }
        }
    }
}

#[cfg(feature = "component-model")]
/// `locks` interface: distributed locks scoped to the guest's tenant and namespace.
pub struct LocksImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::locks::Host for LocksImpl {
    async fn acquire(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        lock_key: String,
        holder_id: String,
        lease_duration_ms: u64,
    ) -> Result<plexspaces::actor::locks::Lock, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_locks_acquire_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_locks_acquire",
            actor_id = %self.actor_id,
            lock_key = %lock_key,
            holder_id = %holder_id,
            lease_duration_ms = lease_duration_ms
        )
        .entered();

        let lock_manager = self.host_functions.lock_manager().ok_or_else(|| {
            make_actor_error("internal", "LockManager not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();
        let lease_duration_secs = (lease_duration_ms / 1000) as u32;

        let options = plexspaces_actor::AcquireLockOptions {
            lock_key: lock_key.clone(),
            holder_id: holder_id.clone(),
            lease_duration_secs,
            additional_wait_time_ms: 0,
            refresh_period_ms: 0,
            metadata: std::collections::HashMap::new(),
        };

        // Drop span before await to ensure Send
        drop(_span);
        match lock_manager.acquire_lock(&request_ctx, options).await {
            Ok(lock) => {
                // Convert proto Lock to WIT Lock
                let expires_at_ms = lock
                    .expires_at
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);
                let last_heartbeat_ms = lock
                    .last_heartbeat
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);

                let wit_lock = plexspaces::actor::locks::Lock {
                    lock_key: lock.lock_key,
                    holder_id: lock.holder_id,
                    version: lock.version,
                    locked: lock.locked,
                    lease_duration_secs: lock.lease_duration_secs,
                    expires_at: expires_at_ms,
                    last_heartbeat: last_heartbeat_ms,
                };

                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_locks_acquire_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_locks_acquire_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(lock_key = %lock_key, holder_id = %holder_id, "Lock acquire succeeded");
                }
                Ok(wit_lock)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_locks_acquire_errors_total").increment(1);
                let error_code = "internal";
                tracing::warn!(lock_key = %lock_key, holder_id = %holder_id, error = %e, "Lock acquire failed");
                Err(make_actor_error(
                    error_code,
                    format!("Lock acquire failed: {}", e),
                ))
            }
        }
    }

    async fn renew(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        lock_key: String,
        holder_id: String,
        version: String,
        lease_duration_ms: u64,
    ) -> Result<plexspaces::actor::locks::Lock, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_locks_renew_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_locks_renew",
            actor_id = %self.actor_id,
            lock_key = %lock_key,
            holder_id = %holder_id,
            version = %version,
            lease_duration_ms = lease_duration_ms
        )
        .entered();

        let lock_manager = self.host_functions.lock_manager().ok_or_else(|| {
            make_actor_error("internal", "LockManager not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();
        let lease_duration_secs = (lease_duration_ms / 1000) as u32;

        let options = plexspaces_actor::RenewLockOptions {
            lock_key: lock_key.clone(),
            holder_id: holder_id.clone(),
            version: version.clone(),
            lease_duration_secs,
            metadata: std::collections::HashMap::new(),
        };

        // Drop span before await to ensure Send
        drop(_span);
        match lock_manager.renew_lock(&request_ctx, options).await {
            Ok(lock) => {
                // Convert proto Lock to WIT Lock
                let expires_at_ms = lock
                    .expires_at
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);
                let last_heartbeat_ms = lock
                    .last_heartbeat
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);

                let wit_lock = plexspaces::actor::locks::Lock {
                    lock_key: lock.lock_key,
                    holder_id: lock.holder_id,
                    version: lock.version,
                    locked: lock.locked,
                    lease_duration_secs: lock.lease_duration_secs,
                    expires_at: expires_at_ms,
                    last_heartbeat: last_heartbeat_ms,
                };

                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_locks_renew_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_locks_renew_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(lock_key = %lock_key, holder_id = %holder_id, version = %version, "Lock renew succeeded");
                }
                Ok(wit_lock)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_locks_renew_errors_total").increment(1);
                let error_code = if e.to_string().contains("version mismatch") {
                    "internal"
                } else if e.to_string().contains("not found") {
                    "actor-not-found"
                } else {
                    "internal"
                };
                tracing::warn!(lock_key = %lock_key, holder_id = %holder_id, version = %version, error = %e, "Lock renew failed");
                Err(make_actor_error(
                    error_code,
                    format!("Lock renew failed: {}", e),
                ))
            }
        }
    }

    async fn release(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        lock_key: String,
        holder_id: String,
        version: String,
        delete_lock: bool,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_locks_release_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_locks_release",
            actor_id = %self.actor_id,
            lock_key = %lock_key,
            holder_id = %holder_id,
            version = %version,
            delete_lock = delete_lock
        )
        .entered();

        let lock_manager = self.host_functions.lock_manager().ok_or_else(|| {
            make_actor_error("internal", "LockManager not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();

        let options = plexspaces_actor::ReleaseLockOptions {
            lock_key: lock_key.clone(),
            holder_id: holder_id.clone(),
            version: version.clone(),
            delete_lock,
        };

        // Drop span before await to ensure Send
        drop(_span);
        match lock_manager.release_lock(&request_ctx, options).await {
            Ok(()) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_locks_release_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_locks_release_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(lock_key = %lock_key, holder_id = %holder_id, version = %version, "Lock release succeeded");
                }
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_locks_release_errors_total").increment(1);
                let error_code = if e.to_string().contains("version mismatch") {
                    "internal"
                } else if e.to_string().contains("not found") {
                    "actor-not-found"
                } else {
                    "internal"
                };
                tracing::warn!(lock_key = %lock_key, holder_id = %holder_id, version = %version, error = %e, "Lock release failed");
                Err(make_actor_error(
                    error_code,
                    format!("Lock release failed: {}", e),
                ))
            }
        }
    }

    async fn try_acquire(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        lock_key: String,
        holder_id: String,
        lease_duration_ms: u64,
    ) -> Result<Option<plexspaces::actor::locks::Lock>, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_locks_try_acquire_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_locks_try_acquire",
            actor_id = %self.actor_id,
            lock_key = %lock_key,
            holder_id = %holder_id,
            lease_duration_ms = lease_duration_ms
        )
        .entered();

        let lock_manager = self.host_functions.lock_manager().ok_or_else(|| {
            make_actor_error("internal", "LockManager not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();
        let lease_duration_secs = (lease_duration_ms / 1000) as u32;

        let options = plexspaces_actor::AcquireLockOptions {
            lock_key: lock_key.clone(),
            holder_id: holder_id.clone(),
            lease_duration_secs,
            additional_wait_time_ms: 0, // Try once, no retry
            refresh_period_ms: 0,
            metadata: std::collections::HashMap::new(),
        };

        // Drop span before await to ensure Send
        drop(_span);
        match lock_manager.acquire_lock(&request_ctx, options).await {
            Ok(lock) => {
                // Convert proto Lock to WIT Lock
                let expires_at_ms = lock
                    .expires_at
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);
                let last_heartbeat_ms = lock
                    .last_heartbeat
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);

                let wit_lock = plexspaces::actor::locks::Lock {
                    lock_key: lock.lock_key,
                    holder_id: lock.holder_id,
                    version: lock.version,
                    locked: lock.locked,
                    lease_duration_secs: lock.lease_duration_secs,
                    expires_at: expires_at_ms,
                    last_heartbeat: last_heartbeat_ms,
                };

                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_locks_try_acquire_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_locks_try_acquire_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(lock_key = %lock_key, holder_id = %holder_id, "Lock try_acquire succeeded");
                }
                Ok(Some(wit_lock))
            }
            Err(e) => {
                // If lock is already held, return None (non-blocking)
                if e.to_string().contains("already held") {
                    let duration = start_time.elapsed();
                    metrics::histogram!("plexspaces_wasm_locks_try_acquire_duration_seconds")
                        .record(duration.as_secs_f64());
                    metrics::counter!("plexspaces_wasm_locks_try_acquire_success_total")
                        .increment(1);
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        tracing::debug!(lock_key = %lock_key, holder_id = %holder_id, "Lock try_acquire returned None (lock held)");
                    }
                    Ok(None)
                } else {
                    metrics::counter!("plexspaces_wasm_locks_try_acquire_errors_total")
                        .increment(1);
                    tracing::warn!(lock_key = %lock_key, holder_id = %holder_id, error = %e, "Lock try_acquire failed");
                    Err(make_actor_error(
                        "internal",
                        format!("Lock try_acquire failed: {}", e),
                    ))
                }
            }
        }
    }

    async fn get_lock(
        &mut self,
        _ctx: plexspaces::actor::types::Context,
        lock_key: String,
    ) -> Result<Option<plexspaces::actor::locks::Lock>, plexspaces::actor::types::ActorError> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_locks_get_lock_total").increment(1);
        let _span = tracing::span!(
            tracing::Level::DEBUG,
            "wasm_locks_get_lock",
            actor_id = %self.actor_id,
            lock_key = %lock_key
        )
        .entered();

        let lock_manager = self.host_functions.lock_manager().ok_or_else(|| {
            make_actor_error("internal", "LockManager not configured".to_string())
        })?;

        let request_ctx = self.host_functions.request_context();

        // Drop span before await to ensure Send
        drop(_span);
        match lock_manager.get_lock(&request_ctx, &lock_key).await {
            Ok(Some(lock)) => {
                // Convert proto Lock to WIT Lock
                let expires_at_ms = lock
                    .expires_at
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);
                let last_heartbeat_ms = lock
                    .last_heartbeat
                    .map(|ts| (ts.seconds as u64 * 1000) + (ts.nanos as u64 / 1_000_000))
                    .unwrap_or(0);

                let wit_lock = plexspaces::actor::locks::Lock {
                    lock_key: lock.lock_key,
                    holder_id: lock.holder_id,
                    version: lock.version,
                    locked: lock.locked,
                    lease_duration_secs: lock.lease_duration_secs,
                    expires_at: expires_at_ms,
                    last_heartbeat: last_heartbeat_ms,
                };

                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_locks_get_lock_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_locks_get_lock_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(lock_key = %lock_key, "Lock get_lock succeeded");
                }
                Ok(Some(wit_lock))
            }
            Ok(None) => {
                let duration = start_time.elapsed();
                metrics::histogram!("plexspaces_wasm_locks_get_lock_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_locks_get_lock_success_total").increment(1);
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(lock_key = %lock_key, "Lock get_lock returned None");
                }
                Ok(None)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_locks_get_lock_errors_total").increment(1);
                tracing::warn!(lock_key = %lock_key, error = %e, "Lock get_lock failed");
                Err(make_actor_error(
                    "internal",
                    format!("Lock get_lock failed: {}", e),
                ))
            }
        }
    }
}

#[cfg(feature = "component-model")]
/// `registry` interface: object-registry lookups scoped to the guest's tenant and namespace.
pub struct RegistryImpl {
    /// Actor these host calls act for; its tenant and namespace scope every call.
    pub actor_id: ActorId,
    /// Node services the host calls delegate to.
    pub host_functions: Arc<HostFunctions>,
}

#[cfg(feature = "component-model")]
impl RegistryImpl {
    /// Build a RequestContext from the trusted tenant_id and namespace the application was
    /// deployed with. A namespace the guest names in a request is ignored: registry entries are
    /// scoped to the deployed namespace, so a guest cannot read or write another namespace's.
    fn request_ctx(host_functions: &HostFunctions, actor_id: &ActorId) -> RequestContext {
        let ns = if host_functions.default_namespace.is_empty() {
            actor_id.namespace()
        } else {
            &host_functions.default_namespace
        };
        // The deployed-code context: the deploy-time tenant and namespace (never guest values)
        // with the application's declared grant.
        RequestContext::deployed_code(
            host_functions.tenant_id.clone(),
            ns.to_string(),
            host_functions.allowed_namespaces(),
        )
    }

    /// Encode a proto ObjectRegistration as proto wire bytes for return to WASM guest.
    fn encode_reg(proto: &plexspaces_proto::object_registry::v1::ObjectRegistration) -> Vec<u8> {
        use prost::Message;
        let resp = plexspaces_proto::object_registry::v1::LookupResponse {
            request_id: ulid::Ulid::new().to_string(),
            registration: Some(proto.clone()),
            found: true,
        };
        resp.encode_to_vec()
    }
}

/// Admits a guest's registration as the gRPC door does: a NODE row, or an application row naming
/// another node, is refused; every other row is stamped with the node's own id and address.
/// Without a node identity it fails closed (docs/security.md, "Application registrations").
#[cfg(feature = "component-model")]
pub(crate) fn admit_guest_registration(
    host_functions: &HostFunctions,
    registration: &mut plexspaces_proto::object_registry::v1::ObjectRegistration,
) -> Result<(), plexspaces::actor::types::ActorError> {
    let (node_id, address) = (&host_functions.node_id, &host_functions.node_grpc_address);
    if node_id.is_empty() || address.is_empty() {
        return Err(make_actor_error(
            "invalid-input",
            "registry register: registrations need a node identity",
        ));
    }
    plexspaces_actor::object_registrations::admit_tenant_registration(
        registration,
        node_id,
        address,
    )
    .map_err(|refusal| {
        make_actor_error(
            "invalid-input",
            format!("registry register: {}", refusal.message()),
        )
    })
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::registry::Host for RegistryImpl {
    async fn register(
        &mut self,
        request: Vec<u8>,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        use prost::Message;
        metrics::counter!("plexspaces_wasm_registry_register_total").increment(1);
        let req =
            plexspaces_proto::object_registry::v1::RegisterRequest::decode(request.as_slice())
                .map_err(|e| {
                    make_actor_error("invalid-input", format!("registry register: {}", e))
                })?;

        let mut registration = req.registration.ok_or_else(|| {
            make_actor_error(
                "invalid-input",
                "registry register: missing registration".to_string(),
            )
        })?;
        let object_id = registration.object_id.clone();

        admit_guest_registration(&self.host_functions, &mut registration)?;

        let registry = self.host_functions.object_registry().ok_or_else(|| {
            make_actor_error("internal", "ObjectRegistry not configured".to_string())
        })?;

        let request_ctx = Self::request_ctx(&self.host_functions, &self.actor_id);
        // As the gRPC service does: an id that parses as a canonical actor id names a namespace.
        plexspaces_actor::grpc_request_context::authorize_if_canonical(
            &request_ctx,
            &registration.object_id,
        )
        .map_err(|denied| make_actor_error("invalid-input", denied.message().to_string()))?;

        match registry.register(&request_ctx, registration).await {
            Ok(()) => {
                metrics::counter!("plexspaces_wasm_registry_register_success_total").increment(1);
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_registry_register_errors_total").increment(1);
                tracing::warn!(object_id = %object_id, error = %e, "Registry register failed");
                Err(make_actor_error(
                    "internal",
                    format!("Registry register failed: {}", e),
                ))
            }
        }
    }

    async fn unregister(
        &mut self,
        request: Vec<u8>,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        use prost::Message;
        metrics::counter!("plexspaces_wasm_registry_unregister_total").increment(1);
        let req =
            plexspaces_proto::object_registry::v1::UnregisterRequest::decode(request.as_slice())
                .map_err(|e| {
                    make_actor_error("invalid-input", format!("registry unregister: {}", e))
                })?;

        let registry = self.host_functions.object_registry().ok_or_else(|| {
            make_actor_error("internal", "ObjectRegistry not configured".to_string())
        })?;

        let request_ctx = Self::request_ctx(&self.host_functions, &self.actor_id);
        let object_type = guest_object_type(req.object_type)?;

        match registry
            .unregister(&request_ctx, object_type, &req.object_id)
            .await
        {
            Ok(()) => {
                metrics::counter!("plexspaces_wasm_registry_unregister_success_total").increment(1);
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_registry_unregister_errors_total").increment(1);
                tracing::warn!(object_id = %req.object_id, error = %e, "Registry unregister failed");
                let code = if e.to_string().contains("not found") {
                    "actor-not-found"
                } else {
                    "internal"
                };
                Err(make_actor_error(
                    code,
                    format!("Registry unregister failed: {}", e),
                ))
            }
        }
    }

    async fn lookup(
        &mut self,
        request: Vec<u8>,
    ) -> Result<Vec<u8>, plexspaces::actor::types::ActorError> {
        use prost::Message;
        metrics::counter!("plexspaces_wasm_registry_lookup_total").increment(1);
        let req = plexspaces_proto::object_registry::v1::LookupRequest::decode(request.as_slice())
            .map_err(|e| make_actor_error("invalid-input", format!("registry lookup: {}", e)))?;

        let registry = self.host_functions.object_registry().ok_or_else(|| {
            make_actor_error("internal", "ObjectRegistry not configured".to_string())
        })?;

        let request_ctx = Self::request_ctx(&self.host_functions, &self.actor_id);
        if !req.alias.is_empty() {
            match registry.lookup_by_alias(&request_ctx, &req.alias).await {
                Ok(Some(proto_reg)) => {
                    metrics::counter!("plexspaces_wasm_registry_lookup_success_total").increment(1);
                    return Ok(Self::encode_reg(&proto_reg));
                }
                Ok(None) => {
                    metrics::counter!("plexspaces_wasm_registry_lookup_success_total").increment(1);
                    return Ok(Vec::new());
                }
                Err(e) => {
                    metrics::counter!("plexspaces_wasm_registry_lookup_errors_total").increment(1);
                    return Err(make_actor_error(
                        "internal",
                        format!("Registry lookup_by_alias failed: {}", e),
                    ));
                }
            }
        }

        let object_type = guest_object_type(req.object_type)?;
        match registry
            .lookup(&request_ctx, &req.object_id, Some(object_type))
            .await
        {
            Ok(Some(proto_reg)) => {
                metrics::counter!("plexspaces_wasm_registry_lookup_success_total").increment(1);
                Ok(Self::encode_reg(&proto_reg))
            }
            Ok(None) => {
                metrics::counter!("plexspaces_wasm_registry_lookup_success_total").increment(1);
                Ok(Vec::new())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_registry_lookup_errors_total").increment(1);
                tracing::warn!(object_id = %req.object_id, error = %e, "Registry lookup failed");
                Err(make_actor_error(
                    "internal",
                    format!("Registry lookup failed: {}", e),
                ))
            }
        }
    }

    async fn discover(
        &mut self,
        request: Vec<u8>,
    ) -> Result<Vec<u8>, plexspaces::actor::types::ActorError> {
        use prost::Message;
        metrics::counter!("plexspaces_wasm_registry_discover_total").increment(1);
        let req =
            plexspaces_proto::object_registry::v1::DiscoverRequest::decode(request.as_slice())
                .map_err(|e| {
                    make_actor_error("invalid-input", format!("registry discover: {}", e))
                })?;

        let registry = self.host_functions.object_registry().ok_or_else(|| {
            make_actor_error("internal", "ObjectRegistry not configured".to_string())
        })?;

        let request_ctx = Self::request_ctx(&self.host_functions, &self.actor_id);
        // The same request mapping and paging as the gRPC Discover, so a guest sees one contract.
        let plexspaces_service_traits::DiscoverQuery { options, page_size } =
            plexspaces_service_traits::DiscoverQuery::from_request(&req).map_err(|e| {
                make_actor_error("invalid-input", format!("registry discover: {}", e))
            })?;

        match registry.discover(&request_ctx, options).await {
            Ok(fetched) => {
                metrics::counter!("plexspaces_wasm_registry_discover_success_total").increment(1);
                Ok(
                    plexspaces_service_traits::DiscoverPage::new(fetched, page_size)
                        .into_response(req.request_id)
                        .encode_to_vec(),
                )
            }
            Err(e)
                if matches!(
                    e.downcast_ref::<plexspaces_actor::object_registry::ObjectRegistryError>(),
                    Some(plexspaces_actor::object_registry::ObjectRegistryError::InvalidInput(_))
                ) =>
            {
                // A cursor outside the caller's tenant or namespace is the guest's mistake.
                metrics::counter!("plexspaces_wasm_registry_discover_errors_total").increment(1);
                Err(make_actor_error(
                    "invalid-input",
                    format!("registry discover: {}", e),
                ))
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_registry_discover_errors_total").increment(1);
                tracing::warn!(error = %e, "Registry discover failed");
                Err(make_actor_error(
                    "internal",
                    format!("Registry discover failed: {}", e),
                ))
            }
        }
    }

    async fn heartbeat(
        &mut self,
        request: Vec<u8>,
    ) -> Result<(), plexspaces::actor::types::ActorError> {
        use prost::Message;
        metrics::counter!("plexspaces_wasm_registry_heartbeat_total").increment(1);
        let req =
            plexspaces_proto::object_registry::v1::HeartbeatRequest::decode(request.as_slice())
                .map_err(|e| {
                    make_actor_error("invalid-input", format!("registry heartbeat: {}", e))
                })?;

        let registry = self.host_functions.object_registry().ok_or_else(|| {
            make_actor_error("internal", "ObjectRegistry not configured".to_string())
        })?;

        let request_ctx = Self::request_ctx(&self.host_functions, &self.actor_id);
        let object_type = guest_object_type(req.object_type)?;

        match registry
            .heartbeat(&request_ctx, object_type, &req.object_id)
            .await
        {
            Ok(()) => {
                metrics::counter!("plexspaces_wasm_registry_heartbeat_success_total").increment(1);
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_registry_heartbeat_errors_total").increment(1);
                tracing::warn!(object_id = %req.object_id, error = %e, "Registry heartbeat failed");
                Err(make_actor_error(
                    "internal",
                    format!("Registry heartbeat failed: {}", e),
                ))
            }
        }
    }

    async fn lookup_by_alias(
        &mut self,
        alias: String,
    ) -> Result<Vec<u8>, plexspaces::actor::types::ActorError> {
        metrics::counter!("plexspaces_wasm_registry_lookup_by_alias_total").increment(1);

        let registry = self.host_functions.object_registry().ok_or_else(|| {
            make_actor_error("internal", "ObjectRegistry not configured".to_string())
        })?;

        let request_ctx = Self::request_ctx(&self.host_functions, &self.actor_id);

        match registry.lookup_by_alias(&request_ctx, &alias).await {
            Ok(Some(proto_reg)) => {
                metrics::counter!("plexspaces_wasm_registry_lookup_by_alias_success_total")
                    .increment(1);
                Ok(Self::encode_reg(&proto_reg))
            }
            Ok(None) => {
                metrics::counter!("plexspaces_wasm_registry_lookup_by_alias_success_total")
                    .increment(1);
                Ok(Vec::new())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_registry_lookup_by_alias_errors_total")
                    .increment(1);
                tracing::warn!(alias = %alias, error = %e, "Registry lookup_by_alias failed");
                Err(make_actor_error(
                    "internal",
                    format!("Registry lookup_by_alias failed: {}", e),
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Outbox host implementation
// ---------------------------------------------------------------------------

#[cfg(feature = "component-model")]
/// `outbox` interface: reliable outbound delivery with the shared per-scope flow control.
pub struct OutboxImpl {
    actor_id: ActorId,
    host_functions: Arc<HostFunctions>,
    retry_policy: plexspaces_proto::common::v1::RetryPolicy,
}

#[cfg(feature = "component-model")]
impl OutboxImpl {
    /// Creates the interface with the default retry policy.
    pub fn new(actor_id: ActorId, host_functions: Arc<HostFunctions>) -> Self {
        Self {
            actor_id,
            host_functions,
            retry_policy: plexspaces_common::retry::default_retry_policy(),
        }
    }
}

#[cfg(feature = "component-model")]
impl plexspaces::actor::outbox::Host for OutboxImpl {
    async fn outbox_dispatch(
        &mut self,
        _ctx: String,
        _dispatcher_id: String,
        target_actor_ids: Vec<String>,
        payload: plexspaces::actor::types::Payload,
        message_type: String,
        idempotency_key: String,
        conflict_resolution: String,
    ) -> Result<String, plexspaces::actor::types::ActorError> {
        let actor_id = self.actor_id.to_string();
        let outbox = self.host_functions.outbox_scope()?;
        crate::outbox_host::outbox_dispatch_impl(
            self.host_functions.as_ref(),
            &outbox,
            &self.retry_policy,
            &actor_id,
            &target_actor_ids,
            &payload,
            &message_type,
            &idempotency_key,
            &conflict_resolution,
        )
        .await
    }

    async fn outbox_status(
        &mut self,
        _ctx: String,
        dispatcher_id: String,
    ) -> Result<String, plexspaces::actor::types::ActorError> {
        let outbox = self.host_functions.outbox_scope()?;
        Ok(crate::outbox_host::outbox_status_impl(
            &dispatcher_id,
            &outbox,
        ))
    }
}

/// The object type a guest names in a registry call. Ids are unique per object type, so the
/// registry needs a concrete one: a guest that names none (or an unknown one) is refused, like
/// the gRPC `ObjectRegistryService` refuses it, instead of being silently treated as an actor.
fn guest_object_type(
    raw: i32,
) -> Result<plexspaces_proto::object_registry::v1::ObjectType, plexspaces::actor::types::ActorError>
{
    use plexspaces_proto::object_registry::v1::ObjectType;
    ObjectType::try_from(raw)
        .ok()
        .filter(|t| *t != ObjectType::ObjectTypeUnspecified)
        .ok_or_else(|| make_actor_error("invalid-input", "object_type is required".to_string()))
}

#[cfg(all(test, feature = "component-model"))]
mod guest_object_type_tests {
    use super::guest_object_type;
    use plexspaces_proto::object_registry::v1::ObjectType;

    #[test]
    fn a_guest_must_name_a_known_object_type() {
        assert_eq!(
            guest_object_type(ObjectType::ObjectTypeApplication as i32).unwrap(),
            ObjectType::ObjectTypeApplication
        );
        for unnamed in [ObjectType::ObjectTypeUnspecified as i32, 9_999] {
            assert_eq!(
                guest_object_type(unnamed).unwrap_err(),
                r#"{"code":"invalid-input","message":"object_type is required"}"#,
                "{unnamed} is refused, not treated as an actor"
            );
        }
    }
}

#[cfg(all(test, feature = "component-model"))]
mod send_error_code_tests {
    use super::send_error_code;
    use crate::host_functions::{GuestSendError, SendErrorKind};

    #[test]
    fn each_kind_has_its_own_guest_code() {
        let code = |kind| send_error_code(&GuestSendError::new(kind, "x"));
        assert_eq!(code(SendErrorKind::ResourceExhausted), "resource-exhausted");
        assert_eq!(code(SendErrorKind::Timeout), "timeout");
        assert_eq!(code(SendErrorKind::ActorNotFound), "actor-not-found");
        assert_eq!(code(SendErrorKind::Internal), "internal");
    }

    #[test]
    fn the_message_text_never_changes_the_code() {
        // Unclassified errors are internal, whatever words the text happens to contain
        // (an actor named `timeout-worker`, text that mentions RESOURCE_EXHAUSTED).
        for text in [
            "send to timeout-worker failed",
            "actor not found: a//b::c@d",
            "RESOURCE_EXHAUSTED: mailbox full (retry_after_ms=250)",
        ] {
            assert_eq!(
                send_error_code(&GuestSendError::from(text)),
                "internal",
                "{text}"
            );
        }
    }
}
