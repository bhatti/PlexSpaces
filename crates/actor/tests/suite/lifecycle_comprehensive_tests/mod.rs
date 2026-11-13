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

//! Comprehensive tests for Actor lifecycle hooks, split by hook (shared actor lives here) (production-grade, all scenarios/edge cases)
//!
//! Tests cover:
//! - init() success/failure scenarios
//! - terminate() during graceful shutdown
//! - terminate() during crash
//! - handle_exit() with trap_exit=true/false
//! - EXIT message handling
//! - Edge cases (concurrent calls, multiple calls, etc.)

use super::test_actor_helpers::actor_with_default_service_locator;
use async_trait::async_trait;
use plexspaces_actor::Actor;
use plexspaces_actor::{
    ActorContext, ActorError, ActorId, BehaviorError, ExitAction, ExitReason,
    Message,
};
use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use ulid::Ulid;

pub(super) fn linked_actor_id(name: &str) -> ActorId {
    ActorId::new(
        name.to_string(),
        "gen_server".to_string(),
        "namespace".to_string(),
        "test-node".to_string(),
    )
    .expect("linked actor id should be valid")
}

/// Test actor that tracks all lifecycle hook calls with atomic counters
pub(super) struct ComprehensiveLifecycleActor {
    init_called: Arc<AtomicBool>,
    init_call_count: Arc<AtomicU32>,
    init_result: Arc<std::sync::Mutex<Result<(), String>>>,
    terminate_called: Arc<AtomicBool>,
    terminate_call_count: Arc<AtomicU32>,
    terminate_reason: Arc<std::sync::Mutex<Option<ExitReason>>>,
    handle_exit_called: Arc<AtomicBool>,
    handle_exit_call_count: Arc<AtomicU32>,
    handle_exit_action: Arc<std::sync::Mutex<Option<ExitAction>>>,
    handle_exit_from: Arc<std::sync::Mutex<Option<String>>>,
    handle_exit_reason: Arc<std::sync::Mutex<Option<ExitReason>>>,
    message_count: Arc<AtomicU32>,
}

impl ComprehensiveLifecycleActor {
    fn new() -> Self {
        Self {
            init_called: Arc::new(AtomicBool::new(false)),
            init_call_count: Arc::new(AtomicU32::new(0)),
            init_result: Arc::new(std::sync::Mutex::new(Ok(()))),
            terminate_called: Arc::new(AtomicBool::new(false)),
            terminate_call_count: Arc::new(AtomicU32::new(0)),
            terminate_reason: Arc::new(std::sync::Mutex::new(None)),
            handle_exit_called: Arc::new(AtomicBool::new(false)),
            handle_exit_call_count: Arc::new(AtomicU32::new(0)),
            handle_exit_action: Arc::new(std::sync::Mutex::new(None)),
            handle_exit_from: Arc::new(std::sync::Mutex::new(None)),
            handle_exit_reason: Arc::new(std::sync::Mutex::new(None)),
            message_count: Arc::new(AtomicU32::new(0)),
        }
    }

    fn with_init_error(self, error: String) -> Self {
        *self.init_result.lock().unwrap() = Err(error);
        self
    }

    fn with_handle_exit_action(self, action: ExitAction) -> Self {
        *self.handle_exit_action.lock().unwrap() = Some(action);
        self
    }

}

#[async_trait]
impl plexspaces_actor::Actor for ComprehensiveLifecycleActor {
    async fn init(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        self.init_called.store(true, Ordering::SeqCst);
        self.init_call_count.fetch_add(1, Ordering::SeqCst);

        let result = self.init_result.lock().unwrap().clone();
        result.map_err(|e| ActorError::InvalidState(e))
    }

    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        self.message_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        reason: &ExitReason,
    ) -> Result<(), ActorError> {
        self.terminate_called.store(true, Ordering::SeqCst);
        self.terminate_call_count.fetch_add(1, Ordering::SeqCst);
        *self.terminate_reason.lock().unwrap() = Some(reason.clone());
        Ok(())
    }

    async fn handle_exit(
        &mut self,
        _ctx: &ActorContext,
        from: &ActorId,
        reason: &ExitReason,
    ) -> Result<ExitAction, ActorError> {
        self.handle_exit_called.store(true, Ordering::SeqCst);
        self.handle_exit_call_count.fetch_add(1, Ordering::SeqCst);
        *self.handle_exit_from.lock().unwrap() = Some(from.to_string());
        *self.handle_exit_reason.lock().unwrap() = Some(reason.clone());

        // Return configured action or default to Propagate
        let action = self
            .handle_exit_action
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(ExitAction::ExitActionPropagate);
        Ok(action)
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}

mod edge_cases;
mod exit;
mod init;
mod terminate;
