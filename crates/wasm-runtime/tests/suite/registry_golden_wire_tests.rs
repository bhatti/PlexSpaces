// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The registry wire bytes the SDKs hand-encode, checked against what prost emits.
//!
//! `sdks/testdata/registry_golden.json` is shared by the Python, Go and TypeScript SDK tests.
//! Here the same vectors are replayed through the generated Rust messages and the host's own
//! discover paging, so a disagreement between an SDK codec and the host shows up as a failure.

use plexspaces_proto::object_registry::v1::{
    DiscoverRequest, DiscoverResponse, HealthStatus, HeartbeatRequest, LookupRequest,
    LookupResponse, ObjectRegistration, ObjectType, RegisterRequest, UnregisterRequest,
};
use plexspaces_service_traits::DiscoverPage;
use prost::Message;
use serde_json::Value;

/// The request id the response vectors carry on the wire; `fields` leave it out.
const VECTOR_REQUEST_ID: &str = "r";

fn load_vectors() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../sdks/testdata/registry_golden.json"
    );
    let text = std::fs::read_to_string(path).expect("golden vector file is readable");
    let doc: Value = serde_json::from_str(&text).expect("golden vector file is valid JSON");
    doc["vectors"].as_array().expect("vectors array").clone()
}

fn object_type(name: &str) -> i32 {
    let parsed = match name {
        "actor" => ObjectType::ObjectTypeActor,
        "tuplespace" => ObjectType::ObjectTypeTuplespace,
        "service" => ObjectType::ObjectTypeService,
        "vm" => ObjectType::ObjectTypeVm,
        "application" => ObjectType::ObjectTypeApplication,
        "workflow" => ObjectType::ObjectTypeWorkflow,
        "node" => ObjectType::ObjectTypeNode,
        "process_group" => ObjectType::ObjectTypeProcessGroup,
        other => panic!("unknown object type {other}"),
    };
    parsed as i32
}

fn health_status(name: &str) -> i32 {
    let parsed = match name {
        "unknown" => HealthStatus::HealthStatusUnknown,
        "healthy" => HealthStatus::HealthStatusHealthy,
        "degraded" => HealthStatus::HealthStatusDegraded,
        "dead" => HealthStatus::HealthStatusDead,
        "starting" => HealthStatus::HealthStatusStarting,
        "stopping" => HealthStatus::HealthStatusStopping,
        other => panic!("unknown health status {other}"),
    };
    parsed as i32
}

fn text(fields: &Value, key: &str) -> String {
    fields[key].as_str().unwrap_or_default().to_string()
}

