// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Durable section: what the durability facet costs per message on a file-backed SQLite journal.
//
// The facet is driven directly (`before_method` then `after_method`, as the actor loop does) so
// the number is the journal's own cost, not mailbox or handler cost. Heartbeats change nothing;
// updates mark the message changed. `all` journals every message, `on_change` only updates.

use crate::{Samples, NAMESPACE, TENANT};
use plexspaces_journaling::{DurabilityFacet, JournalStorage, SqliteJournalStorage};
use plexspaces_sdk::{Facet, RequestContextExt as _};
use plexspaces_service_traits::SideEffectRecorder;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

const HEARTBEATS: usize = 2_000;
const WRITERS: usize = 8;
const UPDATES_PER_WRITER: usize = 500;

async fn facet_for(storage: &Arc<dyn JournalStorage>, mode: &str, actor: &str) -> DurabilityFacet {
    let mut facet = DurabilityFacet::new(
        Arc::clone(storage),
        json!({ "journal": mode, "checkpoint_interval": 0, "replay_on_activation": false }),
        90,
    );
    facet
        .on_attach(actor, json!({ "_tenant_id": TENANT, "_namespace": NAMESPACE }))
        .await
        .expect("attach durability facet");
    facet
}

/// One message through the facet; `changed` marks it as a state change.
async fn message(facet: &DurabilityFacet, changed: bool) {
    let headers = HashMap::new();
    facet.before_method("m", &[0; 16], &headers).await.expect("before");
    if changed {
        facet.side_effect_recorder().mark_changed();
    }
    facet.after_method("m", &[0; 16], &[], &headers).await.expect("after");
}

pub(crate) async fn durable() -> Value {
    let mut modes = Vec::new();
    for mode in ["all", "on_change"] {
        let path = format!("/tmp/actor-bench-durable-{}.db", ulid::Ulid::new());
        let storage: Arc<dyn JournalStorage> =
            Arc::new(SqliteJournalStorage::new(&path).await.expect("journal storage"));
        let ctx = plexspaces_sdk::RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string());

        let heartbeat_facet = facet_for(&storage, mode, "heartbeat-actor").await;
        let mut heartbeats = Samples::default();
        let started = Instant::now();
        for _ in 0..HEARTBEATS {
            let t = Instant::now();
            message(&heartbeat_facet, false).await;
            heartbeats.add(t.elapsed());
        }
        let heartbeat_rate = HEARTBEATS as f64 / started.elapsed().as_secs_f64();
        let heartbeat_rows =
            storage.replay_from(&ctx, "heartbeat-actor", 0).await.expect("replay").len();

        let started = Instant::now();
        let mut writers = tokio::task::JoinSet::new();
        for writer in 0..WRITERS {
            let facet = facet_for(&storage, mode, &format!("writer-{writer}")).await;
            writers.spawn(async move {
                for _ in 0..UPDATES_PER_WRITER {
                    message(&facet, true).await;
                }
            });
        }
        while let Some(done) = writers.join_next().await {
            done.expect("writer");
        }
        let update_rate = (WRITERS * UPDATES_PER_WRITER) as f64 / started.elapsed().as_secs_f64();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{path}{suffix}"));
        }
        modes.push(json!({
            "journal": mode,
            "heartbeat": heartbeats.summary(),
            "heartbeats_per_sec": heartbeat_rate,
            "heartbeat_rows": heartbeat_rows,
            "concurrent_updates_per_sec": update_rate,
        }));
    }
    json!({ "heartbeats": HEARTBEATS, "writers": WRITERS, "updates_per_writer": UPDATES_PER_WRITER, "modes": modes })
}

pub(crate) fn print(section: &Value) {
    println!(
        "\nDURABLE  ({} heartbeats on one actor; {} writers x {} updates)",
        section["heartbeats"], section["writers"], section["updates_per_writer"]
    );
    for mode in section["modes"].as_array().into_iter().flatten() {
        println!(
            "  journal {:<10} heartbeat p50 {:>9.1}µs  {:>9.0}/s  rows {:>5}   updates {:>9.0}/s",
            mode["journal"].as_str().unwrap_or(""),
            mode["heartbeat"]["p50_us"].as_f64().unwrap_or(0.0),
            mode["heartbeats_per_sec"].as_f64().unwrap_or(0.0),
            mode["heartbeat_rows"],
            mode["concurrent_updates_per_sec"].as_f64().unwrap_or(0.0)
        );
    }
}
