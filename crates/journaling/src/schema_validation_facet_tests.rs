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

//! Unit tests for `SchemaValidationFacet` and its factory.

use super::*;
use plexspaces_facet::InterceptResult;
use serde_json::json;

fn make_facet(mode: &str, schemas: serde_json::Map<String, Value>) -> SchemaValidationFacet {
    let config = json!({
        "validation_mode": mode,
        "method_schemas": schemas,
    });
    SchemaValidationFacet::new(config, SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY)
        .expect("facet construction should succeed with valid schemas")
}

fn args(v: Value) -> Vec<u8> {
    serde_json::to_vec(&v).unwrap()
}

fn empty_headers() -> HashMap<String, String> {
    HashMap::new()
}

// ── Construction ──────────────────────────────────────────────────────────

#[test]
fn test_construction_default_priority() {
    let facet = make_facet("strict", serde_json::Map::new());
    assert_eq!(
        facet.get_priority(),
        SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY
    );
    assert_eq!(facet.facet_type(), "schema_validation");
}

#[test]
fn test_construction_invalid_schema_fails_loudly() {
    let config = json!({
        "method_schemas": { "transfer": "not-valid-json{{" }
    });
    let result = SchemaValidationFacet::new(config, 95);
    assert!(
        matches!(
            &result,
            Err(FacetError::InvalidConfig(m)) if m.starts_with(
                "schema_validation: method 'transfer' has invalid JSON schema string: "
            )
        ),
        "invalid JSON schema must fail at construction: {:?}",
        result.as_ref().err()
    );
    let err = result.unwrap_err();
    assert!(
        format!("{:?}", err).contains("invalid JSON schema"),
        "error should mention 'invalid JSON schema'"
    );
}

#[test]
fn test_construction_schema_as_object() {
    // Schema as inline JSON object (not a string) must also compile correctly
    let config = json!({
        "method_schemas": {
            "transfer": {
                "type": "object",
                "required": ["amount"],
                "properties": {"amount": {"type": "number"}}
            }
        }
    });
    assert!(SchemaValidationFacet::new(config, 95).is_ok());
}

// ── Strict mode ───────────────────────────────────────────────────────────

#[tokio::test]
async fn test_strict_valid_input_passes() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "transfer".to_string(),
        json!(r#"{"type":"object","required":["to","amount"],"properties":{"to":{"type":"string"},"amount":{"type":"number","minimum":0}}}"#),
    );
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    let input = args(json!({"to": "alice", "amount": 100.0}));
    let result = facet
        .before_method("transfer", &input, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result, InterceptResult::Continue));
}

#[tokio::test]
async fn test_strict_missing_required_field_rejected() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "transfer".to_string(),
        json!(r#"{"type":"object","required":["to","amount"]}"#),
    );
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    // Missing "amount"
    let input = args(json!({"to": "alice"}));
    let result = facet
        .before_method("transfer", &input, &empty_headers())
        .await
        .unwrap();
    match result {
        InterceptResult::Reject(rejection) => {
            assert_eq!(
                rejection.code(),
                plexspaces_facet::FacetRejectionCode::FacetRejectionCodeInvalidArgument
            );
            assert!(
                rejection.message.contains("transfer"),
                "{}",
                rejection.message
            );
            assert!(
                rejection.message.contains("amount"),
                "{}",
                rejection.message
            );
        }
        other => panic!("expected Reject, got {:?}", other),
    }
}

#[tokio::test]
async fn test_strict_integer_type_correct() {
    // A float must FAIL when schema says "integer"
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "set_count".to_string(),
        json!(r#"{"type":"object","properties":{"count":{"type":"integer"}}}"#),
    );
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    // 3.14 is NOT an integer
    let input = args(json!({"count": 3.14}));
    let result = facet
        .before_method("set_count", &input, &empty_headers())
        .await
        .unwrap();
    assert!(
        matches!(result, InterceptResult::Reject(_)),
        "float 3.14 must fail type:integer"
    );

    // 3 (integer) must pass
    let input_int = args(json!({"count": 3}));
    let result_int = facet
        .before_method("set_count", &input_int, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result_int, InterceptResult::Continue));
}

