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

//! The durable event log and replay-safe side effects a guest reaches through `host-durability`.
//!
//! # Design
//! A guest sees only its own actor's event log (`actor_events`): it never writes the durability
//! facet's journal entries or checkpoints, so a guest cannot corrupt recovery. The calls exist
//! only when the application declared the durability facet; otherwise every call is
//! `not-configured`. Every error is a fixed text with a stable prefix (storage detail goes to the
//! log). Rejected: porting the native `DurabilityImpl`, whose replay flag has no writer and
//! whose checkpoint call would shadow the facet's.

use std::sync::{Arc, Mutex, PoisonError};

use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::PageRequest;
use plexspaces_proto::journaling::v1::{ActorEvent, JournalReadResponse};
use plexspaces_proto::prost_types::Timestamp;
use plexspaces_proto::v1::journaling::SideEffectType;
use plexspaces_service_traits::{
    JournalError, JournalStorage, SideEffectClaim, SideEffectError, SideEffectRecorder,
    SideEffectStep,
};
use prost::Message;

/// Largest event payload a guest may append: under the 400 KB DynamoDB item limit, so every
/// backend accepts what the host accepts, and small enough that a full read page stays in the
/// tens of MiB.
pub const MAX_EVENT_DATA_BYTES: usize = 256 * 1024;
/// Longest event type name.
pub const MAX_EVENT_TYPE_BYTES: usize = 256;
/// Most events one `journal-append-batch` may carry.
pub const MAX_APPEND_BATCH: usize = 100;
/// Most events one actor's log may hold; past it appends fail until the guest compacts. The
/// log lives in the node's shared journal database, so an unbounded one would let a guest fill it.
pub const MAX_LOG_EVENTS: u64 = 10_000;
/// Most events one `journal-read` returns, whatever limit the guest asks for. One below the
/// storage page maximum, because the read fetches one extra event to know a page follows.
pub const MAX_READ_EVENTS: u32 = 100;
const _: () = assert!(MAX_READ_EVENTS as usize + 1 <= plexspaces_common::MAX_PAGE_SIZE);

/// Why a guest journal call failed; the text is what the guest sees.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GuestJournalError {
    /// The application did not declare the durability facet.
    #[error("not-configured: the application did not declare the durability facet")]
    NotConfigured,
    /// The request is malformed.
    #[error("invalid-argument: {0}")]
    InvalidArgument(String),
    /// A bound was exceeded.
    #[error("limit-exceeded: {0}")]
    LimitExceeded(String),
    /// A concurrent writer took the sequence.
    #[error("conflict")]
    Conflict,
    /// The storage failed; the cause is in the host log.
    #[error("storage")]
    Storage,
    /// The journaled attempt of this effect failed; carries its message.
    #[error("side-effect-failed: {0}")]
    SideEffectFailed(String),
    /// The replayed message asked for different effects than the journal holds.
    #[error("side-effect-diverged")]
    SideEffectDiverged,
}

fn storage_error(error: JournalError) -> GuestJournalError {
    match error {
        JournalError::SequenceConflict { .. } | JournalError::Conflict(_) => {
            GuestJournalError::Conflict
        }
        other => {
            tracing::warn!(error = %other, "guest journal call failed");
            GuestJournalError::Storage
        }
    }
}

fn effect_error(error: SideEffectError) -> GuestJournalError {
    match error {
        SideEffectError::Failed { message, .. } => GuestJournalError::SideEffectFailed(message),
        SideEffectError::Diverged { .. } | SideEffectError::NotJournaled { .. } => {
            GuestJournalError::SideEffectDiverged
        }
        SideEffectError::Journal(error) => storage_error(error),
        SideEffectError::OutsideMessage(_)
        | SideEffectError::StaleStep { .. }
        | SideEffectError::OutOfOrder { .. } => GuestJournalError::InvalidArgument(
            "the effect does not belong to the message being processed".to_string(),
        ),
    }
}

/// The effect the guest was told to run and has not recorded yet.
struct Claimed {
    name: String,
    step: SideEffectStep,
}

/// The side-effect state of the message being processed.
#[derive(Default)]
struct MessageEffects {
    recorder: Option<Arc<dyn SideEffectRecorder>>,
    claimed: Option<Claimed>,
}

