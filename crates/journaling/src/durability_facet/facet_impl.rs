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

//! The [`Facet`] trait implementation for [`DurabilityFacet`].
//!
//! Why separate: the trait methods are thin glue; the behavior lives in `attach`, `journal`
//! and `checkpointing`.

use super::journal::Processed;
use super::DurabilityFacet;
use async_trait::async_trait;
use plexspaces_facet::{ErrorHandling, ExitReason, Facet, FacetError, InterceptResult};
use serde_json::Value;
use std::collections::HashMap;

#[async_trait]
impl Facet for DurabilityFacet {
    fn facet_type(&self) -> &str {
        "durability"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        self.activate(actor_id, &config).await
    }

    /// Saves a checkpoint when the actor receives an EXIT signal from a linked actor, so
    /// durability state is persisted before the actor terminates. Only called when the actor
    /// traps exits, after `Actor::handle_exit()`.
    async fn on_exit(
        &mut self,
        _actor_id: &str,
        _from: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        self.checkpoint_on_exit().await;
        Ok(())
    }

    /// DOWN notifications are informational; journaling is actor-specific so nothing to do.
    async fn on_down(
        &mut self,
        _actor_id: &str,
        _monitored_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        Ok(())
    }

    /// Flushes the journal, then releases everything bound to the actor. The binding is
    /// released even when the flush fails, so a failed detach cannot leave the actor's context
    /// referenced by this facet.
    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        let flushed = self.storage.flush().await;
        self.reset_attachment();
        flushed.map_err(|e| FacetError::DetachmentFailed(e.to_string()))
    }

    async fn on_terminate_start(
        &mut self,
        _actor_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        self.checkpoint_on_stop().await
    }

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        let attached = self.attached_for_intercept()?;
        self.journal_message_received(attached, method, args, headers)
            .await?;
        Ok(InterceptResult::Continue)
    }

    async fn after_method(
        &self,
        _method: &str,
        _args: &[u8],
        _result: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        let attached = self.attached_for_intercept()?;
        // No open message means this facet never journaled the message's arrival (an earlier
        // facet short-circuited it, or journaling it failed): there is nothing to close.
        if !self.context.message_open() {
            return Ok(InterceptResult::Continue);
        }
        self.journal_message_processed(attached, Processed::Success)
            .await?;
        self.checkpoint_if_due(attached).await?;
        Ok(InterceptResult::Continue)
    }

    /// Journals the failure so recovery does not re-run a message that already failed.
    async fn on_error(&self, _method: &str, error: &str) -> Result<ErrorHandling, FacetError> {
        let attached = self.attached_for_intercept()?;
        if !self.context.message_open() {
            return Ok(ErrorHandling::Propagate);
        }
        self.journal_message_processed(attached, Processed::Failure(error))
            .await?;
        Ok(ErrorHandling::Propagate)
    }

    fn get_config(&self) -> Value {
        self.config_value.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}