#[tokio::test]
async fn test_strict_min_length_enforced() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "search".to_string(),
        json!(r#"{"type":"object","properties":{"query":{"type":"string","minLength":1}}}"#),
    );
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    // Empty string → rejected
    let input = args(json!({"query": ""}));
    let result = facet
        .before_method("search", &input, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result, InterceptResult::Reject(_)));

    // Non-empty → allowed
    let input_ok = args(json!({"query": "hello"}));
    let result_ok = facet
        .before_method("search", &input_ok, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result_ok, InterceptResult::Continue));
}

#[tokio::test]
async fn test_strict_enum_enforced() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "set_mode".to_string(),
        json!(r#"{"type":"object","properties":{"mode":{"enum":["fast","slow","off"]}}}"#),
    );
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    let bad = args(json!({"mode": "turbo"}));
    assert!(matches!(
        facet
            .before_method("set_mode", &bad, &empty_headers())
            .await
            .unwrap(),
        InterceptResult::Reject(_)
    ));

    let good = args(json!({"mode": "fast"}));
    assert!(matches!(
        facet
            .before_method("set_mode", &good, &empty_headers())
            .await
            .unwrap(),
        InterceptResult::Continue
    ));
}

#[tokio::test]
async fn test_strict_pattern_enforced() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "set_code".to_string(),
        json!(r#"{"type":"object","properties":{"code":{"type":"string","pattern":"^[A-Z]{3}-\\d{4}$"}}}"#),
    );
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    let bad = args(json!({"code": "abc-123"}));
    assert!(matches!(
        facet
            .before_method("set_code", &bad, &empty_headers())
            .await
            .unwrap(),
        InterceptResult::Reject(_)
    ));

    let good = args(json!({"code": "ABC-1234"}));
    assert!(matches!(
        facet
            .before_method("set_code", &good, &empty_headers())
            .await
            .unwrap(),
        InterceptResult::Continue
    ));
}

#[tokio::test]
async fn test_no_schema_for_method_passes() {
    // No schema registered for "unknown_method" → always pass
    let facet = make_facet("strict", serde_json::Map::new());
    let input = args(json!({"anything": "goes"}));
    let result = facet
        .before_method("unknown_method", &input, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result, InterceptResult::Continue));
}

// ── Warn mode ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_warn_invalid_still_continues() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "transfer".to_string(),
        json!(r#"{"type":"object","required":["amount"]}"#),
    );
    let mut facet = make_facet("warn", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    // Missing "amount" — in warn mode this must still Continue
    let input = args(json!({"irrelevant": true}));
    let result = facet
        .before_method("transfer", &input, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result, InterceptResult::Continue));
}

// ── Permissive mode ───────────────────────────────────────────────────────

#[tokio::test]
async fn test_permissive_always_continues() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "transfer".to_string(),
        json!(r#"{"type":"object","required":["amount"]}"#),
    );
    let facet = make_facet("permissive", schemas);

    // Missing "amount" — permissive always passes
    let input = args(json!({}));
    let result = facet
        .before_method("transfer", &input, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result, InterceptResult::Continue));
}

// ── Validation mode parsing ───────────────────────────────────────────────

#[test]
fn test_validation_mode_parses_known_modes() {
    assert_eq!(
        "strict".parse::<ValidationMode>().unwrap(),
        ValidationMode::Strict
    );
    assert_eq!(
        "warn".parse::<ValidationMode>().unwrap(),
        ValidationMode::Warn
    );
    assert_eq!(
        "permissive".parse::<ValidationMode>().unwrap(),
        ValidationMode::Permissive
    );
}

#[test]
fn test_unknown_validation_mode_fails_loudly() {
    assert!(matches!(
        "lenient".parse::<ValidationMode>(),
        Err(FacetError::InvalidConfig(m)) if m.contains("unknown validation_mode 'lenient'")
    ));
    let result = SchemaValidationFacet::new(json!({ "validation_mode": "lenient" }), 95);
    assert!(matches!(result, Err(FacetError::InvalidConfig(_))));
    let result = SchemaValidationFacet::new(json!({ "validation_mode": 3 }), 95);
    assert!(matches!(result, Err(FacetError::InvalidConfig(_))));
}