/// The side-effect scope of one message; see [`GuestJournal::enter_message`].
#[must_use = "dropping the scope ends the message"]
pub struct MessageScope<'a>(&'a GuestJournal);

impl Drop for MessageScope<'_> {
    fn drop(&mut self) {
        self.0.set_effects(MessageEffects::default());
    }
}

/// The open message's effect state, parked while the guest's `init()` re-runs; see
/// [`GuestJournal::suspend_message`].
#[must_use = "dropping the guard resumes the message"]
pub struct SuspendedMessage<'a> {
    journal: &'a GuestJournal,
    parked: Option<MessageEffects>,
}

impl Drop for SuspendedMessage<'_> {
    fn drop(&mut self) {
        if let Some(parked) = self.parked.take() {
            self.journal.set_effects(parked);
        }
    }
}

/// The guest-facing journal of one actor instance.
pub struct GuestJournal {
    /// `None` unless the application declared the durability facet.
    storage: Option<Arc<dyn JournalStorage>>,
    effects: Mutex<MessageEffects>,
}

impl GuestJournal {
    /// A journal over `storage`, or one that refuses every call when `storage` is `None`.
    pub fn new(storage: Option<Arc<dyn JournalStorage>>) -> Self {
        Self {
            storage,
            effects: Mutex::new(MessageEffects::default()),
        }
    }

    fn storage(&self) -> Result<&Arc<dyn JournalStorage>, GuestJournalError> {
        self.storage
            .as_ref()
            .ok_or(GuestJournalError::NotConfigured)
    }

    /// Appends one event and returns its sequence; while `replaying`, appends nothing and
    /// returns the last sequence.
    pub async fn append(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        replaying: bool,
        event_type: &str,
        data: Vec<u8>,
    ) -> Result<u64, GuestJournalError> {
        self.append_batch(
            ctx,
            actor_id,
            replaying,
            vec![(event_type.to_string(), data)],
        )
        .await
    }

    /// Appends up to [`MAX_APPEND_BATCH`] events atomically and returns the last sequence.
    pub async fn append_batch(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        replaying: bool,
        events: Vec<(String, Vec<u8>)>,
    ) -> Result<u64, GuestJournalError> {
        let storage = self.storage()?;
        if events.is_empty() {
            return Err(GuestJournalError::InvalidArgument("no events".to_string()));
        }
        if events.len() > MAX_APPEND_BATCH {
            return Err(GuestJournalError::LimitExceeded(format!(
                "a batch holds at most {MAX_APPEND_BATCH} events"
            )));
        }
        for (event_type, data) in &events {
            if event_type.is_empty() || event_type.len() > MAX_EVENT_TYPE_BYTES {
                return Err(GuestJournalError::InvalidArgument(format!(
                    "event-type must be 1 to {MAX_EVENT_TYPE_BYTES} bytes"
                )));
            }
            if data.len() > MAX_EVENT_DATA_BYTES {
                return Err(GuestJournalError::LimitExceeded(format!(
                    "an event holds at most {MAX_EVENT_DATA_BYTES} bytes"
                )));
            }
        }
        if replaying {
            return self.last_sequence(ctx, actor_id).await;
        }
        self.check_room(ctx, actor_id, events.len() as u64).await?;
        let now = Timestamp::from(std::time::SystemTime::now());
        let events: Vec<ActorEvent> = events
            .into_iter()
            .map(|(event_type, event_data)| ActorEvent {
                id: ulid::Ulid::new().to_string(),
                actor_id: actor_id.to_string(),
                event_type,
                event_data,
                timestamp: Some(now),
                ..Default::default()
            })
            .collect();
        let (_, last, _) = storage
            .append_events_batch(ctx, &events)
            .await
            .map_err(storage_error)?;
        Ok(last)
    }