fn texts(fields: &Value, key: &str) -> Vec<String> {
    fields[key]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().expect("string item").to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn object_type_of(fields: &Value) -> i32 {
    fields["object_type"]
        .as_str()
        .map(object_type)
        .unwrap_or_default()
}

fn health_of(fields: &Value) -> i32 {
    fields["health_status"]
        .as_str()
        .map(health_status)
        .unwrap_or_default()
}

/// The timestamp `key` (Unix epoch milliseconds) of `fields` holds, if it is set.
fn timestamp_of(fields: &Value, key: &str) -> Option<prost_types::Timestamp> {
    fields[key].as_i64().map(|millis| prost_types::Timestamp {
        seconds: millis.div_euclid(1000),
        nanos: (millis.rem_euclid(1000) * 1_000_000) as i32,
    })
}

/// `registration` with its timestamps cut to whole milliseconds, the precision `fields` hold.
fn truncated_to_millis(mut registration: ObjectRegistration) -> ObjectRegistration {
    for timestamp in [
        &mut registration.created_at,
        &mut registration.updated_at,
        &mut registration.last_heartbeat,
    ]
    .into_iter()
    .flatten()
    {
        timestamp.nanos -= timestamp.nanos % 1_000_000;
    }
    registration
}

fn registration(fields: &Value) -> ObjectRegistration {
    ObjectRegistration {
        created_at: timestamp_of(fields, "created_at_ms"),
        updated_at: timestamp_of(fields, "updated_at_ms"),
        last_heartbeat: timestamp_of(fields, "last_heartbeat_ms"),
        object_id: text(fields, "object_id"),
        object_type: object_type_of(fields),
        tenant_id: text(fields, "tenant_id"),
        namespace: text(fields, "namespace"),
        grpc_address: text(fields, "grpc_address"),
        object_category: text(fields, "object_category"),
        capabilities: texts(fields, "capabilities"),
        labels: texts(fields, "labels"),
        health_status: health_of(fields),
        alias: text(fields, "alias"),
        ..Default::default()
    }
}

fn registrations(fields: &Value) -> Vec<ObjectRegistration> {
    fields["registrations"]
        .as_array()
        .map(|items| items.iter().map(registration).collect())
        .unwrap_or_default()
}

fn build_request(message: &str, fields: &Value) -> Vec<u8> {
    match message {
        "RegisterRequest" => RegisterRequest {
            registration: Some(registration(fields)),
            ..Default::default()
        }
        .encode_to_vec(),
        "UnregisterRequest" => UnregisterRequest {
            object_id: text(fields, "object_id"),
            object_type: object_type_of(fields),
            tenant_id: text(fields, "tenant_id"),
            namespace: text(fields, "namespace"),
            ..Default::default()
        }
        .encode_to_vec(),
        "HeartbeatRequest" => HeartbeatRequest {
            object_id: text(fields, "object_id"),
            object_type: object_type_of(fields),
            tenant_id: text(fields, "tenant_id"),
            namespace: text(fields, "namespace"),
            ..Default::default()
        }
        .encode_to_vec(),
        "LookupRequest" => LookupRequest {
            object_id: text(fields, "object_id"),
            object_type: object_type_of(fields),
            tenant_id: text(fields, "tenant_id"),
            namespace: text(fields, "namespace"),
            alias: text(fields, "alias"),
            ..Default::default()
        }
        .encode_to_vec(),
        "DiscoverRequest" => DiscoverRequest {
            object_type: object_type_of(fields),
            object_category: text(fields, "object_category"),
            tenant_id: text(fields, "tenant_id"),
            namespace: text(fields, "namespace"),
            capabilities: texts(fields, "capabilities"),
            labels: texts(fields, "labels"),
            health_status: health_of(fields),
            page_size: fields["page_size"].as_i64().unwrap_or_default() as i32,
            page_token: text(fields, "page_token"),
            health_statuses: texts(fields, "health_statuses")
                .iter()
                .map(|name| health_status(name))
                .collect(),
            ..Default::default()
        }
        .encode_to_vec(),
        other => panic!("unknown request message {other}"),
    }
}

/// What the host's prost decoder makes of `wire`, encoded again.
fn host_reencode(message: &str, wire: &[u8]) -> Vec<u8> {
    match message {
        "RegisterRequest" => RegisterRequest::decode(wire).unwrap().encode_to_vec(),
        "UnregisterRequest" => UnregisterRequest::decode(wire).unwrap().encode_to_vec(),
        "HeartbeatRequest" => HeartbeatRequest::decode(wire).unwrap().encode_to_vec(),
        "LookupRequest" => LookupRequest::decode(wire).unwrap().encode_to_vec(),
        "DiscoverRequest" => DiscoverRequest::decode(wire).unwrap().encode_to_vec(),
        other => panic!("unknown request message {other}"),
    }
}

#[test]
fn registry_golden_requests_encode_to_the_sdk_bytes() {
    let mut checked = 0;
    for vector in load_vectors().iter().filter(|v| v["kind"] == "request") {
        let name = vector["name"].as_str().unwrap();
        let message = vector["message"].as_str().unwrap();
        let expected = hex::decode(vector["hex"].as_str().unwrap()).unwrap();

        let encoded = build_request(message, &vector["fields"]);
        // The host decodes the SDK bytes to the same message the fields describe.
        assert_eq!(
            hex::encode(host_reencode(message, &expected)),
            hex::encode(&encoded),
            "{name}: decoding"
        );
        // prost emits `health_statuses` unpacked (the generated field is `packed = "false"`)
        // while the SDKs write the proto3-default packed form; both decode identically, so the
        // byte comparison covers every other vector.
        let has_repeated_enum = vector["fields"]["health_statuses"].is_array();
        if !has_repeated_enum {
            assert_eq!(
                hex::encode(&encoded),
                hex::encode(&expected),
                "{name}: encoding"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, 8, "every request vector is exercised");
}

#[test]
fn registry_golden_lookup_requests_decode_to_the_fields() {
    let vectors = load_vectors();
    let by_id = vectors
        .iter()
        .find(|v| v["name"] == "lookup_request_by_id")
        .unwrap();
    let decoded = LookupRequest::decode(
        hex::decode(by_id["hex"].as_str().unwrap())
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    assert_eq!(decoded.object_id, "a");
    assert_eq!(decoded.object_type, ObjectType::ObjectTypeService as i32);
    assert_eq!(decoded.alias, "z");

    let alias_only = vectors
        .iter()
        .find(|v| v["name"] == "lookup_request_alias_only")
        .unwrap();
    let decoded = LookupRequest::decode(
        hex::decode(alias_only["hex"].as_str().unwrap())
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    assert!(decoded.object_id.is_empty());
    assert_eq!(
        decoded.object_type,
        ObjectType::ObjectTypeUnspecified as i32
    );
    assert_eq!(decoded.alias, "z");
}

#[test]
fn registry_golden_responses_decode_to_the_fields() {
    let mut checked = 0;
    for vector in load_vectors().iter().filter(|v| v["kind"] == "response") {
        let name = vector["name"].as_str().unwrap();
        let wire = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
        let fields = &vector["fields"];

        match vector["message"].as_str().unwrap() {
            "LookupResponse" => {
                let decoded = LookupResponse::decode(wire.as_slice()).unwrap();
                assert_eq!(
                    decoded.found,
                    fields["found"].as_bool().unwrap_or_default(),
                    "{name}"
                );
                assert_eq!(
                    decoded.registration.map(truncated_to_millis),
                    fields.get("registration").map(registration),
                    "{name}: registration"
                );
                assert!(
                    decoded.request_id.is_empty() || decoded.request_id == VECTOR_REQUEST_ID,
                    "{name}: request id"
                );
            }
            "DiscoverResponse" => {
                let decoded = DiscoverResponse::decode(wire.as_slice()).unwrap();
                let shown: Vec<_> = decoded
                    .registrations
                    .into_iter()
                    .map(truncated_to_millis)
                    .collect();
                assert_eq!(shown, registrations(fields), "{name}: registrations");
                assert_eq!(
                    decoded.total_count,
                    fields["total_count"].as_i64().unwrap_or_default(),
                    "{name}: total_count"
                );
                assert_eq!(
                    decoded.next_page_token,
                    text(fields, "next_page_token"),
                    "{name}"
                );
                assert_eq!(
                    decoded.has_more,
                    fields["has_more"].as_bool().unwrap_or_default(),
                    "{name}: has_more"
                );
                assert!(
                    decoded.request_id.is_empty() || decoded.request_id == VECTOR_REQUEST_ID,
                    "{name}: request id"
                );
            }
            other => panic!("unknown response message {other}"),
        }
        checked += 1;
    }
    assert_eq!(checked, 5, "every response vector is exercised");
}

#[test]
fn registry_golden_discover_responses_match_the_host_paging_encoding() {
    for vector in load_vectors()
        .iter()
        .filter(|v| v["kind"] == "response" && v["message"] == "DiscoverResponse")
    {
        let name = vector["name"].as_str().unwrap();
        let wire = hex::decode(vector["hex"].as_str().unwrap()).unwrap();
        let fields = &vector["fields"];
        let decoded = DiscoverResponse::decode(wire.as_slice()).unwrap();

        let page = DiscoverPage {
            registrations: registrations(fields),
            has_more: fields["has_more"].as_bool().unwrap_or_default(),
            next_page_token: text(fields, "next_page_token"),
        };
        let host = page.into_response(decoded.request_id.clone());

        // total_count is the number of registrations in the returned page.
        assert_eq!(host.total_count, host.registrations.len() as i64, "{name}");
        assert_eq!(host, decoded, "{name}: host message");
        assert_eq!(host.encode_to_vec(), wire, "{name}: host bytes");
    }
}