// ── Priority and config ───────────────────────────────────────────────────

#[test]
fn test_custom_priority() {
    let config = json!({ "priority": 80 });
    let facet = SchemaValidationFacet::new(config, 80).unwrap();
    assert_eq!(facet.get_priority(), 80);
}

#[tokio::test]
async fn test_on_attach_sets_actor_id() {
    let mut facet = make_facet("strict", serde_json::Map::new());
    assert!(facet.actor_id.is_none());
    facet
        .on_attach("my-actor", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();
    assert_eq!(facet.actor_id.as_deref(), Some("my-actor"));
    facet.on_detach("my-actor").await.unwrap();
    assert!(facet.actor_id.is_none());
}

// ── Non-JSON input ────────────────────────────────────────────────────────

#[tokio::test]
async fn test_non_json_input_rejected_in_strict() {
    let mut schemas = serde_json::Map::new();
    schemas.insert("m".to_string(), json!(r#"{"type":"object"}"#));
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("actor-1", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    let bad_bytes = b"not json at all {{";
    let result = facet
        .before_method("m", bad_bytes, &empty_headers())
        .await
        .unwrap();
    assert!(matches!(result, InterceptResult::Reject(_)));
}

// ── Multiple schemas on same facet ────────────────────────────────────────

#[tokio::test]
async fn test_multiple_methods_independent_schemas() {
    let mut schemas = serde_json::Map::new();
    schemas.insert(
        "deposit".to_string(),
        json!(r#"{"type":"object","required":["amount"],"properties":{"amount":{"type":"number","minimum":0}}}"#),
    );
    schemas.insert(
        "withdraw".to_string(),
        json!(r#"{"type":"object","required":["amount"],"properties":{"amount":{"type":"number","maximum":10000}}}"#),
    );
    let mut facet = make_facet("strict", schemas);
    facet
        .on_attach("bank", json!({"_tenant_id": "t1", "_namespace": "ns1"}))
        .await
        .unwrap();

    // deposit: negative fails
    assert!(matches!(
        facet
            .before_method("deposit", &args(json!({"amount": -1})), &empty_headers())
            .await
            .unwrap(),
        InterceptResult::Reject(_)
    ));
    // deposit: positive passes
    assert!(matches!(
        facet
            .before_method("deposit", &args(json!({"amount": 50})), &empty_headers())
            .await
            .unwrap(),
        InterceptResult::Continue
    ));
    // withdraw: over max fails
    assert!(matches!(
        facet
            .before_method(
                "withdraw",
                &args(json!({"amount": 99999})),
                &empty_headers()
            )
            .await
            .unwrap(),
        InterceptResult::Reject(_)
    ));
    // withdraw: valid passes
    assert!(matches!(
        facet
            .before_method("withdraw", &args(json!({"amount": 500})), &empty_headers())
            .await
            .unwrap(),
        InterceptResult::Continue
    ));
}

#[tokio::test]
async fn factory_creates_facet_with_default_priority() {
    let factory = SchemaValidationFacetFactory;
    let facet = factory
        .create(json!({
            "validation_mode": "strict",
            "method_schemas": { "web_search": r#"{"type":"object","required":["query"]}"# }
        }))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "schema_validation");
    assert_eq!(
        facet.get_priority(),
        SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY
    );

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "schema_validation");
    assert_eq!(metadata.priority, SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY);
}

#[tokio::test]
async fn factory_honours_config_priority() {
    let facet = SchemaValidationFacetFactory
        .create(json!({ "priority": 97 }))
        .await
        .unwrap();
    assert_eq!(facet.get_priority(), 97);
}

#[tokio::test]
async fn factory_rejects_invalid_schema() {
    let result = SchemaValidationFacetFactory
        .create(json!({ "method_schemas": { "m": "not-valid-json{{" } }))
        .await;
    assert!(matches!(result, Err(FacetError::InvalidConfig(_))));
}
