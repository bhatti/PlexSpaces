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

//! Writes of the DynamoDB object registry: the `put` plan (registration, alias claim and
//! release of the previous alias), its transaction, and conditional updates of existing items.

use super::super::{HeartbeatFailure, RepositoryError, RepositoryResult};
use super::item::{
    alias_claim_item, build_item, make_alias_pk, number, parse_merged_registration, string,
    string_attribute, Item, ALIAS_SORT_KEY, SORT_KEY,
};
use super::{storage, DynamoDBObjectRegistryRepository};
use aws_sdk_dynamodb::{
    error::ProvideErrorMetadata,
    operation::transact_write_items::TransactWriteItemsError,
    types::{AttributeValue, CancellationReason, Delete, Put, ReturnValue, TransactWriteItem},
};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::StaleObservation;
use std::time::Duration;

/// The update and condition expressions of a failure write. A stale observation adds the slot
/// to the update and the heartbeat and slot guards to the condition; the heartbeat guard is
/// `attribute_not_exists` when the observed registration had no heartbeat.
pub(super) fn failure_expressions(stale: Option<&StaleObservation>) -> (String, String) {
    let mut update =
        "SET heartbeat_failure_count = :count, health_status = :status, updated_at = :ua"
            .to_string();
    let mut condition = "attribute_exists(pk) AND heartbeat_failure_count = :observed \
                         AND health_status IN (:healthy, :degraded)"
        .to_string();
    if let Some(stale) = stale {
        update.push_str(", failure_slot = :slot");
        condition.push_str(" AND (attribute_not_exists(failure_slot) OR failure_slot < :slot)");
        condition.push_str(if stale.last_heartbeat_secs.is_some() {
            " AND last_heartbeat = :obs_hb"
        } else {
            " AND attribute_not_exists(last_heartbeat)"
        });
    }
    (update, condition)
}

/// Attempts of the put transaction while other transactions keep conflicting with it.
const MAX_TRANSACTION_ATTEMPTS: u32 = 5;

/// Base delay before a retry of a conflicted transaction, multiplied by the attempt number.
const TRANSACTION_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Condition under which an alias claim item may be written or deleted: nobody holds the alias,
/// or `:owner` already does.
pub(super) const CLAIM_CONDITION: &str = "attribute_not_exists(pk) OR owner_pk = :owner";

/// Error code DynamoDB reports for a failed condition expression.
pub(super) const CONDITION_FAILED: &str = "ConditionalCheckFailedException";

/// What a `put` must write besides the registration item, derived from the alias the object
/// held before and the alias it is stored with now.
#[derive(Debug, PartialEq)]
pub(super) struct PutPlan {
    /// The registration item.
    pub registration: Item,
    /// The claim to write for the new alias; fails the put when another object holds it.
    pub claim: Option<Item>,
    /// The claim of the previous alias to release, as `(claim pk, owner pk)`.
    pub release: Option<(String, String)>,
}

/// Plans the writes of storing `registration`; `previous_alias` is the alias the stored object
/// held before (`None` for a new object or an unaliased one).
pub(super) fn plan_put(
    ctx: &RequestContext,
    registration: &ObjectRegistration,
    previous_alias: Option<&str>,
    now: i64,
) -> PutPlan {
    let item = build_item(ctx, registration, now);
    let owner_pk = string_attribute(&item, "pk")
        .unwrap_or_default()
        .to_string();
    let claim = (!registration.alias.is_empty())
        .then(|| alias_claim_item(ctx, &registration.alias, &owner_pk));
    let release = previous_alias
        .filter(|previous| *previous != registration.alias)
        .map(|previous| {
            (
                make_alias_pk(ctx.tenant_id(), ctx.namespace(), previous),
                owner_pk.clone(),
            )
        });
    PutPlan {
        registration: item,
        claim,
        release,
    }
}

