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

//! Unit tests of the DynamoDB storage.

use super::*;

fn ctx(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
}

#[test]
fn keys_of_distinct_scopes_never_share_a_prefix() {
    let key = DynamoDBWorkflowStorage::composite_key(&ctx("a", "b"), "exec").unwrap();
    assert_eq!(key, "a#b#exec");
    let tenant_namespace = DynamoDBWorkflowStorage::tenant_namespace_key(&ctx("a", "b"));
    assert_eq!(tenant_namespace.unwrap(), "a#b");
}

#[test]
fn scopes_with_the_delimiter_or_empty_parts_are_refused() {
    for scope in [
        ctx("a", "b#c"),
        ctx("a#b", "c"),
        ctx("#", "c"),
        ctx("", "ns"),
        ctx("tenant", ""),
        RequestContext::system_admin(),
    ] {
        assert!(matches!(
            DynamoDBWorkflowStorage::composite_key(&scope, "exec"),
            Err(WorkflowError::PermissionDenied)
        ));
        assert!(matches!(
            DynamoDBWorkflowStorage::tenant_namespace_key(&scope),
            Err(WorkflowError::PermissionDenied)
        ));
    }
}

#[test]
fn step_ids_carry_the_execution_they_belong_to() {
    assert_eq!(
        DynamoDBWorkflowStorage::execution_id_of_step("01EXEC:01STEP"),
        Some("01EXEC")
    );
    assert_eq!(
        DynamoDBWorkflowStorage::execution_id_of_step("no-separator"),
        None
    );
    assert_eq!(
        DynamoDBWorkflowStorage::execution_id_of_step(":01STEP"),
        None
    );
}

#[test]
fn signal_names_are_escaped_in_sort_keys() {
    let plain = DynamoDBWorkflowStorage::signal_sk_prefix("approval");
    assert_eq!(plain, "SIGNAL#approval#");
    let with_delimiter = DynamoDBWorkflowStorage::signal_sk_prefix("a#b");
    assert_eq!(with_delimiter, "SIGNAL#a%23b#");
    // The prefix of "a" is not a prefix of the keys of "a#b"
    let a_prefix = DynamoDBWorkflowStorage::signal_sk_prefix("a");
    assert!(!format!("{with_delimiter}1700000000#id").starts_with(&a_prefix));
    // Escaping keeps "a%23b" and "a#b" apart
    let literal_percent = DynamoDBWorkflowStorage::signal_sk_prefix("a%23b");
    assert_ne!(literal_percent, with_delimiter);
}

#[test]
fn items_without_a_heartbeat_have_none_and_with_one_expose_it() {
    let mut item: HashMap<String, AttributeValue> = [
        ("execution_id", "e1"),
        ("definition_id", "wf"),
        ("definition_version", "1.0"),
        ("status", "RUNNING"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), AttributeValue::S(v.to_string())))
    .collect();
    let without = DynamoDBWorkflowStorage::item_to_execution(&item).unwrap();
    assert!(without.last_heartbeat.is_none());

    item.insert(
        "last_heartbeat".to_string(),
        AttributeValue::N("1700000000".to_string()),
    );
    let with = DynamoDBWorkflowStorage::item_to_execution(&item).unwrap();
    assert_eq!(with.last_heartbeat.unwrap().seconds, 1_700_000_000);
}

#[test]
fn status_updates_set_the_timestamps_their_status_implies() {
    let expression =
        |status: &ExecutionStatus| DynamoDBWorkflowStorage::status_update_expression(status, false);
    let pending = expression(&ExecutionStatus::ExecutionStatusPending);
    assert!(!pending.contains("completed_at") && !pending.contains("last_heartbeat"));
    let running = expression(&ExecutionStatus::ExecutionStatusRunning);
    assert!(
        running.contains("last_heartbeat = :now") && running.contains("if_not_exists(started_at")
    );
    for finished in [
        ExecutionStatus::ExecutionStatusCompleted,
        ExecutionStatus::ExecutionStatusFailed,
        ExecutionStatus::ExecutionStatusCancelled,
        ExecutionStatus::ExecutionStatusTimedOut,
    ] {
        assert!(expression(&finished).contains("completed_at = :now"));
    }
    // The partition key of the status index is always rewritten with the status; its sort
    // key (the creation time) never is
    assert!(pending.contains("status_scope = :status_scope"));
    assert!(!pending.contains("created_key"));
    // The node index holds in-flight executions only: a final status removes the owner key
    assert!(!pending.contains("node_owner") && !running.contains("node_owner"));
    assert!(expression(&ExecutionStatus::ExecutionStatusCompleted).contains("node_owner"));
}

