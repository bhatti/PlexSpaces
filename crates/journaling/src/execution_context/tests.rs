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

//! Unit tests for [`ExecutionContextImpl`]: step journaling, replay by position, divergence
//! detection and bounded step state.

use super::*;
use crate::SqliteJournalStorage;
use plexspaces_common::RequestContextExt;
use plexspaces_service_traits::SideEffectOpError;
use std::sync::atomic::AtomicU32;

const CALL: SideEffectType = SideEffectType::SideEffectTypeExternalCall;

fn req_ctx() -> RequestContext {
    RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
}

async fn context(cache_side_effects: bool) -> (ExecutionContextImpl, Arc<dyn JournalStorage>) {
    let storage: Arc<dyn JournalStorage> =
        Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let ctx = ExecutionContextImpl::new(Arc::clone(&storage), cache_side_effects);
    ctx.bind(req_ctx(), "actor-1", Counter::noop());
    (ctx, storage)
}

fn op(runs: &Arc<AtomicU32>, value: &'static [u8]) -> SideEffectOp<'static> {
    let runs = Arc::clone(runs);
    Box::pin(async move {
        runs.fetch_add(1, Ordering::SeqCst);
        Ok::<_, SideEffectOpError>(value.to_vec())
    })
}

fn step(name: &str, value: &[u8]) -> ReplayedStep {
    ReplayedStep {
        name: name.to_string(),
        outcome: Ok(value.to_vec()),
    }
}

#[tokio::test]
async fn a_live_step_runs_once_and_is_journaled_with_the_next_sequence() {
    let (ctx, storage) = context(true).await;
    let runs = Arc::new(AtomicU32::new(0));
    ctx.begin_message(1);
    ctx.restore_sequence(1);

    let result = ctx.run("fetch", SideEffectType::SideEffectTypeFileIo, op(&runs, b"data")).await.unwrap();

    assert_eq!(result, b"data");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let entries = storage.replay_from(&req_ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].sequence, 2);
    let Some(Entry::SideEffectExecuted(effect)) = &entries[0].entry else { panic!() };
    assert_eq!(effect.effect_id, "fetch");
    assert_eq!(effect.effect_type, SideEffectType::SideEffectTypeFileIo as i32);
    assert_eq!(effect.response, b"data");
}

#[tokio::test]
async fn a_replayed_step_returns_the_journaled_value_without_running() {
    let (ctx, storage) = context(true).await;
    let runs = Arc::new(AtomicU32::new(0));
    ctx.begin_replayed_message(7, vec![step("fetch", b"journaled")], false);

    let result = ctx.run("fetch", CALL, op(&runs, b"live")).await.unwrap();

    assert_eq!(result, b"journaled");
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert!(storage.replay_from(&req_ctx(), "actor-1", 0).await.unwrap().is_empty(), "replay writes nothing");
}

#[tokio::test]
async fn reused_names_resolve_by_position_within_the_message() {
    let (ctx, _) = context(true).await;
    let runs = Arc::new(AtomicU32::new(0));
    ctx.begin_replayed_message(7, vec![step("poll", b"first"), step("poll", b"second")], false);

    assert_eq!(ctx.run("poll", CALL, op(&runs, b"x")).await.unwrap(), b"first");
    assert_eq!(ctx.run("poll", CALL, op(&runs, b"x")).await.unwrap(), b"second");
}

#[tokio::test]
async fn replaying_a_different_name_is_a_divergence() {
    let (ctx, _) = context(true).await;
    ctx.begin_replayed_message(7, vec![step("a", b"1")], false);

    let err = ctx.run("b", CALL, op(&Arc::new(AtomicU32::new(0)), b"x")).await.unwrap_err();

    assert!(matches!(err, SideEffectError::Diverged { sequence: 7, step: 0, .. }), "{err}");
}