    /// Refuses an append of `adding` events that would take the log past [`MAX_LOG_EVENTS`].
    /// Compaction removes a prefix, so the log holds `last - first + 1` events.
    ///
    /// The quota is soft by design: it costs two reads per append and is not atomic with the
    /// append, so concurrent appends of one actor can overshoot by up to the in-flight batches.
    /// A guest actor handles one message at a time, so in practice the overshoot is one batch.
    async fn check_room(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        adding: u64,
    ) -> Result<(), GuestJournalError> {
        let storage = self.storage()?;
        let last = storage
            .last_event_sequence(ctx, actor_id)
            .await
            .map_err(storage_error)?;
        if last == 0 {
            return Ok(());
        }
        let page = PageRequest {
            offset: 0,
            limit: 1,
            ..Default::default()
        };
        let (oldest, _) = storage
            .replay_events_from_paginated(ctx, actor_id, 0, &page)
            .await
            .map_err(storage_error)?;
        let first = oldest.first().map_or(last, |event| event.sequence);
        if last - first + 1 + adding > MAX_LOG_EVENTS {
            return Err(GuestJournalError::LimitExceeded(format!(
                "the event log holds at most {MAX_LOG_EVENTS} events: compact it"
            )));
        }
        Ok(())
    }

    /// One page of events with sequence >= `from_sequence`, as an encoded
    /// [`JournalReadResponse`]; at most `limit` (and [`MAX_READ_EVENTS`]) events.
    pub async fn read(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        from_sequence: u64,
        limit: u32,
    ) -> Result<Vec<u8>, GuestJournalError> {
        let storage = self.storage()?;
        if limit == 0 {
            return Err(GuestJournalError::InvalidArgument(
                "limit must be at least 1".to_string(),
            ));
        }
        let limit = limit.min(MAX_READ_EVENTS) as usize;
        // One extra event tells whether another page follows.
        let page = PageRequest {
            offset: 0,
            limit: limit as i32 + 1,
            ..Default::default()
        };
        let (mut events, _) = storage
            .replay_events_from_paginated(ctx, actor_id, from_sequence, &page)
            .await
            .map_err(storage_error)?;
        let next_sequence = if events.len() > limit {
            events[limit].sequence
        } else {
            0
        };
        events.truncate(limit);
        Ok(JournalReadResponse {
            events,
            next_sequence,
        }
        .encode_to_vec())
    }

    /// The newest event's sequence, 0 for an empty log.
    pub async fn last_sequence(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
    ) -> Result<u64, GuestJournalError> {
        self.storage()?
            .last_event_sequence(ctx, actor_id)
            .await
            .map_err(storage_error)
    }

    /// Deletes events through `through_sequence` and returns how many went. The newest event
    /// stays: sequences are assigned after it, so deleting it would let one be assigned twice.
    pub async fn compact(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        through_sequence: u64,
    ) -> Result<u64, GuestJournalError> {
        let storage = self.storage()?;
        if through_sequence >= self.last_sequence(ctx, actor_id).await? {
            return Err(GuestJournalError::InvalidArgument(
                "through-sequence must be below the newest event".to_string(),
            ));
        }
        storage
            .truncate_events_to(ctx, actor_id, through_sequence)
            .await
            .map_err(storage_error)
    }

