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

//! `journal: "on_change"`: a message is journaled only when its handler ran a step or called
//! `mark_changed`, or failed; an unchanged message writes nothing.

use super::*;

const ON_CHANGE: &str = "on_change";

async fn on_change_facet(storage: &Arc<dyn JournalStorage>) -> DurabilityFacet {
    attached(
        storage,
        json!({"journal": ON_CHANGE, "replay_on_activation": false}),
    )
    .await
}

async fn journal_kinds(storage: &Arc<dyn JournalStorage>) -> Vec<&'static str> {
    kinds(&storage.replay_from(&ctx(), "actor-1", 0).await.unwrap())
}

#[tokio::test]
async fn an_unchanged_message_writes_no_journal_entry() {
    let storage = sqlite().await;
    let facet = on_change_facet(&storage).await;

    for _ in 0..3 {
        process(&facet, "heartbeat").await;
    }

    assert!(journal_kinds(&storage).await.is_empty());
    assert_eq!(facet.context.current_sequence(), 0);
}

#[tokio::test]
async fn a_message_marked_changed_is_journaled_as_one_pair() {
    let storage = sqlite().await;
    let facet = on_change_facet(&storage).await;
    let headers = HashMap::new();

    facet.before_method("deposit", &[1], &headers).await.unwrap();
    facet.side_effect_recorder().mark_changed();
    facet
        .after_method("deposit", &[1], &[], &headers)
        .await
        .unwrap();

    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(kinds(&entries), ["received", "processed"]);
    assert_eq!(
        entries.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        [1, 2]
    );
    match &entries[0].entry {
        Some(Entry::MessageReceived(received)) => {
            assert_eq!(received.message_type, "deposit");
            assert_eq!(received.payload, [1]);
        }
        other => panic!("expected MessageReceived, got {other:?}"),
    }
}

#[tokio::test]
async fn a_message_that_ran_a_step_is_journaled_in_order() {
    let storage = sqlite().await;
    let facet = on_change_facet(&storage).await;
    let headers = HashMap::new();

    facet.before_method("charge", &[], &headers).await.unwrap();
    let result = facet
        .side_effect_recorder()
        .run(
            "payment",
            SideEffectType::SideEffectTypeExternalCall,
            Box::pin(async { Ok(b"paid".to_vec()) }),
        )
        .await
        .unwrap();
    assert_eq!(result, b"paid");
    facet.after_method("charge", &[], &[], &headers).await.unwrap();

    assert_eq!(
        journal_kinds(&storage).await,
        ["received", "effect", "processed"]
    );
}

#[tokio::test]
async fn a_failed_message_is_journaled_even_when_unchanged() {
    let storage = sqlite().await;
    let facet = on_change_facet(&storage).await;

    process_failing(&facet, "poison", "boom").await;

    let entries = storage.replay_from(&ctx(), "actor-1", 0).await.unwrap();
    assert_eq!(kinds(&entries), ["received", "processed"]);
    match &entries[1].entry {
        Some(Entry::MessageProcessed(processed)) => {
            assert_eq!(processed.result, ProcessingResult::ProcessingResultError as i32);
            assert_eq!(processed.error_message, "boom");
        }
        other => panic!("expected MessageProcessed, got {other:?}"),
    }
}

#[tokio::test]
async fn the_change_flag_does_not_leak_into_the_next_message() {
    let storage = sqlite().await;
    let facet = on_change_facet(&storage).await;
    let headers = HashMap::new();

    facet.before_method("deposit", &[], &headers).await.unwrap();
    facet.side_effect_recorder().mark_changed();
    facet.after_method("deposit", &[], &[], &headers).await.unwrap();
    process(&facet, "heartbeat").await;

    assert_eq!(journal_kinds(&storage).await, ["received", "processed"]);
}

#[tokio::test]
async fn all_mode_still_journals_every_message() {
    let storage = sqlite().await;
    let facet = attached(&storage, json!({"replay_on_activation": false})).await;

    process(&facet, "heartbeat").await;

    assert_eq!(journal_kinds(&storage).await, ["received", "processed"]);
}

#[tokio::test]
async fn recovery_replays_changed_messages_and_skips_unchanged_ones() {
    let storage = sqlite().await;
    let mut first = on_change_facet(&storage).await;
    let headers = HashMap::new();
    process(&first, "heartbeat").await;
    first.before_method("deposit", &[], &headers).await.unwrap();
    first.side_effect_recorder().mark_changed();
    first.after_method("deposit", &[], &[], &headers).await.unwrap();
    process(&first, "heartbeat").await;
    first.on_detach("actor-1").await.unwrap();

    let recovering = new_facet(&storage, json!({"journal": ON_CHANGE}));
    let handler = super::recovery::RecordingHandler::new(&[]);
    recovering.set_replay_handler(Box::new(Arc::clone(&handler))).await;
    let mut recovering = recovering;
    recovering.on_attach("actor-1", scope()).await.unwrap();

    assert_eq!(handler.replayed(), ["deposit"]);
    assert_eq!(recovering.context.current_sequence(), 2);
}

#[test]
fn the_journal_key_accepts_only_known_modes() {
    assert!(config::parse_config(&json!({"journal": "all"})).is_ok());
    assert!(config::parse_config(&json!({"journal": "on_change"})).is_ok());
    assert!(config::parse_config(&json!({"journal": "sometimes"}))
        .unwrap_err()
        .contains("'journal' must be"));
    assert!(config::parse_config(&json!({"journal": 1})).is_err());
}

#[tokio::test]
async fn concurrent_steps_of_one_handler_share_the_flushed_sequence() {
    let storage = sqlite().await;
    let facet = on_change_facet(&storage).await;
    let recorder = facet.side_effect_recorder();
    let headers = HashMap::new();

    facet.before_method("fanout", &[], &headers).await.unwrap();
    let step = |name: &'static str| {
        let recorder = Arc::clone(&recorder);
        async move {
            recorder
                .run(
                    name,
                    SideEffectType::SideEffectTypeExternalCall,
                    Box::pin(async { Ok(Vec::new()) }),
                )
                .await
        }
    };
    let (first, second) = tokio::join!(step("a"), step("b"));
    first.unwrap();
    second.unwrap();
    facet.after_method("fanout", &[], &[], &headers).await.unwrap();

    assert_eq!(
        journal_kinds(&storage).await,
        ["received", "effect", "effect", "processed"]
    );
}

#[tokio::test]
async fn a_failed_flush_keeps_the_message_so_its_failure_is_journaled_whole() {
    let storage = FaultyStorage::new(sqlite().await);
    let shared: Arc<dyn JournalStorage> = storage.clone();
    let facet = on_change_facet(&shared).await;
    let headers = HashMap::new();

    facet.before_method("charge", &[], &headers).await.unwrap();
    storage
        .fail_append
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let step = facet
        .side_effect_recorder()
        .run(
            "payment",
            SideEffectType::SideEffectTypeExternalCall,
            Box::pin(async { Ok(Vec::new()) }),
        )
        .await;
    assert!(step.is_err(), "the step cannot run when its arrival cannot be journaled");
    storage
        .fail_append
        .store(false, std::sync::atomic::Ordering::SeqCst);
    facet.on_error("charge", "boom").await.unwrap();

    assert_eq!(journal_kinds(&shared).await, ["received", "processed"]);
}
