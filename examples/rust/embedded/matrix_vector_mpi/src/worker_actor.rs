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

//! Worker Actor for Matrix-Vector Multiplication
//!
//! Each shard of the worker group reads its rows and the broadcast vector from the actor's
//! tenant/namespace TupleSpace, computes its slice of the product and writes the partial result
//! back for the gather. It never signals completion itself: the framework barrier acknowledges
//! the group once every shard has drained its mailbox.
//!
//! Uses SDK annotations:
//! - `#[event_actor]` - GenEvent behavior (fire-and-forget)
//! - `#[plexspaces_handlers(event)]` - Generates EventHandler dispatch
//! - `#[handler("Compute", cast)]` - Fire-and-forget handler

use crate::mpi_ops::{read_assigned_rows, read_vector, write_partial_result};
use crate::problem::multiply_rows;
use plexspaces_sdk::{event_actor, plexspaces_handlers, ActorContext, BehaviorError, Message};
use std::time::Instant;

/// Worker Actor
#[event_actor]
pub struct WorkerActor {
    worker_id: usize,
}

impl WorkerActor {
    /// Create the worker that owns the rows scattered to `worker_id`.
    pub fn new(worker_id: usize) -> Self {
        Self { worker_id }
    }
}

/// SDK-generated handler dispatch for GenEvent behavior
#[plexspaces_handlers(event)]
impl WorkerActor {
    /// Compute this worker's slice of `A x` (fire-and-forget).
    #[handler("Compute", cast)]
    async fn handle_compute(
        &mut self,
        ctx: &ActorContext,
        _msg: &Message,
    ) -> Result<(), BehaviorError> {
        let processing = |e: anyhow::Error| BehaviorError::ProcessingError(e.to_string());
        let space = ctx.get_tuplespace().await.ok_or_else(|| {
            BehaviorError::ProcessingError("node has no tuple space factory".to_string())
        })?;

        let rows = read_assigned_rows(space.as_ref(), self.worker_id).await.map_err(processing)?;
        let vector = read_vector(space.as_ref()).await.map_err(processing)?;

        let started = Instant::now();
        let partial = multiply_rows(&rows, &vector);
        let compute_time = started.elapsed();

        write_partial_result(space.as_ref(), self.worker_id, &partial, compute_time)
            .await
            .map_err(processing)
    }
}
