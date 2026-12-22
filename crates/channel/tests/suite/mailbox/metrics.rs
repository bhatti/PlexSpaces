// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Exported counters carry only bounded labels (tenant, namespace, backend, outcome).

use super::common::*;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use metrics_util::MetricKind;
use plexspaces_channel::mailbox::{
    mailbox_config_default, BackpressureStrategy, Mailbox, MailboxError, OrderingStrategy,
};
use std::collections::BTreeMap;

type Series = BTreeMap<(String, Vec<(String, String)>), u64>;

fn counters(snapshotter: &metrics_util::debugging::Snapshotter) -> Series {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.kind() == MetricKind::Counter)
        .filter_map(|(key, _, _, value)| {
            let DebugValue::Counter(n) = value else {
                return None;
            };
            let labels = key
                .key()
                .labels()
                .map(|l| (l.key().to_string(), l.value().to_string()))
                .collect();
            Some(((key.key().name().to_string(), labels), n))
        })
        .collect()
}

fn count(series: &Series, name: &str, outcome: &str) -> u64 {
    series
        .iter()
        .filter(|((n, labels), _)| {
            n == name
                && (outcome.is_empty()
                    || labels.iter().any(|(k, v)| k == "outcome" && v == outcome))
        })
        .map(|(_, v)| *v)
        .sum()
}

#[tokio::test]
async fn enqueue_counters_use_outcome_tenant_namespace_and_backend_labels_only() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let cfg = config(
        OrderingStrategy::OrderingFifo,
        BackpressureStrategy::BackpressureStrategyError,
        1,
    );
    let mailbox_id = "mailbox-id-must-not-be-a-label";
    let (mailbox, mut rx) = Mailbox::new(
        cfg,
        mailbox_id.into(),
        "acme".into(),
        "prod".into(),
        None,
        None,
    )
    .await
    .unwrap();
    mailbox.enqueue(msg("a")).await.unwrap();
    assert!(matches!(
        mailbox.enqueue(msg("b")).await,
        Err(MailboxError::Full { .. })
    ));
    mailbox.enqueue(typed("sig", "__DOWN__")).await.unwrap();
    mailbox
        .enqueue(typed("sig", "__user_defined_unbounded_type__"))
        .await
        .unwrap();
    rx.dequeue().await.unwrap();
    rx.dequeue().await.unwrap();

    let series = counters(&snapshotter);
    let enqueue = "plexspaces_mailbox_enqueue_total";
    assert_eq!(count(&series, enqueue, "accepted"), 1);
    assert_eq!(count(&series, enqueue, "rejected_full"), 1);
    assert_eq!(
        count(&series, "plexspaces_mailbox_ctrl_enqueued_total", ""),
        2
    );
    assert_eq!(
        count(&series, "plexspaces_mailbox_ctrl_dequeued_total", ""),
        2
    );

    let allowed = [
        "tenant_id",
        "namespace",
        "backend",
        "outcome",
        "message_type",
    ];
    for (name, labels) in series.keys() {
        assert!(name.starts_with("plexspaces_mailbox_"), "{name}");
        for (key, value) in labels {
            assert!(
                allowed.contains(&key.as_str()),
                "unbounded label {key} on {name}"
            );
            assert!(!value.contains(mailbox_id), "mailbox id leaked into {name}");
            assert!(
                !value.contains("user_defined"),
                "free-form type leaked into {name}"
            );
        }
        let get = |k: &str| {
            labels
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("tenant_id"), Some("acme"), "{name}");
        assert_eq!(get("namespace"), Some("prod"), "{name}");
        assert_eq!(get("backend"), Some("in_memory"), "{name}");
    }
}

#[tokio::test]
async fn drop_policy_and_duplicate_outcomes_are_exported() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let cfg = config(
        OrderingStrategy::OrderingFifo,
        BackpressureStrategy::BackpressureStrategyDropOldest,
        1,
    );
    let (mailbox, _rx) = open(cfg).await;
    mailbox.enqueue(msg("a")).await.unwrap();
    mailbox.enqueue(msg("b")).await.unwrap();

    let (newest, _rx2) = open(config(
        OrderingStrategy::OrderingFifo,
        BackpressureStrategy::BackpressureStrategyDropNewest,
        1,
    ))
    .await;
    newest.enqueue(msg("a")).await.unwrap();
    newest.enqueue(msg("b")).await.unwrap();

    let (plain, _rx3) = open(mailbox_config_default()).await;
    plain.enqueue(overwrite("v1", "k", None)).await.unwrap();
    plain.enqueue(overwrite("v0", "k", Some(0))).await.unwrap();
    plain.enqueue(overwrite("v9", "k", Some(9))).await.unwrap();
    plain
        .enqueue(overwrite("v1-stale", "k", Some(1)))
        .await
        .unwrap();

    let series = counters(&snapshotter);
    let enqueue = "plexspaces_mailbox_enqueue_total";
    assert_eq!(count(&series, enqueue, "accepted_evicted_oldest"), 1);
    assert_eq!(count(&series, enqueue, "dropped_newest"), 1);
    assert_eq!(count(&series, enqueue, "stale_overwrite"), 1);
}

#[tokio::test]
async fn delivery_counters_record_acks_and_nacks_with_bounded_labels() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let (mailbox, mut rx) = open_default().await;
    for payload in ["ok", "bad"] {
        mailbox.enqueue(msg(payload)).await.unwrap();
    }
    let ok = rx.dequeue().await.unwrap();
    let bad = rx.dequeue().await.unwrap();
    mailbox.ack_message(&ok).await.unwrap();
    mailbox
        .nack_message(&bad, Some("handler failed with a long free-form error"))
        .await
        .unwrap();

    let series = counters(&snapshotter);
    let delivery = "plexspaces_mailbox_delivery_total";
    assert_eq!(count(&series, delivery, "acked"), 1);
    assert_eq!(count(&series, delivery, "nacked"), 1);
    for (name, labels) in series.keys().filter(|(n, _)| n == delivery) {
        assert!(
            labels.iter().all(|(k, v)| {
                ["tenant_id", "namespace", "backend", "outcome"].contains(&k.as_str())
                    && !v.contains("free-form")
            }),
            "{name}: {labels:?}"
        );
    }
}
