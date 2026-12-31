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

//! Per-message journaling: the `MessageReceived` entry before a method runs and the
//! `MessageProcessed` entry after it (success or failure).
//!
//! Why separate: this is the hot path (two storage writes per actor message), so it is kept
//! small, allocation-light and free of replay or checkpoint concerns. Side effects recorded by
//! the handler are journaled by the execution context as each step completes, between these
//! two entries.

use super::{Attached, DurabilityFacet};
use crate::{Entry, MessageProcessed, MessageReceived, ProcessingResult};
use plexspaces_facet::FacetError;
use std::collections::HashMap;
use std::time::Instant;

/// How a message finished, as journaled in its `MessageProcessed` entry.
pub(super) enum Processed<'a> {
    /// The handler returned successfully.
    Success,
    /// The handler failed with this message.
    Failure(&'a str),
}

fn journal_error(e: impl std::fmt::Display) -> FacetError {
    FacetError::InterceptionFailed(e.to_string())
}

impl DurabilityFacet {
    /// The attach state, or the error facet interceptors report when not attached.
    pub(super) fn attached_for_intercept(&self) -> Result<&Attached, FacetError> {
        self.attached.as_ref().ok_or_else(|| {
            FacetError::InterceptionFailed("durability facet is not attached".to_string())
        })
    }

    /// Opens the message. In `all` mode its `MessageReceived` entry is written now; in
    /// `on_change` mode it is held back until the message proves worth journaling.
    pub(super) async fn journal_message_received(
        &self,
        attached: &Attached,
        method: &str,
        args: &[u8],
        headers: &HashMap<String, String>,
    ) -> Result<(), FacetError> {
        let received = MessageReceived {
            message_id: ulid::Ulid::new().to_string(),
            sender_id: String::new(),
            message_type: method.to_string(),
            payload: args.to_vec(),
            metadata: headers.clone(),
        };
        if self.journals_on_change() {
            self.context.begin_deferred_message(received);
            return Ok(());
        }
        let start = Instant::now();
        let sequence = self
            .context
            .append(Entry::MessageReceived(received))
            .await
            .map_err(journal_error)?;
        attached
            .metrics
            .append_received
            .record(start.elapsed().as_secs_f64());
        self.context.begin_message(sequence);
        Ok(())
    }

    /// Journals the `MessageProcessed` entry that closes the current message and drops its
    /// side-effect steps, even when journaling fails. In `on_change` mode a successful message
    /// that changed nothing writes no entry at all.
    pub(super) async fn journal_message_processed(
        &self,
        attached: &Attached,
        processed: Processed<'_>,
    ) -> Result<(), FacetError> {
        let failed = matches!(processed, Processed::Failure(_));
        let (result, error_message) = match processed {
            Processed::Success => (ProcessingResult::ProcessingResultSuccess, String::new()),
            Processed::Failure(error) => {
                (ProcessingResult::ProcessingResultError, error.to_string())
            }
        };
        let start = Instant::now();
        // Handlers answer their senders directly, so facets never see a reply payload.
        let written = self
            .context
            .finish_message(
                MessageProcessed {
                    message_id: ulid::Ulid::new().to_string(),
                    result: result as i32,
                    error_message,
                    response_payload: Vec::new(),
                },
                failed,
            )
            .await
            .map_err(journal_error)?;
        // A skipped message wrote nothing; recording it would drag the latency histogram to zero.
        if written {
            attached
                .metrics
                .append_processed
                .record(start.elapsed().as_secs_f64());
        }
        Ok(())
    }
}