impl DynamoDBObjectRegistryRepository {
    /// Applies `update_expression` to an existing item; a missing item is `NotFound` (the
    /// update never creates one). The new attributes are not returned: no caller reads them,
    /// and asking for them makes every heartbeat pay for the whole item on the wire.
    pub(super) async fn update_existing(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        update_expression: &str,
        values: &[(&str, AttributeValue)],
    ) -> RepositoryResult<()> {
        let mut update = self
            .client
            .update_item()
            .table_name(&self.table_name)
            .key("pk", string(Self::pk(ctx, object_type, object_id)))
            .key("sk", string(SORT_KEY))
            .update_expression(update_expression)
            .condition_expression("attribute_exists(pk)")
            .return_values(ReturnValue::None);
        for (name, value) in values {
            update = update.expression_attribute_values(*name, value.clone());
        }

        match update.send().await {
            Ok(_) => Ok(()),
            Err(e) if e.code() == Some(CONDITION_FAILED) => {
                Err(RepositoryError::NotFound(object_id.to_string()))
            }
            Err(e) => Err(storage(e)),
        }
    }

    /// Strongly consistent read of the registration, for read-then-conditional-write cycles.
    pub(super) async fn read_consistent(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>> {
        Ok(self
            .read_consistent_item(ctx, object_type, object_id)
            .await?
            .as_ref()
            .map(parse_merged_registration)
            .transpose()?
            .flatten())
    }

    /// Strongly consistent read of the raw item, which also carries the attributes the
    /// registration does not (`failure_slot`).
    pub(super) async fn read_consistent_item(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<Option<Item>> {
        let result = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", string(Self::pk(ctx, object_type, object_id)))
            .key("sk", string(SORT_KEY))
            .consistent_read(true)
            .send()
            .await
            .map_err(storage)?;
        Ok(result.item().cloned())
    }

    /// Sets the failure count and health status of an existing item, only while its failure
    /// count is still `observed`. `false` means the item changed (a heartbeat reset it, or
    /// another failure was counted) or vanished since it was read.
    ///
    /// With a `stale` observation the same write also requires the item's `last_heartbeat` to
    /// still equal the observed one and its `failure_slot` to be absent or below the slot, and
    /// stores the slot: the conditional update is the atomic compare-and-set of an idempotent
    /// record (see `StaleObservation`).
    pub(super) async fn store_failure_if_unchanged(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        observed: u32,
        outcome: &HeartbeatFailure,
        stale: Option<&StaleObservation>,
    ) -> RepositoryResult<bool> {
        let (update, condition) = failure_expressions(stale);
        let mut request = self
            .client
            .update_item()
            .table_name(&self.table_name)
            .key("pk", string(Self::pk(ctx, object_type, object_id)))
            .key("sk", string(SORT_KEY))
            .update_expression(update)
            .condition_expression(condition)
            .expression_attribute_values(
                ":healthy",
                number(HealthStatus::HealthStatusHealthy as i32),
            )
            .expression_attribute_values(
                ":degraded",
                number(HealthStatus::HealthStatusDegraded as i32),
            )
            .expression_attribute_values(":count", number(outcome.failures))
            .expression_attribute_values(":status", number(outcome.status.clone() as i32))
            .expression_attribute_values(":ua", number(self.now_unix()))
            .expression_attribute_values(":observed", number(observed));
        if let Some(stale) = stale {
            request = request.expression_attribute_values(":slot", number(stale.slot));
            if let Some(heartbeat) = stale.last_heartbeat_secs {
                request = request.expression_attribute_values(":obs_hb", number(heartbeat));
            }
        }
        let result = request.send().await;
        match result {
            Ok(_) => Ok(true),
            Err(e) if e.code() == Some(CONDITION_FAILED) => Ok(false),
            Err(e) => Err(storage(e)),
        }
    }

    /// The alias the stored object currently holds, read strongly consistently so a
    /// replacement releases the claim it really owns.
    pub(super) async fn stored_alias(&self, pk: &str) -> RepositoryResult<Option<String>> {
        let result = self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", string(pk))
            .key("sk", string(SORT_KEY))
            .projection_expression("alias")
            .consistent_read(true)
            .send()
            .await
            .map_err(storage)?;
        Ok(result
            .item()
            .and_then(|item| string_attribute(item, "alias"))
            .map(str::to_string))
    }

    /// Writes the registration together with its alias claim and the release of the previous
    /// alias, atomically. A held alias fails the whole write with `AlreadyExists`.
    ///
    /// DynamoDB cancels a transaction that touches an item another transaction is writing at
    /// that moment (`TransactionConflict`), which says nothing about the alias. That is retried
    /// a few times; the retry then meets the winner's claim and fails as `AlreadyExists`, which
    /// is what a lost alias race must report.
    pub(super) async fn put_transaction(
        &self,
        plan: PutPlan,
        object_id: &str,
    ) -> RepositoryResult<()> {
        let claims_alias = plan.claim.is_some();
        let mut writes = Vec::new();
        // The claim goes first: its failure is how a lost alias race is told apart.
        if let Some(claim) = plan.claim {
            let owner = string_attribute(&claim, "owner_pk")
                .unwrap_or_default()
                .to_string();
            let put = Put::builder()
                .table_name(&self.table_name)
                .set_item(Some(claim))
                .condition_expression(CLAIM_CONDITION)
                .expression_attribute_values(":owner", string(owner))
                .build()
                .map_err(storage)?;
            writes.push(TransactWriteItem::builder().put(put).build());
        }
        let put = Put::builder()
            .table_name(&self.table_name)
            .set_item(Some(plan.registration))
            .build()
            .map_err(storage)?;
        writes.push(TransactWriteItem::builder().put(put).build());
        if let Some((claim_pk, owner_pk)) = plan.release {
            writes.push(self.release_claim(&claim_pk, &owner_pk)?);
        }

        let mut attempt = 0;
        loop {
            attempt += 1;
            let error = match self
                .client
                .transact_write_items()
                .set_transact_items(Some(writes.clone()))
                .send()
                .await
            {
                Ok(_) => return Ok(()),
                Err(e) => e,
            };
            let reasons = match error.as_service_error() {
                Some(TransactWriteItemsError::TransactionCanceledException(cancelled)) => {
                    cancelled.cancellation_reasons()
                }
                _ => &[],
            };
            match classify_cancellation(reasons, claims_alias) {
                PutFailure::AliasHeld => {
                    return Err(RepositoryError::AlreadyExists(object_id.to_string()))
                }
                PutFailure::Conflict if attempt < MAX_TRANSACTION_ATTEMPTS => {
                    tokio::time::sleep(TRANSACTION_RETRY_DELAY * attempt).await;
                }
                PutFailure::Conflict | PutFailure::Other => return Err(storage(error)),
            }
        }
    }

    /// A transaction item deleting the claim `claim_pk` unless another object took it over.
    pub(super) fn release_claim(
        &self,
        claim_pk: &str,
        owner_pk: &str,
    ) -> RepositoryResult<TransactWriteItem> {
        let delete = Delete::builder()
            .table_name(&self.table_name)
            .key("pk", string(claim_pk))
            .key("sk", string(ALIAS_SORT_KEY))
            .condition_expression(CLAIM_CONDITION)
            .expression_attribute_values(":owner", string(owner_pk))
            .build()
            .map_err(storage)?;
        Ok(TransactWriteItem::builder().delete(delete).build())
    }
}

/// Why a `put` transaction was cancelled.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PutFailure {
    /// The alias claim failed its condition: another object holds the alias.
    AliasHeld,
    /// Another transaction was writing one of the items at the same moment; retryable.
    Conflict,
    /// Anything else.
    Other,
}

/// Classifies the cancellation reasons of a `put` transaction, one per item in order. The
/// claim is the first item when the put claims an alias, so only its reason can mean
/// `AliasHeld`; a conflict on any item is retryable.
pub(super) fn classify_cancellation(
    reasons: &[CancellationReason],
    claims_alias: bool,
) -> PutFailure {
    let code_of = |reason: &CancellationReason| reason.code().unwrap_or_default().to_string();
    if claims_alias && reasons.first().map(code_of).as_deref() == Some("ConditionalCheckFailed") {
        return PutFailure::AliasHeld;
    }
    if reasons
        .iter()
        .any(|reason| code_of(reason) == "TransactionConflict")
    {
        return PutFailure::Conflict;
    }
    PutFailure::Other
}
