// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The `GetApplicationStatusResponse` wire bytes the SDKs hand-decode, checked against what
//! prost emits.
//!
//! `sdks/testdata/application_status_golden.json` is shared by the Python, Go and TypeScript SDK
//! tests, which decode its `hex` and compare with its `fields`. Here the same vectors go through
//! the generated Rust messages, so the golden bytes cannot drift from the proto: a field renumbered
//! in `application.proto` fails this test before it silently breaks three decoders.

use std::collections::HashMap;

use plexspaces_proto::application::v1::{
    ApplicationInfo, ApplicationMetrics, ApplicationRuntimeState, ApplicationStatus,
    GetApplicationStatusResponse,
};
use prost::Message;
use serde_json::Value;

fn load_vectors() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdks/testdata/application_status_golden.json"
    );
    let text = std::fs::read_to_string(path).expect("golden vector file is readable");
    let doc: Value = serde_json::from_str(&text).expect("golden vector file is valid JSON");
    doc["vectors"].as_array().expect("vectors array").clone()
}

fn text(fields: &Value, key: &str) -> String {
    fields[key].as_str().unwrap_or_default().to_string()
}

fn number(fields: &Value, key: &str) -> u64 {
    fields[key].as_u64().unwrap_or_default()
}

fn status(name: &str) -> i32 {
    let parsed = match name {
        "APPLICATION_STATUS_UNSPECIFIED" => ApplicationStatus::ApplicationStatusUnspecified,
        "APPLICATION_STATUS_LOADING" => ApplicationStatus::ApplicationStatusLoading,
        "APPLICATION_STATUS_STARTING" => ApplicationStatus::ApplicationStatusStarting,
        "APPLICATION_STATUS_RUNNING" => ApplicationStatus::ApplicationStatusRunning,
        "APPLICATION_STATUS_STOPPING" => ApplicationStatus::ApplicationStatusStopping,
        "APPLICATION_STATUS_STOPPED" => ApplicationStatus::ApplicationStatusStopped,
        "APPLICATION_STATUS_FAILED" => ApplicationStatus::ApplicationStatusFailed,
        other => panic!("unknown application status {other}"),
    };
    parsed as i32
}

fn counts(fields: &Value, key: &str) -> HashMap<String, u64> {
    fields[key]
        .as_object()
        .map(|entries| {
            entries
                .iter()
                .map(|(name, count)| (name.clone(), count.as_u64().expect("count")))
                .collect()
        })
        .unwrap_or_default()
}

fn metrics(fields: &Value) -> ApplicationMetrics {
    ApplicationMetrics {
        actor_counts: counts(fields, "actor_counts"),
        supervisor_count: number(fields, "supervisor_count") as u32,
        uptime_seconds: number(fields, "uptime_seconds"),
        message_count: number(fields, "message_count"),
        error_count: number(fields, "error_count"),
        counter_metrics: counts(fields, "counter_metrics"),
        latency_totals_ms: counts(fields, "latency_totals_ms"),
        latency_max_ms: counts(fields, "latency_max_ms"),
        latency_samples: counts(fields, "latency_samples"),
    }
}

fn application(fields: &Value) -> ApplicationInfo {
    ApplicationInfo {
        application_id: text(fields, "application_id"),
        name: text(fields, "name"),
        tenant_id: text(fields, "tenant_id"),
        version: text(fields, "version"),
        status: fields["status"].as_str().map(status).unwrap_or_default(),
        deployed_at: fields
            .get("deployed_at_seconds")
            .map(|seconds| prost_types::Timestamp {
                seconds: seconds.as_i64().expect("seconds"),
                nanos: 0,
            }),
        metrics: fields.get("metrics").map(metrics),
        namespace: text(fields, "namespace"),
    }
}

fn state(fields: &Value) -> ApplicationRuntimeState {
    ApplicationRuntimeState {
        name: text(fields, "name"),
        status: fields["status"].as_str().map(status).unwrap_or_default(),
        start_timestamp_ms: fields["start_timestamp_ms"].as_i64().unwrap_or_default(),
        ..Default::default()
    }
}

/// The message a vector's `fields` describe.
fn response(fields: &Value) -> GetApplicationStatusResponse {
    GetApplicationStatusResponse {
        request_id: text(fields, "request_id"),
        application: fields.get("application").map(application),
        state: fields.get("state").map(state),
        error: fields.get("error").map(|_| text(fields, "error")),
        node_id: text(fields, "node_id"),
        node_address: text(fields, "node_address"),
    }
}

#[test]
fn application_status_golden_vectors_match_what_prost_emits_and_reads() {
    let vectors = load_vectors();
    assert!(!vectors.is_empty(), "the golden file lists no vectors");
    let mut checked = 0;
    for vector in &vectors {
        let name = vector["name"].as_str().unwrap();
        let wire = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
        let expected = response(&vector["fields"]);

        match vector["host"].as_str().unwrap() {
            "encodes" => {
                assert_eq!(
                    hex::encode(expected.encode_to_vec()),
                    hex::encode(&wire),
                    "{name}: encoding"
                );
                let decoded = GetApplicationStatusResponse::decode(wire.as_slice()).unwrap();
                assert_eq!(decoded, expected, "{name}: decoding");
            }
            "decodes" => {
                let decoded = GetApplicationStatusResponse::decode(wire.as_slice()).unwrap();
                // Only the fields the vector lists are compared: the other bytes are a payload
                // that merely must not read as an application.
                assert_eq!(
                    decoded.application, expected.application,
                    "{name}: application"
                );
                assert_eq!(decoded.error, expected.error, "{name}: error");
            }
            "rejects" => {
                // The vector ends inside field 5 (`node_id`): a buffer underflow on that field.
                let error = GetApplicationStatusResponse::decode(wire.as_slice())
                    .expect_err("prost accepts bytes the vector marks as truncated");
                assert_eq!(
                    error.to_string(),
                    "failed to decode Protobuf message: \
                     GetApplicationStatusResponse.node_id: buffer underflow",
                    "{name}"
                );
            }
            other => panic!("{name}: unknown host check {other}"),
        }
        checked += 1;
    }
    assert_eq!(checked, vectors.len(), "every vector is exercised");
}