#[test]
fn an_exhaustion_stores_its_reason_leaves_both_indexes_and_clears_the_owner() {
    let failed = ExecutionStatus::ExecutionStatusFailed;
    let with_reason = DynamoDBWorkflowStorage::status_update_expression(&failed, true);
    // `error` is a reserved word: it is only ever written through the `#error` name
    assert!(with_reason.contains(", #error = :error"), "{with_reason}");
    assert!(!with_reason.contains(", error"), "{with_reason}");
    assert!(
        with_reason.ends_with(" REMOVE recovery_shard, node_owner, node_id"),
        "{with_reason}"
    );
    let without = DynamoDBWorkflowStorage::status_update_expression(&failed, false);
    assert!(
        !without.contains("error") && !without.contains("node_id"),
        "{without}"
    );
}

#[test]
fn a_step_completion_names_the_reserved_word_error_only_when_it_has_one() {
    let (with, values) = DynamoDBWorkflowStorage::step_completion(
        StepStatus::StepStatusFailed,
        None,
        Some("boom".into()),
    )
    .unwrap();
    assert!(with.ends_with(", #error = :error"), "{with}");
    assert!(values.contains_key(":error"));
    let (without, values) =
        DynamoDBWorkflowStorage::step_completion(StepStatus::StepStatusFailed, None, None).unwrap();
    assert!(!without.contains("error"), "{without}");
    assert!(!values.contains_key(":error"));
}

#[test]
fn the_claim_condition_checks_staleness_the_backoff_and_the_expected_count() {
    for part in [
        "last_heartbeat < :cutoff",
        "attribute_not_exists(not_before) OR not_before <= :now",
        "resume_attempts = :expected",
        "#status IN (:running, :pending)",
    ] {
        assert!(CLAIM_CONDITION.contains(part), "{part}");
    }
    // The resume update counts the attempt and sets the backoff in the same write
    assert!(CLAIM_UPDATE.contains("resume_attempts = :next_attempts"));
    assert!(CLAIM_UPDATE.contains("not_before = :not_before"));
    // The recovery index carries `not_before` for the scan's filter
    assert_eq!(RECOVERY_INDEX_SPEC.included, ["not_before"]);
}

#[test]
fn index_keys_sort_by_creation_time_then_id_and_round_trip() {
    // Padding makes byte order numeric order
    assert!(created_key(9, "z") < created_key(10, "a"));
    assert!(created_key(10, "a") < created_key(10, "b"));
    assert_eq!(
        created_key_parts(&created_key(1_700_000_000, "01E")),
        Some((1_700_000_000, "01E"))
    );
    for bad in ["", "x#id", "-1#id", "12", "-000000000000000001#id"] {
        assert_eq!(created_key_parts(bad), None, "{bad}");
    }
    let scope = ctx("t", "ns");
    let running = ExecutionStatus::ExecutionStatusRunning;
    assert_eq!(
        DynamoDBWorkflowStorage::status_scope(&scope, &running).unwrap(),
        "t#ns#RUNNING"
    );
    assert_eq!(
        DynamoDBWorkflowStorage::node_owner(&scope, "n#1").unwrap(),
        "t#ns#n#1"
    );
    assert!(matches!(
        DynamoDBWorkflowStorage::node_owner(&ctx("", "ns"), "n"),
        Err(WorkflowError::PermissionDenied)
    ));
}

fn stale_token(groups: &[[&str; STALE_CURSOR_FIELDS]]) -> Vec<u8> {
    let fields: Vec<&str> = groups.iter().flatten().copied().collect();
    encode_key(&fields)
}

fn in_flight() -> Vec<ExecutionStatus> {
    vec![
        ExecutionStatus::ExecutionStatusPending,
        ExecutionStatus::ExecutionStatusRunning,
    ]
}

