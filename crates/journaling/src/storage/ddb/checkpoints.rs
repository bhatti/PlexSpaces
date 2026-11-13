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

//! Checkpoint row: one latest snapshot per actor.
//!
//! ## Why
//! Recovery loads the newest checkpoint and replays only the journal after it. The row key is
//! fixed (`CHECKPOINT`), and a save only replaces the row when its sequence is not lower, so a
//! delayed or retried save of an older snapshot can never shadow a newer one. A checkpoint
//! larger than the 400 KB item limit is rejected with an error naming the limit.

use super::items::{
    condition_failed, decode_message, ensure_fits, key_item, put_message, put_number, sdk_err,
    timestamp_ms, ActorKey, CHECKPOINT_SK,
};
use super::DynamoDBJournalStorage;
use crate::storage::support::Scope;
use crate::Checkpoint;
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_service_traits::{JournalError, JournalResult};

impl DynamoDBJournalStorage {
    /// Latest checkpoint, or `CheckpointNotFound`; an undecodable row is an error.
    pub(super) async fn load_checkpoint(&self, key: &ActorKey<'_>) -> JournalResult<Checkpoint> {
        let output = self
            .client
            .get_item()
            .table_name(&self.tables.checkpoints)
            .consistent_read(true)
            .key("pk", AttributeValue::S(key.pk.clone()))
            .key("sk", AttributeValue::S(CHECKPOINT_SK.to_string()))
            .send()
            .await
            .map_err(sdk_err("get_item"))?;
        let item = output
            .item()
            .ok_or_else(|| JournalError::CheckpointNotFound(key.actor_id.to_string()))?;
        decode_message(item, "checkpoint_data")
    }

    /// Store the checkpoint unless a newer one (higher sequence) is already stored.
    pub(super) async fn store_checkpoint(
        &self,
        scope: Scope<'_>,
        checkpoint: &Checkpoint,
    ) -> JournalResult<()> {
        let key = ActorKey::new(scope, &checkpoint.actor_id);
        let mut item = key_item(&key, CHECKPOINT_SK.to_string());
        put_number(&mut item, "sequence", checkpoint.sequence);
        put_message(&mut item, "checkpoint_data", checkpoint)?;
        put_number(&mut item, "ts_ms", timestamp_ms(&checkpoint.timestamp)?);
        ensure_fits(&item, "checkpoint")?;
        let result = self
            .client
            .put_item()
            .table_name(&self.tables.checkpoints)
            .set_item(Some(item))
            .condition_expression("attribute_not_exists(pk) OR #seq <= :new")
            .expression_attribute_names("#seq", "sequence")
            .expression_attribute_values(":new", AttributeValue::N(checkpoint.sequence.to_string()))
            .send()
            .await;
        match result {
            Ok(_) => Ok(()),
            // A newer checkpoint is already stored; an older one is not the latest.
            Err(e) if condition_failed(&e) => Ok(()),
            Err(e) => Err(sdk_err("put_item")(e)),
        }
    }
}
