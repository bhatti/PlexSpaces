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

//! `ctx.run` side effects through the public [`SideEffectRecorder`] capability: journaling,
//! replay from the journal without re-running, step identity and crash semantics.

use super::*;
use plexspaces_service_traits::{SideEffectError, SideEffectOp, SideEffectRecorder};
use std::sync::atomic::{AtomicU32, Ordering};

const CALL: SideEffectType = SideEffectType::SideEffectTypeExternalCall;

/// An effect that counts its executions and returns `value`.
fn counted(runs: &Arc<AtomicU32>, value: &'static [u8]) -> SideEffectOp<'static> {
    let runs = Arc::clone(runs);
    Box::pin(async move {
        runs.fetch_add(1, Ordering::SeqCst);
        Ok(value.to_vec())
    })
}

fn failing(runs: &Arc<AtomicU32>) -> SideEffectOp<'static> {
    let runs = Arc::clone(runs);
    Box::pin(async move {
        runs.fetch_add(1, Ordering::SeqCst);
        Err("upstream down".into())
    })
}

/// Replay handler that behaves like a deterministic actor: for every replayed message it runs
/// the steps `plan` lists, recording the result of each.
struct StepHandler {
    recorder: Arc<dyn SideEffectRecorder>,
    plan: Vec<(&'static str, SideEffectType)>,
    runs: Arc<AtomicU32>,
    results: Mutex<Vec<Result<Vec<u8>, String>>>,
}

use std::sync::Mutex;

impl StepHandler {
    fn new(
        facet: &DurabilityFacet,
        plan: Vec<(&'static str, SideEffectType)>,
        runs: &Arc<AtomicU32>,
    ) -> Arc<Self> {
        Arc::new(Self {
            recorder: facet.side_effect_recorder(),
            plan,
            runs: Arc::clone(runs),
            results: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl ReplayHandler for Arc<StepHandler> {
    async fn replay_message(
        &self,
        _message: plexspaces_proto::common::v1::Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        for (name, effect_type) in &self.plan {
            let result = self
                .recorder
                .run(name, effect_type.clone(), counted(&self.runs, b"live"))
                .await;
            match result {
                Ok(bytes) => self.results.lock().unwrap().push(Ok(bytes)),
                Err(
                    e @ (SideEffectError::Diverged { .. } | SideEffectError::NotJournaled { .. }),
                ) => return Err(Box::new(e)),
                Err(e) => self.results.lock().unwrap().push(Err(e.to_string())),
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_step_is_journaled_with_its_name_and_real_type_before_the_message_completes() {
    let storage = sqlite().await;
    let facet = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = facet.side_effect_recorder();
    let runs = Arc::new(AtomicU32::new(0));

    facet
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap();
    let result = recorder
        .run(
            "lookup",
            SideEffectType::SideEffectTypeDatabaseQuery,
            counted(&runs, b"row"),
        )
        .await
        .unwrap();
    facet
        .after_method("m", &[], &[], &HashMap::new())
        .await
        .unwrap();

    assert_eq!(result, b"row");
    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(kinds(&entries), ["received", "effect", "processed"]);
    let Some(Entry::SideEffectExecuted(effect)) = &entries[1].entry else {
        panic!()
    };
    assert_eq!(effect.effect_id, "lookup");
    assert_eq!(
        effect.effect_type,
        SideEffectType::SideEffectTypeDatabaseQuery as i32
    );
    assert_eq!(effect.response, b"row");
    assert!(effect.error.is_empty());
}

#[tokio::test]
async fn a_step_outside_message_processing_is_rejected() {
    let storage = sqlite().await;
    let facet = attached(&storage, json!({"replay_on_activation": false})).await;
    let runs = Arc::new(AtomicU32::new(0));

    let err = facet
        .side_effect_recorder()
        .run("early", CALL, counted(&runs, b"x"))
        .await
        .unwrap_err();

    assert!(matches!(err, SideEffectError::OutsideMessage(_)), "{err}");
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restart_serves_completed_steps_from_the_journal_without_running_them() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = first.side_effect_recorder();
    let original_runs = Arc::new(AtomicU32::new(0));
    first
        .before_method("charge", &[], &HashMap::new())
        .await
        .unwrap();
    recorder
        .run("authorize", CALL, counted(&original_runs, b"auth-1"))
        .await
        .unwrap();
    recorder
        .run("capture", CALL, counted(&original_runs, b"cap-1"))
        .await
        .unwrap();
    first
        .after_method("charge", &[], &[], &HashMap::new())
        .await
        .unwrap();
    drop(first);
    assert_eq!(original_runs.load(Ordering::SeqCst), 2);

    let mut second = new_facet(&storage, json!({}));
    let replay_runs = Arc::new(AtomicU32::new(0));
    let handler = StepHandler::new(
        &second,
        vec![("authorize", CALL), ("capture", CALL)],
        &replay_runs,
    );
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(
        replay_runs.load(Ordering::SeqCst),
        0,
        "completed steps never run again"
    );
    assert_eq!(
        *handler.results.lock().unwrap(),
        vec![Ok(b"auth-1".to_vec()), Ok(b"cap-1".to_vec())]
    );
}

#[tokio::test]
async fn steps_with_the_same_name_are_kept_apart_by_position() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = first.side_effect_recorder();
    let runs = Arc::new(AtomicU32::new(0));
    for (method, values) in [("m1", [b"a1", b"a2"]), ("m2", [b"b1", b"b2"])] {
        first
            .before_method(method, &[], &HashMap::new())
            .await
            .unwrap();
        for value in values {
            recorder
                .run("poll", CALL, counted(&runs, value))
                .await
                .unwrap();
        }
        first
            .after_method(method, &[], &[], &HashMap::new())
            .await
            .unwrap();
    }
    drop(first);

    let mut second = new_facet(&storage, json!({}));
    let handler = StepHandler::new(
        &second,
        vec![("poll", CALL), ("poll", CALL)],
        &Arc::new(AtomicU32::new(0)),
    );
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(
        *handler.results.lock().unwrap(),
        vec![
            Ok(b"a1".to_vec()),
            Ok(b"a2".to_vec()),
            Ok(b"b1".to_vec()),
            Ok(b"b2".to_vec())
        ],
        "each message's steps replay in order and never see another message's results"
    );
}

#[tokio::test]
async fn the_message_in_flight_at_the_crash_resumes_after_its_last_journaled_step() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = first.side_effect_recorder();
    let runs = Arc::new(AtomicU32::new(0));
    first
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap();
    recorder
        .run("one", CALL, counted(&runs, b"1"))
        .await
        .unwrap();
    // Crash before step two and before the message completes.
    drop(first);

    let mut second = new_facet(&storage, json!({}));
    let replay_runs = Arc::new(AtomicU32::new(0));
    let handler = StepHandler::new(&second, vec![("one", CALL), ("two", CALL)], &replay_runs);
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(
        replay_runs.load(Ordering::SeqCst),
        1,
        "only the step that never completed runs"
    );
    assert_eq!(
        *handler.results.lock().unwrap(),
        vec![Ok(b"1".to_vec()), Ok(b"live".to_vec())]
    );
    second.on_detach("actor-1").await.unwrap();

    // The live step was journaled, so the next recovery runs nothing at all.
    let mut third = new_facet(&storage, json!({}));
    let third_runs = Arc::new(AtomicU32::new(0));
    let handler = StepHandler::new(&third, vec![("one", CALL), ("two", CALL)], &third_runs);
    third.set_replay_handler(Box::new(handler.clone())).await;
    third.on_attach("actor-1", scope()).await.unwrap();
    assert_eq!(third_runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        *handler.results.lock().unwrap(),
        vec![Ok(b"1".to_vec()), Ok(b"live".to_vec())]
    );
}

#[tokio::test]
async fn a_handler_that_requests_a_different_step_is_reported_as_non_deterministic() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = first.side_effect_recorder();
    first
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap();
    recorder
        .run(
            "journaled",
            CALL,
            counted(&Arc::new(AtomicU32::new(0)), b"1"),
        )
        .await
        .unwrap();
    first
        .after_method("m", &[], &[], &HashMap::new())
        .await
        .unwrap();
    drop(first);

    let mut second = new_facet(&storage, json!({}));
    let handler = StepHandler::new(
        &second,
        vec![("renamed", CALL)],
        &Arc::new(AtomicU32::new(0)),
    );
    second.set_replay_handler(Box::new(handler)).await;
    let err = second.on_attach("actor-1", scope()).await.unwrap_err();
    assert!(err.to_string().contains("diverged"), "{err}");
}

#[tokio::test]
async fn a_completed_message_cannot_grow_new_steps_on_replay() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = first.side_effect_recorder();
    first
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap();
    recorder
        .run("only", CALL, counted(&Arc::new(AtomicU32::new(0)), b"1"))
        .await
        .unwrap();
    first
        .after_method("m", &[], &[], &HashMap::new())
        .await
        .unwrap();
    drop(first);

    let mut second = new_facet(&storage, json!({}));
    let runs = Arc::new(AtomicU32::new(0));
    let handler = StepHandler::new(&second, vec![("only", CALL), ("extra", CALL)], &runs);
    second.set_replay_handler(Box::new(handler)).await;
    let err = second.on_attach("actor-1", scope()).await.unwrap_err();

    assert!(err.to_string().contains("never journaled"), "{err}");
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_failed_step_is_journaled_and_fails_the_same_way_on_replay() {
    let storage = sqlite().await;
    let first = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = first.side_effect_recorder();
    let runs = Arc::new(AtomicU32::new(0));
    first
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap();
    let err = recorder
        .run("flaky", CALL, failing(&runs))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, SideEffectError::Failed { message, .. } if message == "upstream down"),
        "{err}"
    );
    recorder
        .run("after", CALL, counted(&runs, b"ok"))
        .await
        .unwrap();
    first
        .after_method("m", &[], &[], &HashMap::new())
        .await
        .unwrap();
    drop(first);

    let mut second = new_facet(&storage, json!({}));
    let replay_runs = Arc::new(AtomicU32::new(0));
    let handler = StepHandler::new(
        &second,
        vec![("flaky", CALL), ("after", CALL)],
        &replay_runs,
    );
    second.set_replay_handler(Box::new(handler.clone())).await;
    second.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(replay_runs.load(Ordering::SeqCst), 0);
    let results = handler.results.lock().unwrap();
    assert!(matches!(&results[0], Err(message) if message.contains("upstream down")));
    assert_eq!(results[1], Ok(b"ok".to_vec()));
}

#[tokio::test]
async fn disabling_cache_side_effects_runs_steps_every_time_and_journals_nothing() {
    let storage = sqlite().await;
    let facet = attached(
        &storage,
        json!({"replay_on_activation": false, "cache_side_effects": false}),
    )
    .await;
    let recorder = facet.side_effect_recorder();
    let runs = Arc::new(AtomicU32::new(0));

    facet
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap();
    recorder.run("x", CALL, counted(&runs, b"1")).await.unwrap();
    recorder.run("x", CALL, counted(&runs, b"1")).await.unwrap();
    facet
        .after_method("m", &[], &[], &HashMap::new())
        .await
        .unwrap();

    assert_eq!(runs.load(Ordering::SeqCst), 2);
    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(kinds(&entries), ["received", "processed"]);
}

#[tokio::test]
async fn a_failed_handler_closes_its_steps() {
    let storage = sqlite().await;
    let facet = attached(&storage, json!({"replay_on_activation": false})).await;
    let recorder = facet.side_effect_recorder();
    let runs = Arc::new(AtomicU32::new(0));
    facet
        .before_method("m", &[], &HashMap::new())
        .await
        .unwrap();
    recorder.run("x", CALL, counted(&runs, b"1")).await.unwrap();

    facet.on_error("m", "handler failed").await.unwrap();

    let err = recorder
        .run("late", CALL, counted(&runs, b"2"))
        .await
        .unwrap_err();
    assert!(matches!(err, SideEffectError::OutsideMessage(_)));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}