#[test]
fn stale_cursors_round_trip_and_must_fit_the_query() {
    let id = "01EXEC0001";
    let shard =
        DynamoDBWorkflowStorage::recovery_shard(&ExecutionStatus::ExecutionStatusRunning, id)
            .unwrap();
    let token = stale_token(&[
        [shard.as_str(), "1700", "t", "ns", id],
        ["PENDING#3", "", "", "", ""],
    ]);
    let cursors =
        DynamoDBWorkflowStorage::stale_cursors(&token, Some(("t", "ns")), &in_flight()).unwrap();
    assert_eq!(cursors.len(), 2);
    assert_eq!(cursors[0].after.as_ref().unwrap().heartbeat, 1700);
    assert_eq!(cursors[1].after, None);
    assert_eq!(DynamoDBWorkflowStorage::stale_token_key(&cursors), token);

    let malformed = |token: Vec<u8>, scope: Option<(&str, &str)>, wanted: &[ExecutionStatus]| {
        let error = DynamoDBWorkflowStorage::stale_cursors(&token, scope, wanted).unwrap_err();
        assert!(
            matches!(&error, WorkflowError::InvalidDefinition(m) if m.contains("malformed")),
            "{error:?}"
        );
    };
    // a shard of a status that is not wanted, or that does not exist
    malformed(
        stale_token(&[["COMPLETED#1", "", "", "", ""]]),
        None,
        &in_flight(),
    );
    malformed(
        stale_token(&[["RUNNING#99", "", "", "", ""]]),
        None,
        &in_flight(),
    );
    malformed(
        stale_token(&[["PENDING#1", "", "", "", ""]]),
        None,
        &[ExecutionStatus::ExecutionStatusRunning],
    );
    // the same shard twice
    malformed(
        stale_token(&[["PENDING#1", "", "", "", ""], ["PENDING#1", "", "", "", ""]]),
        None,
        &in_flight(),
    );
    // a heartbeat that is no number, a key that hashes to another shard, an unusable scope
    malformed(
        stale_token(&[[shard.as_str(), "x", "t", "ns", id]]),
        None,
        &in_flight(),
    );
    let other_shard = if shard == "RUNNING#0" {
        "RUNNING#1"
    } else {
        "RUNNING#0"
    };
    malformed(
        stale_token(&[[other_shard, "5", "t", "ns", id]]),
        None,
        &in_flight(),
    );
    malformed(
        stale_token(&[[shard.as_str(), "5", "t#x", "ns", id]]),
        None,
        &in_flight(),
    );
    malformed(
        stale_token(&[[shard.as_str(), "5", "", "ns", id]]),
        None,
        &in_flight(),
    );
    // a field count that is no multiple of the cursor size
    malformed(encode_key(&["RUNNING#1", "5"]), None, &in_flight());
    // another tenant with only_scope is the shared scope error, not a malformed token
    let error = DynamoDBWorkflowStorage::stale_cursors(
        &stale_token(&[[shard.as_str(), "5", "other", "ns", id]]),
        Some(("t", "ns")),
        &in_flight(),
    )
    .unwrap_err();
    assert!(matches!(&error, WorkflowError::InvalidDefinition(m) if m.contains("another tenant")));
}

#[test]
fn next_cursors_follow_what_each_shard_gave_the_page() {
    let key = |heartbeat| StaleKey {
        heartbeat,
        tenant: "t".into(),
        namespace: "ns".into(),
        execution_id: format!("e{heartbeat}"),
    };
    let cursor = |shard: &str, after: Option<StaleKey>| StaleCursor {
        shard: shard.into(),
        after,
    };
    let outcome = |last_emitted: Option<StaleKey>, left, horizon: Option<StaleKey>| StreamOutcome {
        last_emitted,
        left,
        horizon,
    };
    let cursors = [
        cursor("a", None),
        cursor("b", Some(key(1))),
        cursor("c", Some(key(2))),
        cursor("d", None),
        cursor("e", None),
    ];
    let streams = [
        outcome(Some(key(5)), 2, None), // took some, more left: after the last taken
        outcome(None, 3, None),         // took none, items left: unchanged
        outcome(None, 0, Some(key(9))), // cut short, nothing to give: where the read reached
        outcome(Some(key(7)), 0, None), // took the last it had: finished
        outcome(Some(key(8)), 0, Some(key(9))), // took all but was cut short: after the last taken
    ];
    let next = next_stale_cursors(&cursors, &streams);
    let summary: Vec<(&str, Option<i64>)> = next
        .iter()
        .map(|c| (c.shard.as_str(), c.after.as_ref().map(|k| k.heartbeat)))
        .collect();
    assert_eq!(
        summary,
        [
            ("a", Some(5)),
            ("b", Some(1)),
            ("c", Some(9)),
            ("e", Some(8))
        ]
    );
}