    /// Opens the side-effect scope of the message about to be processed, over its `recorder`
    /// (`None`: nothing is journaled and effects simply run). Dropping the scope ends the
    /// message and drops a claimed effect the guest never recorded.
    pub fn enter_message(&self, recorder: Option<Arc<dyn SideEffectRecorder>>) -> MessageScope<'_> {
        self.set_effects(MessageEffects {
            recorder,
            claimed: None,
        });
        MessageScope(self)
    }

    /// Parks the open message's effects, so a guest call made now sees no message: effects run
    /// and nothing is journaled. The re-instantiation of a guest re-runs `init()` between a
    /// message's start and its handler; without this, an effect of `init()` would claim a step
    /// that belongs to the message and shift every later step of it. Dropping the guard puts the
    /// message back exactly as it was (including an effect it had claimed).
    pub fn suspend_message(&self) -> SuspendedMessage<'_> {
        let parked =
            std::mem::take(&mut *self.effects.lock().unwrap_or_else(PoisonError::into_inner));
        SuspendedMessage {
            journal: self,
            parked: Some(parked),
        }
    }

    fn set_effects(&self, effects: MessageEffects) {
        *self.effects.lock().unwrap_or_else(PoisonError::into_inner) = effects;
    }

    /// The journaled result of the next effect (`Some`), or `None` when the guest must run it
    /// and call [`Self::record_effect`].
    pub async fn lookup_effect(&self, name: &str) -> Result<Option<Vec<u8>>, GuestJournalError> {
        let recorder = {
            let effects = self.effects.lock().unwrap_or_else(PoisonError::into_inner);
            if effects.claimed.is_some() {
                return Err(GuestJournalError::InvalidArgument(
                    "the previous effect was not recorded".to_string(),
                ));
            }
            effects.recorder.clone()
        };
        let Some(recorder) = recorder else {
            return Ok(None);
        };
        match recorder.claim(name).await.map_err(effect_error)? {
            SideEffectClaim::Replayed(outcome) => outcome
                .map(Some)
                .map_err(GuestJournalError::SideEffectFailed),
            SideEffectClaim::Live(step) => {
                self.effects
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .claimed = Some(Claimed {
                    name: name.to_string(),
                    step,
                });
                Ok(None)
            }
        }
    }

    /// Marks the open message as one that changed the actor's state (see
    /// `SideEffectRecorder::mark_changed`); nothing outside a message.
    pub fn mark_changed(&self) {
        let recorder = self
            .effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorder
            .clone();
        if let Some(recorder) = recorder {
            recorder.mark_changed();
        }
    }

    /// Journals the outcome of the effect the last lookup asked the guest to run.
    pub async fn record_effect(
        &self,
        name: &str,
        outcome: Result<Vec<u8>, String>,
    ) -> Result<(), GuestJournalError> {
        let (recorder, claimed) = {
            let mut effects = self.effects.lock().unwrap_or_else(PoisonError::into_inner);
            (effects.recorder.clone(), effects.claimed.take())
        };
        let Some(recorder) = recorder else {
            return Ok(());
        };
        let claimed = claimed.ok_or_else(|| {
            GuestJournalError::InvalidArgument("no effect to record: look it up first".to_string())
        })?;
        if claimed.name != name {
            return Err(GuestJournalError::InvalidArgument(format!(
                "the effect to record is '{}', not '{name}'",
                claimed.name
            )));
        }
        recorder
            .record(
                claimed.step,
                name,
                SideEffectType::SideEffectTypeExternalCall,
                outcome,
            )
            .await
            .map_err(effect_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_common::RequestContextExt;
    use plexspaces_journaling::SqliteJournalStorage;
    use plexspaces_service_traits::SideEffectOp;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    async fn journal() -> GuestJournal {
        let storage = SqliteJournalStorage::new(":memory:").await.unwrap();
        GuestJournal::new(Some(Arc::new(storage) as Arc<dyn JournalStorage>))
    }

    fn decode(bytes: &[u8]) -> JournalReadResponse {
        JournalReadResponse::decode(bytes).unwrap()
    }

    #[tokio::test]
    async fn an_application_without_durability_refuses_every_call() {
        let journal = GuestJournal::new(None);
        let c = ctx("t", "n");
        let refused = GuestJournalError::NotConfigured;
        assert_eq!(
            journal.append(&c, "a", false, "e", vec![]).await,
            Err(refused)
        );
        assert_eq!(
            journal.read(&c, "a", 0, 10).await,
            Err(GuestJournalError::NotConfigured)
        );
        assert_eq!(
            journal.last_sequence(&c, "a").await,
            Err(GuestJournalError::NotConfigured)
        );
        assert_eq!(
            journal.compact(&c, "a", 1).await,
            Err(GuestJournalError::NotConfigured)
        );
    }

    #[tokio::test]
    async fn appended_events_are_read_back_in_order_with_a_continuation() {
        let journal = journal().await;
        let c = ctx("t", "n");
        let batch = (1..=5).map(|i| ("step".to_string(), vec![i])).collect();
        assert_eq!(journal.append_batch(&c, "a", false, batch).await, Ok(5));
        assert_eq!(
            journal.append(&c, "a", false, "later", vec![9]).await,
            Ok(6)
        );
        assert_eq!(journal.last_sequence(&c, "a").await, Ok(6));

        let first = decode(&journal.read(&c, "a", 0, 4).await.unwrap());
        let sequences: Vec<u64> = first.events.iter().map(|e| e.sequence).collect();
        assert_eq!((sequences, first.next_sequence), (vec![1, 2, 3, 4], 5));
        let rest = decode(&journal.read(&c, "a", first.next_sequence, 4).await.unwrap());
        let sequences: Vec<u64> = rest.events.iter().map(|e| e.sequence).collect();
        assert_eq!((sequences, rest.next_sequence), (vec![5, 6], 0));
        assert_eq!(rest.events[1].event_data, vec![9]);
    }

    #[tokio::test]
    async fn a_read_is_capped_whatever_the_guest_asks() {
        let journal = journal().await;
        let c = ctx("t", "n");
        let events = (0..=MAX_READ_EVENTS)
            .map(|_| ("e".to_string(), vec![]))
            .collect::<Vec<_>>();
        for chunk in events.chunks(MAX_APPEND_BATCH) {
            journal
                .append_batch(&c, "a", false, chunk.to_vec())
                .await
                .unwrap();
        }
        let page = decode(&journal.read(&c, "a", 0, u32::MAX).await.unwrap());
        assert_eq!(page.events.len(), MAX_READ_EVENTS as usize);
        assert_eq!(page.next_sequence, u64::from(MAX_READ_EVENTS) + 1);
        let refused = journal.read(&c, "a", 0, 0).await.unwrap_err();
        assert!(matches!(refused, GuestJournalError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn the_log_is_capped_until_the_guest_compacts() {
        let journal = journal().await;
        let c = ctx("t", "n");
        let chunk = vec![("e".to_string(), vec![]); MAX_APPEND_BATCH];
        for _ in 0..MAX_LOG_EVENTS / MAX_APPEND_BATCH as u64 {
            journal
                .append_batch(&c, "a", false, chunk.clone())
                .await
                .unwrap();
        }
        assert_eq!(journal.last_sequence(&c, "a").await, Ok(MAX_LOG_EVENTS));
        let refused = journal
            .append(&c, "a", false, "e", vec![])
            .await
            .unwrap_err();
        assert!(
            matches!(refused, GuestJournalError::LimitExceeded(_)),
            "{refused}"
        );

        journal.compact(&c, "a", 10).await.unwrap();
        assert_eq!(
            journal.append(&c, "a", false, "e", vec![]).await,
            Ok(MAX_LOG_EVENTS + 1)
        );
        let other_actor = journal.append(&c, "b", false, "e", vec![]).await;
        assert_eq!(other_actor, Ok(1), "the cap is per actor");
    }

    #[tokio::test]
    async fn appends_are_bounded() {
        let journal = journal().await;
        let c = ctx("t", "n");
        let big = vec![0; MAX_EVENT_DATA_BYTES + 1];
        let cases = [
            journal.append(&c, "a", false, "e", big).await,
            journal
                .append(
                    &c,
                    "a",
                    false,
                    &"x".repeat(MAX_EVENT_TYPE_BYTES + 1),
                    vec![],
                )
                .await,
            journal.append(&c, "a", false, "", vec![]).await,
            journal.append_batch(&c, "a", false, vec![]).await,
            journal
                .append_batch(
                    &c,
                    "a",
                    false,
                    vec![("e".into(), vec![]); MAX_APPEND_BATCH + 1],
                )
                .await,
        ];
        let prefixes: Vec<String> = cases
            .into_iter()
            .map(|r| {
                r.unwrap_err()
                    .to_string()
                    .split(':')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            prefixes,
            [
                "limit-exceeded",
                "invalid-argument",
                "invalid-argument",
                "invalid-argument",
                "limit-exceeded"
            ]
        );
        assert_eq!(
            journal.last_sequence(&c, "a").await,
            Ok(0),
            "nothing was stored"
        );
    }

    #[tokio::test]
    async fn an_append_while_replaying_is_a_no_op_that_returns_the_last_sequence() {
        let journal = journal().await;
        let c = ctx("t", "n");
        assert_eq!(journal.append(&c, "a", false, "e", vec![1]).await, Ok(1));
        assert_eq!(journal.append(&c, "a", true, "e", vec![2]).await, Ok(1));
        assert_eq!(journal.last_sequence(&c, "a").await, Ok(1));
        assert_eq!(journal.append(&c, "a", false, "e", vec![3]).await, Ok(2));
    }

    #[tokio::test]
    async fn a_guest_sees_only_its_own_actor_tenant_and_namespace() {
        let journal = journal().await;
        journal
            .append(&ctx("t", "n"), "a", false, "e", vec![1])
            .await
            .unwrap();
        for (tenant, namespace, actor) in
            [("other", "n", "a"), ("t", "other", "a"), ("t", "n", "b")]
        {
            let c = ctx(tenant, namespace);
            assert_eq!(
                journal.last_sequence(&c, actor).await,
                Ok(0),
                "{tenant}/{namespace}/{actor}"
            );
            assert!(decode(&journal.read(&c, actor, 0, 10).await.unwrap())
                .events
                .is_empty());
        }
    }

    #[tokio::test]
    async fn compaction_removes_old_events_but_keeps_the_newest() {
        let journal = journal().await;
        let c = ctx("t", "n");
        let batch = (0..4).map(|i| ("e".to_string(), vec![i])).collect();
        journal.append_batch(&c, "a", false, batch).await.unwrap();

        assert_eq!(journal.compact(&c, "a", 3).await, Ok(3));
        let left = decode(&journal.read(&c, "a", 0, 10).await.unwrap());
        assert_eq!(
            left.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            vec![4]
        );
        let refused = journal.compact(&c, "a", 4).await.unwrap_err();
        assert!(
            matches!(refused, GuestJournalError::InvalidArgument(_)),
            "{refused}"
        );
        assert_eq!(journal.append(&c, "a", false, "e", vec![]).await, Ok(5));
    }

    #[tokio::test]
    async fn mark_changed_reaches_the_open_messages_recorder_only() {
        let journal = journal().await;
        journal.mark_changed(); // no open message: nothing to mark
        let recorder = Scripted::new(Ok(SideEffectClaim::Live(SideEffectStep::new(7, 0))));
        {
            let _scope = journal.enter_message(Some(recorder.clone()));
            journal.mark_changed();
        }
        journal.mark_changed(); // the scope ended with its message
        assert_eq!(recorder.changes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A recorder with a scripted claim result; it keeps what `record` received.
    struct Scripted {
        claim: Mutex<Option<Result<SideEffectClaim, SideEffectError>>>,
        recorded: Mutex<Vec<(String, Result<Vec<u8>, String>)>>,
        changes: std::sync::atomic::AtomicU32,
    }

    impl Scripted {
        fn new(claim: Result<SideEffectClaim, SideEffectError>) -> Arc<Self> {
            Arc::new(Self {
                claim: Mutex::new(Some(claim)),
                recorded: Mutex::default(),
                changes: Default::default(),
            })
        }
    }

    #[async_trait::async_trait]
    impl SideEffectRecorder for Scripted {
        fn mark_changed(&self) {
            self.changes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        async fn claim(&self, _name: &str) -> Result<SideEffectClaim, SideEffectError> {
            self.claim
                .lock()
                .unwrap()
                .take()
                .expect("one claim per test")
        }

        async fn record(
            &self,
            _step: SideEffectStep,
            name: &str,
            _effect_type: SideEffectType,
            outcome: Result<Vec<u8>, String>,
        ) -> Result<(), SideEffectError> {
            self.recorded
                .lock()
                .unwrap()
                .push((name.to_string(), outcome));
            Ok(())
        }

        async fn run<'a>(
            &'a self,
            _name: &'a str,
            _effect_type: SideEffectType,
            _op: SideEffectOp<'a>,
        ) -> Result<Vec<u8>, SideEffectError> {
            unreachable!("the guest never hands the host an operation")
        }
    }

    #[tokio::test]
    async fn a_live_effect_is_looked_up_run_by_the_guest_and_recorded() {
        let journal = journal().await;
        let recorder = Scripted::new(Ok(SideEffectClaim::Live(SideEffectStep::new(7, 0))));
        let _scope = journal.enter_message(Some(recorder.clone()));

        assert_eq!(journal.lookup_effect("price").await, Ok(None));
        let doubled = journal.lookup_effect("price").await.unwrap_err();
        assert!(
            matches!(doubled, GuestJournalError::InvalidArgument(_)),
            "{doubled}"
        );
        let wrong = journal
            .record_effect("other", Ok(vec![1]))
            .await
            .unwrap_err();
        assert!(
            matches!(wrong, GuestJournalError::InvalidArgument(_)),
            "{wrong}"
        );
        assert_eq!(
            recorder.recorded.lock().unwrap().len(),
            0,
            "a refused record journals nothing"
        );

        // The refused record dropped the claim: the guest must look the effect up again.
        let stray = journal
            .record_effect("price", Ok(vec![1]))
            .await
            .unwrap_err();
        assert!(
            matches!(stray, GuestJournalError::InvalidArgument(_)),
            "{stray}"
        );
    }

    #[tokio::test]
    async fn a_recorded_outcome_reaches_the_recorder() {
        let journal = journal().await;
        let recorder = Scripted::new(Ok(SideEffectClaim::Live(SideEffectStep::new(7, 0))));
        let _scope = journal.enter_message(Some(recorder.clone()));
        journal.lookup_effect("price").await.unwrap();
        journal
            .record_effect("price", Err("timeout".to_string()))
            .await
            .unwrap();
        assert_eq!(
            *recorder.recorded.lock().unwrap(),
            [("price".to_string(), Err("timeout".to_string()))]
        );
    }

    #[tokio::test]
    async fn a_journaled_effect_is_replayed_and_a_journaled_failure_is_reported() {
        let journal = journal().await;
        let _scope = journal.enter_message(Some(Scripted::new(Ok(SideEffectClaim::Replayed(Ok(
            vec![4, 2],
        ))))));
        assert_eq!(journal.lookup_effect("price").await, Ok(Some(vec![4, 2])));

        let _scope = journal.enter_message(Some(Scripted::new(Ok(SideEffectClaim::Replayed(
            Err("boom".into()),
        )))));
        assert_eq!(
            journal.lookup_effect("price").await,
            Err(GuestJournalError::SideEffectFailed("boom".to_string()))
        );

        let diverged = SideEffectError::Diverged {
            sequence: 1,
            step: 0,
            journaled: "a".into(),
            requested: "b".into(),
        };
        let _scope = journal.enter_message(Some(Scripted::new(Err(diverged))));
        assert_eq!(
            journal.lookup_effect("b").await,
            Err(GuestJournalError::SideEffectDiverged)
        );
    }

    #[tokio::test]
    async fn without_a_recorder_effects_just_run() {
        let journal = journal().await;
        let _scope = journal.enter_message(None);
        assert_eq!(journal.lookup_effect("price").await, Ok(None));
        assert_eq!(journal.record_effect("price", Ok(vec![1])).await, Ok(()));
    }

    #[tokio::test]
    async fn ending_the_message_drops_an_unrecorded_claim() {
        let journal = journal().await;
        let recorder = Scripted::new(Ok(SideEffectClaim::Live(SideEffectStep::new(7, 0))));
        let scope = journal.enter_message(Some(recorder));
        journal.lookup_effect("price").await.unwrap();
        drop(scope);
        assert_eq!(
            journal.lookup_effect("price").await,
            Ok(None),
            "no recorder after the message"
        );
    }

    #[tokio::test]
    async fn effects_during_a_suspended_message_run_unjournaled_and_the_message_resumes_intact() {
        let journal = journal().await;
        let recorder = Scripted::new(Ok(SideEffectClaim::Live(SideEffectStep::new(7, 0))));
        let _scope = journal.enter_message(Some(recorder.clone()));
        journal.lookup_effect("price").await.unwrap(); // the message has claimed a step

        {
            let _init = journal.suspend_message();
            assert_eq!(journal.lookup_effect("from-init").await, Ok(None));
            assert_eq!(
                journal.record_effect("from-init", Ok(vec![1])).await,
                Ok(())
            );
        }

        assert!(
            recorder.recorded.lock().unwrap().is_empty(),
            "init journaled nothing"
        );
        journal.record_effect("price", Ok(vec![2])).await.unwrap();
        assert_eq!(
            *recorder.recorded.lock().unwrap(),
            [("price".to_string(), Ok(vec![2]))]
        );
    }
}