#[tokio::test]
async fn running_past_the_journaled_steps_depends_on_whether_the_message_finished() {
    let (finished, _) = context(true).await;
    finished.begin_replayed_message(7, vec![], false);
    let err = finished.run("extra", CALL, op(&Arc::new(AtomicU32::new(0)), b"x")).await.unwrap_err();
    assert!(matches!(err, SideEffectError::NotJournaled { sequence: 7, step: 0, .. }), "{err}");

    let (unfinished, storage) = context(true).await;
    let runs = Arc::new(AtomicU32::new(0));
    unfinished.begin_replayed_message(7, vec![step("done", b"1")], true);
    assert_eq!(unfinished.run("done", CALL, op(&runs, b"x")).await.unwrap(), b"1");
    assert_eq!(unfinished.run("new", CALL, op(&runs, b"2")).await.unwrap(), b"2");
    assert_eq!(runs.load(Ordering::SeqCst), 1, "only the step past the journal ran");
    assert_eq!(storage.replay_from(&req_ctx(), "actor-1", 0).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_step_outside_a_message_is_rejected() {
    let (ctx, _) = context(true).await;

    let err = ctx.run("early", CALL, op(&Arc::new(AtomicU32::new(0)), b"x")).await.unwrap_err();

    assert!(matches!(err, SideEffectError::OutsideMessage(name) if name == "early"));
}

#[tokio::test]
async fn a_failed_step_is_journaled_and_replays_as_the_same_failure() {
    let (ctx, storage) = context(true).await;
    ctx.begin_message(1);
    let failing: SideEffectOp<'static> = Box::pin(async { Err("no route".into()) });

    let err = ctx.run("call", CALL, failing).await.unwrap_err();

    assert!(matches!(&err, SideEffectError::Failed { message, .. } if message == "no route"));
    let entries = storage.replay_from(&req_ctx(), "actor-1", 0).await.unwrap();
    let Some(Entry::SideEffectExecuted(effect)) = &entries[0].entry else { panic!() };
    assert_eq!(effect.error, "no route");

    ctx.begin_replayed_message(
        1,
        vec![ReplayedStep { name: "call".to_string(), outcome: Err("no route".to_string()) }],
        false,
    );
    let replayed = ctx.run("call", CALL, op(&Arc::new(AtomicU32::new(0)), b"x")).await.unwrap_err();
    assert!(matches!(&replayed, SideEffectError::Failed { message, .. } if message == "no route"));
}

#[tokio::test]
async fn with_caching_disabled_steps_run_every_time_and_nothing_is_journaled() {
    let (ctx, storage) = context(false).await;
    let runs = Arc::new(AtomicU32::new(0));
    ctx.begin_replayed_message(1, vec![step("a", b"journaled")], false);

    assert_eq!(ctx.run("a", CALL, op(&runs, b"live")).await.unwrap(), b"live");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(storage.replay_from(&req_ctx(), "actor-1", 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn step_state_is_dropped_when_the_message_ends() {
    let (ctx, _) = context(true).await;
    let steps = (0..1_000).map(|i| step(&format!("s{i}"), &[0u8; 64])).collect();

    ctx.begin_replayed_message(1, steps, false);
    assert_eq!(ctx.state().message.as_ref().unwrap().replayed.len(), 1_000);
    ctx.end_message();

    assert!(ctx.state().message.is_none(), "no per-message state outlives the message");
}

#[tokio::test]
async fn consumed_steps_are_released_as_replay_advances() {
    let (ctx, _) = context(true).await;
    ctx.begin_replayed_message(1, vec![step("a", b"1"), step("b", b"2")], false);

    ctx.run("a", CALL, op(&Arc::new(AtomicU32::new(0)), b"x")).await.unwrap();

    assert_eq!(ctx.state().message.as_ref().unwrap().replayed.len(), 1);
}

#[tokio::test]
async fn the_sequence_allocator_continues_from_a_restored_value() {
    let (ctx, storage) = context(true).await;
    ctx.restore_sequence(41);
    ctx.begin_message(42);

    ctx.run("a", CALL, op(&Arc::new(AtomicU32::new(0)), b"x")).await.unwrap();

    assert_eq!(ctx.current_sequence(), 42);
    assert_eq!(storage.replay_from(&req_ctx(), "actor-1", 0).await.unwrap()[0].sequence, 42);
}

#[tokio::test]
async fn unbinding_releases_the_actor_and_its_message() {
    let (ctx, _) = context(true).await;
    ctx.begin_message(1);

    ctx.unbind();

    assert!(ctx.state().message.is_none());
    assert_eq!(&*ctx.state().actor_id, "");
}