#[test]
fn stale_keys_order_like_the_sql_scan_and_rebuild_the_table_key() {
    let key = |heartbeat, tenant: &str, id: &str| StaleKey {
        heartbeat,
        tenant: tenant.to_string(),
        namespace: "ns".to_string(),
        execution_id: id.to_string(),
    };
    assert!(key(1, "z", "z") < key(2, "a", "a"));
    assert!(key(2, "a", "z") < key(2, "b", "a"));
    assert!(key(2, "a", "a") < key(2, "a", "b"));
    let item: Item = [
        ("last_heartbeat", AttributeValue::N("7".into())),
        ("pk", AttributeValue::S("t#ns#01E".into())),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect();
    let parsed = StaleKey::from_item(&item).unwrap();
    assert_eq!(parsed, key(7, "t", "01E"));
    assert_eq!(parsed.pk(), "t#ns#01E");
    assert_eq!(StaleKey::from_item(&Item::new()), None);
}

#[test]
fn only_in_flight_statuses_are_in_the_recovery_index() {
    let expression =
        |status: &ExecutionStatus| DynamoDBWorkflowStorage::status_update_expression(status, false);
    for in_flight in [
        ExecutionStatus::ExecutionStatusPending,
        ExecutionStatus::ExecutionStatusRunning,
    ] {
        let set = expression(&in_flight);
        assert!(set.contains("recovery_shard = :recovery_shard"), "{set}");
        assert!(!set.contains("REMOVE"), "{set}");
        let shard = DynamoDBWorkflowStorage::recovery_shard(&in_flight, "01EXEC").unwrap();
        assert!(shard.starts_with(in_flight.as_sql_str()), "{shard}");
    }
    // Every other status, whichever way an execution ends, leaves the index
    for other in [
        ExecutionStatus::ExecutionStatusCompleted,
        ExecutionStatus::ExecutionStatusFailed,
        ExecutionStatus::ExecutionStatusCancelled,
        ExecutionStatus::ExecutionStatusTimedOut,
        ExecutionStatus::ExecutionStatusUnspecified,
    ] {
        let removed = expression(&other);
        // A final status also takes the execution out of the node index (sparse, in-flight
        // executions of a node only); the unspecified status is not final and keeps its owner
        let expected = if is_final(&other) {
            " REMOVE recovery_shard, node_owner"
        } else {
            " REMOVE recovery_shard"
        };
        assert!(removed.ends_with(expected), "{removed}");
        assert!(!removed.contains(":recovery_shard"), "{removed}");
        assert_eq!(
            DynamoDBWorkflowStorage::recovery_shard(&other, "01EXEC"),
            None
        );
    }
}

#[test]
fn recovery_shards_are_stable_bounded_and_spread() {
    let ids: Vec<String> = (0..200).map(|n| format!("01EXEC{n:04}")).collect();
    let running = ExecutionStatus::ExecutionStatusRunning;
    let shards: std::collections::HashSet<String> = ids
        .iter()
        .map(|id| DynamoDBWorkflowStorage::recovery_shard(&running, id).unwrap())
        .collect();
    // Spread over every shard, none outside 0..RECOVERY_SHARDS
    let expected: std::collections::HashSet<String> = (0..RECOVERY_SHARDS)
        .map(|shard| DynamoDBWorkflowStorage::recovery_shard_key(&running, shard))
        .collect();
    assert_eq!(shards, expected);
    // The same id always lands in the same shard, on every node
    assert_eq!(
        DynamoDBWorkflowStorage::recovery_shard(&running, &ids[7]),
        DynamoDBWorkflowStorage::recovery_shard(&running, &ids[7])
    );
}

#[test]
fn a_new_execution_item_is_indexed_for_recovery_and_keeps_its_labels() {
    let labels = HashMap::from([("team".to_string(), "genomics".to_string())]);
    let item = DynamoDBWorkflowStorage::execution_item(
        &ctx("t", "ns"),
        "01EXEC",
        ("wf", "1.0"),
        "{}".to_string(),
        Some("node-1"),
        &labels,
        1_700_000_000,
    )
    .unwrap();
    assert_eq!(
        item["recovery_shard"].as_s().unwrap(),
        &DynamoDBWorkflowStorage::recovery_shard(
            &ExecutionStatus::ExecutionStatusPending,
            "01EXEC"
        )
        .unwrap()
    );
    assert_eq!(item["last_heartbeat"].as_n().unwrap(), "1700000000");
    // The status and node indexes: partitions by status and owner, one immutable sort key
    assert_eq!(
        item["created_key"].as_s().unwrap(),
        "00000000001700000000#01EXEC"
    );
    assert_eq!(item["status_scope"].as_s().unwrap(), "t#ns#PENDING");
    assert_eq!(item["node_owner"].as_s().unwrap(), "t#ns#node-1");
    assert!(!item.contains_key("node_heartbeat") && !item.contains_key("status_created"));
    let execution = DynamoDBWorkflowStorage::item_to_execution(&item).unwrap();
    assert_eq!(execution.labels, labels);

    let unlabelled = DynamoDBWorkflowStorage::execution_item(
        &ctx("t", "ns"),
        "01EXEC",
        ("wf", "1.0"),
        "{}".to_string(),
        None,
        &HashMap::new(),
        1_700_000_000,
    )
    .unwrap();
    assert!(!unlabelled.contains_key("labels"));
    assert!(DynamoDBWorkflowStorage::item_to_execution(&unlabelled)
        .unwrap()
        .labels
        .is_empty());
}

#[test]
fn definition_keys_identify_one_version_of_one_definition_in_one_scope() {
    let scope = ctx("t", "ns");
    let (pk, sk) = DynamoDBWorkflowStorage::definition_key(&scope, "wf", "1.0").unwrap();
    assert_eq!((pk.as_str(), sk.as_str()), ("t#ns#wf", "DEF#1.0"));
    // All versions of "wf" share one partition that no other definition has
    let partition = DynamoDBWorkflowStorage::definition_partition(&scope, "wf").unwrap();
    assert_eq!(partition, pk);
    let (other_pk, _) = DynamoDBWorkflowStorage::definition_key(&scope, "wf2", "1.0").unwrap();
    assert_ne!(other_pk, partition);
    let (_, other_sk) = DynamoDBWorkflowStorage::definition_key(&scope, "wf", "2.0").unwrap();
    assert!(other_sk.starts_with(DEFINITION_SORT_PREFIX));
    assert_ne!(other_sk, sk);
}

#[test]
fn definition_ids_and_versions_that_could_collide_are_refused() {
    let scope = ctx("t", "ns");
    // Without the check, id "a" version "b#c" and id "a#b" version "c" could share a key
    for (id, version) in [("a#b", "1"), ("a", "b#c"), ("", "1"), ("a", ""), ("#", "#")] {
        assert!(
            matches!(
                DynamoDBWorkflowStorage::definition_key(&scope, id, version),
                Err(WorkflowError::InvalidDefinition(_))
            ),
            "{id:?} {version:?}"
        );
    }
    for id in ["a#b", ""] {
        assert!(matches!(
            DynamoDBWorkflowStorage::definition_partition(&scope, id),
            Err(WorkflowError::InvalidDefinition(_))
        ));
    }
    // The scope is checked first, so a bad scope is reported as such
    assert!(matches!(
        DynamoDBWorkflowStorage::definition_key(&ctx("", "ns"), "a#b", "1"),
        Err(WorkflowError::PermissionDenied)
    ));
}

#[test]
fn definition_references_are_keyed_by_scope_id_and_version() {
    let reference = |tenant: &str, id: &str, version: &str| {
        DynamoDBWorkflowStorage::definition_reference_key(&ctx(tenant, "ns"), id, version)
    };
    assert_eq!(reference("t", "wf", "1.0").unwrap(), "t#ns#wf#1.0");
    // Another tenant, id or version never shares the partition
    for other in [
        reference("u", "wf", "1.0"),
        reference("t", "wf2", "1.0"),
        reference("t", "wf", "2.0"),
    ] {
        assert_ne!(other.unwrap(), "t#ns#wf#1.0");
    }
    // A delimiter or an empty part could make two references the same string
    for (id, version) in [("a#b", "1"), ("a", "b#c"), ("", "1"), ("a", "")] {
        assert!(
            matches!(
                reference("t", id, version),
                Err(WorkflowError::InvalidDefinition(_))
            ),
            "{id:?} {version:?}"
        );
    }
    assert!(matches!(
        reference("", "wf", "1.0"),
        Err(WorkflowError::PermissionDenied)
    ));
}

#[test]
fn a_new_execution_item_names_the_definition_version_it_runs() {
    let new_item = |tenant: &str, version: &str| {
        DynamoDBWorkflowStorage::execution_item(
            &ctx(tenant, "ns"),
            "01EXEC",
            ("wf", version),
            "{}".to_string(),
            None,
            &HashMap::new(),
            1_700_000_000,
        )
    };
    assert_eq!(
        new_item("t", "1.0").unwrap()["definition_ref"]
            .as_s()
            .unwrap(),
        "t#ns#wf#1.0"
    );
    assert_ne!(
        new_item("u", "1.0").unwrap()["definition_ref"],
        new_item("t", "1.0").unwrap()["definition_ref"]
    );
    assert!(matches!(
        new_item("t", "1#0"),
        Err(WorkflowError::InvalidDefinition(_))
    ));
}

fn item(pairs: &[(&str, AttributeValue)]) -> HashMap<String, AttributeValue> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

fn s(text: &str) -> AttributeValue {
    AttributeValue::S(text.to_string())
}

fn n(number: &str) -> AttributeValue {
    AttributeValue::N(number.to_string())
}

#[test]
fn attributes_of_the_wrong_type_fail_to_convert_instead_of_defaulting() {
    let base = [
        ("execution_id", s("e1")),
        ("definition_id", s("wf")),
        ("definition_version", s("1.0")),
        ("status", s("RUNNING")),
    ];
    let with = |extra: (&str, AttributeValue)| {
        let mut pairs = base.to_vec();
        pairs.push(extra);
        item(&pairs)
    };
    for bad in [
        ("last_heartbeat", s("yesterday")),
        ("last_heartbeat", n("not-a-number")),
        ("node_id", n("7")),
        ("error", n("7")),
        ("input_json", n("7")),
        ("labels", s("not a map")),
        (
            "labels",
            AttributeValue::M(HashMap::from([("k".to_string(), n("1"))])),
        ),
    ] {
        let converted = DynamoDBWorkflowStorage::item_to_execution(&with(bad.clone()));
        assert!(
            matches!(converted, Err(WorkflowError::Serialization(_))),
            "{}: {converted:?}",
            bad.0
        );
    }

    let step = |extra: (&str, AttributeValue)| {
        item(&[
            ("step_execution_id", s("e1:s1")),
            ("execution_id", s("e1")),
            ("step_id", s("step")),
            ("status", s("RUNNING")),
            extra,
        ])
    };
    let converted = DynamoDBWorkflowStorage::item_to_step_execution(&step(("attempt", s("two"))));
    assert!(
        matches!(converted, Err(WorkflowError::Serialization(_))),
        "{converted:?}"
    );
    let converted = DynamoDBWorkflowStorage::item_to_step_execution(&step(("attempt", n("-1"))));
    assert!(
        matches!(converted, Err(WorkflowError::Serialization(_))),
        "{converted:?}"
    );
    let converted = DynamoDBWorkflowStorage::item_to_step_execution(&step(("attempt", n("3"))));
    assert_eq!(converted.unwrap().attempt, 3);
}

#[test]
fn stale_entries_need_a_complete_scope_and_a_heartbeat() {
    let complete = item(&[
        ("execution_id", s("e1")),
        ("definition_id", s("wf")),
        ("definition_version", s("1.0")),
        ("status", s("RUNNING")),
        ("tenant_id", s("t")),
        ("namespace", s("ns")),
        ("last_heartbeat", n("1700000000")),
    ]);
    let (seen, scope, execution) = DynamoDBWorkflowStorage::stale_entry(&complete).unwrap();
    assert_eq!(
        (seen, scope.tenant_id(), scope.namespace()),
        (1_700_000_000, "t", "ns")
    );
    assert_eq!(execution.execution_id, "e1");

    for missing in ["tenant_id", "namespace"] {
        let mut incomplete = complete.clone();
        incomplete.remove(missing);
        assert!(
            matches!(
                DynamoDBWorkflowStorage::stale_entry(&incomplete),
                Err(WorkflowError::PermissionDenied)
            ),
            "{missing}"
        );
    }
    let mut no_heartbeat = complete.clone();
    no_heartbeat.remove("last_heartbeat");
    // Neither a heartbeat nor an update time: nothing to measure staleness by
    assert!(matches!(
        DynamoDBWorkflowStorage::stale_entry(&no_heartbeat),
        Err(WorkflowError::Serialization(_))
    ));
    // Without a heartbeat the last update is when it was last seen, like the SQL backend
    no_heartbeat.insert("updated_at".to_string(), n("1700000100"));
    let (seen, _, _) = DynamoDBWorkflowStorage::stale_entry(&no_heartbeat).unwrap();
    assert_eq!(seen, 1_700_000_100);
}

#[test]
fn a_definition_item_without_its_payload_fails_to_convert() {
    let converted = DynamoDBWorkflowStorage::item_to_definition(&item(&[("pk", s("t#ns#wf"))]));
    assert!(
        matches!(converted, Err(WorkflowError::Serialization(_))),
        "{converted:?}"
    );
    let corrupt = item(&[("definition_json", s("%%%not base64%%%"))]);
    assert!(matches!(
        DynamoDBWorkflowStorage::item_to_definition(&corrupt),
        Err(WorkflowError::Serialization(_))
    ));
}

#[test]
fn an_item_with_an_inexact_stored_integer_fails_to_convert() {
    let item: HashMap<String, AttributeValue> = [
        ("execution_id", "e1"),
        ("definition_id", "wf"),
        ("definition_version", "1.0"),
        ("status", "RUNNING"),
        ("input_json", r#"{"n": 9223372036854775807}"#),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), AttributeValue::S(v.to_string())))
    .collect();
    assert!(matches!(
        DynamoDBWorkflowStorage::item_to_execution(&item),
        Err(WorkflowError::Serialization(_))
    ));
}

/// The description of an index as DynamoDB reports it.
fn described(
    name: &str,
    keys: &[(&str, KeyType)],
    projection: ProjectionType,
) -> GlobalSecondaryIndexDescription {
    described_including(name, keys, projection, &[])
}

/// Like [`described`], with the non-key attributes of an `Include` projection.
fn described_including(
    name: &str,
    keys: &[(&str, KeyType)],
    projection: ProjectionType,
    included: &[&str],
) -> GlobalSecondaryIndexDescription {
    let mut index = GlobalSecondaryIndexDescription::builder().index_name(name);
    for (attribute, key_type) in keys {
        index = index.key_schema(
            KeySchemaElement::builder()
                .attribute_name(*attribute)
                .key_type(key_type.clone())
                .build()
                .unwrap(),
        );
    }
    let projection = Projection::builder()
        .projection_type(projection)
        .set_non_key_attributes(
            (!included.is_empty()).then(|| included.iter().map(|name| name.to_string()).collect()),
        )
        .build();
    index.projection(projection).build()
}

fn recovery_description(
    projection: ProjectionType,
    included: &[&str],
) -> GlobalSecondaryIndexDescription {
    described_including(
        RECOVERY_INDEX,
        &[
            ("recovery_shard", KeyType::Hash),
            ("last_heartbeat", KeyType::Range),
        ],
        projection,
        included,
    )
}

#[test]
fn an_existing_table_must_have_every_index_with_its_keys_and_projection() {
    let check = |existing: &[GlobalSecondaryIndexDescription]| {
        DynamoDBWorkflowStorage::check_indexes("t-executions", existing, &[RECOVERY_INDEX_SPEC])
    };
    check(&[recovery_description(
        ProjectionType::Include,
        &["not_before"],
    )])
    .unwrap();
    // The keys-only index of an earlier build lacks `not_before`, and so does an index that
    // includes another attribute
    for wrong in [
        recovery_description(ProjectionType::KeysOnly, &[]),
        recovery_description(ProjectionType::Include, &["status"]),
    ] {
        assert!(matches!(check(&[wrong]), Err(WorkflowError::Storage(_))));
    }

    let missing = check(&[]).unwrap_err();
    assert!(
        matches!(&missing, WorkflowError::Storage(m) if m.contains(RECOVERY_INDEX)),
        "{missing:?}"
    );
    // The index of an earlier build (keyed by status, projecting everything) is not accepted
    let old = described(
        RECOVERY_INDEX,
        &[
            ("status", KeyType::Hash),
            ("last_heartbeat", KeyType::Range),
        ],
        ProjectionType::All,
    );
    assert!(matches!(check(&[old]), Err(WorkflowError::Storage(_))));
    let wrong_projection = recovery_description(ProjectionType::All, &[]);
    assert!(matches!(
        check(&[wrong_projection]),
        Err(WorkflowError::Storage(_))
    ));
    let no_sort_key = described(
        RECOVERY_INDEX,
        &[("recovery_shard", KeyType::Hash)],
        ProjectionType::Include,
    );
    assert!(matches!(
        check(&[no_sort_key]),
        Err(WorkflowError::Storage(_))
    ));
}

#[test]
fn the_definition_index_must_be_keyed_by_reference_and_project_keys_only() {
    let check = |existing: &[GlobalSecondaryIndexDescription]| {
        DynamoDBWorkflowStorage::check_indexes("t-executions", existing, &[DEFINITION_INDEX_SPEC])
    };
    let description =
        |keys: &[(&str, KeyType)], projection| described(DEFINITION_INDEX, keys, projection);
    let expected_keys = [("definition_ref", KeyType::Hash), ("pk", KeyType::Range)];
    check(&[description(&expected_keys, ProjectionType::KeysOnly)]).unwrap();

    // A table created before the index existed
    let missing = check(&[]).unwrap_err();
    assert!(
        matches!(&missing, WorkflowError::Storage(m) if m.contains(DEFINITION_INDEX)),
        "{missing:?}"
    );
    let wrong_projection = description(&expected_keys, ProjectionType::All);
    assert!(matches!(
        check(&[wrong_projection]),
        Err(WorkflowError::Storage(_))
    ));
    let wrong_sort_key = description(
        &[("definition_ref", KeyType::Hash), ("sk", KeyType::Range)],
        ProjectionType::KeysOnly,
    );
    assert!(matches!(
        check(&[wrong_sort_key]),
        Err(WorkflowError::Storage(_))
    ));
    let no_sort_key = description(
        &[("definition_ref", KeyType::Hash)],
        ProjectionType::KeysOnly,
    );
    assert!(matches!(
        check(&[no_sort_key]),
        Err(WorkflowError::Storage(_))
    ));
}

#[tokio::test]
async fn bounded_runs_never_exceed_the_limit_and_return_every_result() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let (running, highest) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let jobs: Vec<_> = (0..20)
        .map(|n| {
            let (running, highest) = (running.clone(), highest.clone());
            async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                highest.fetch_max(now, Ordering::SeqCst);
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                running.fetch_sub(1, Ordering::SeqCst);
                Ok::<_, WorkflowError>(n)
            }
        })
        .collect();

    let mut results = run_bounded(jobs, 4).await.unwrap();
    results.sort_unstable();
    assert_eq!(results, (0..20).collect::<Vec<_>>());
    assert!(highest.load(Ordering::SeqCst) <= 4);
}

#[tokio::test]
async fn a_failing_job_fails_the_bounded_run() {
    let jobs: Vec<_> = (0..5)
        .map(|n| async move {
            if n == 3 {
                Err(WorkflowError::Storage("boom".to_string()))
            } else {
                Ok(n)
            }
        })
        .collect();
    assert!(matches!(
        run_bounded(jobs, 2).await,
        Err(WorkflowError::Storage(_))
    ));
}
