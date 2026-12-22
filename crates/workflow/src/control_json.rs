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

//! Proto3 JSON of the workflow control messages
//!
//! The [`WorkflowControlActor`](crate::WorkflowControlActor) is asked with JSON payloads (what
//! actors and WASM guests send). This module is the one definition of how
//! `WorkflowControlRequest` and `WorkflowControlReply` map to and from that JSON.
//!
//! Decision: a small hand-written codec in the workflow crate, so the JSON is exactly the
//! proto3 JSON mapping (lowerCamelCase field names, a oneof member as the only key
//! `{"start": {...}}`, enums as their proto names, default values omitted, `google.protobuf.Value`
//! as plain JSON). Rejected: serde derives on the generated types (serde's own shape, not proto3
//! JSON, and `prost_types::Value` has no serde) and `pbjson` (new build pipeline and
//! dependencies for eleven messages).
//!
//! The parsers follow the proto3 JSON rules for input: a field is accepted by its lowerCamelCase
//! or original name, an unknown field is refused, an enum is a name or a number. Every failure is
//! a `WorkflowError::Serialization` that names the problem.
//!
//! ```
//! use plexspaces_workflow::control_json::request_from_json;
//! use serde_json::json;
//!
//! let request = request_from_json(&json!({"query": {"executionId": "01H"}})).unwrap();
//! assert!(request.request.is_some());
//! ```

use plexspaces_proto::workflow::v1::workflow_control_reply::Reply;
use plexspaces_proto::workflow::v1::workflow_control_request::Request;
use plexspaces_proto::workflow::v1::{
    WorkflowControlCancel, WorkflowControlDone, WorkflowControlFailure, WorkflowControlQuery,
    WorkflowControlReply, WorkflowControlRequest, WorkflowControlResume, WorkflowControlSignal,
    WorkflowControlStart, WorkflowControlStarted, WorkflowControlStatus,
};
use serde_json::{json, Map, Value};

use crate::types::{json_value_to_prost_value, ExecutionStatus, WorkflowError, WorkflowErrorProto};
use plexspaces_proto::json_value::prost_value_to_json;

/// A field as `(lowerCamelCase name, original proto name)`; the parsers accept both.
type Field = (&'static str, &'static str);

const START: Field = ("start", "start");
const QUERY: Field = ("query", "query");
const CANCEL: Field = ("cancel", "cancel");
const SIGNAL: Field = ("signal", "signal");
const RESUME: Field = ("resume", "resume");
const DEFINITION_ID: Field = ("definitionId", "definition_id");
const DEFINITION_VERSION: Field = ("definitionVersion", "definition_version");
const INPUT: Field = ("input", "input");
const EXECUTION_ID: Field = ("executionId", "execution_id");
const SIGNAL_NAME: Field = ("signalName", "signal_name");
const PAYLOAD: Field = ("payload", "payload");
const STARTED: Field = ("started", "started");
const STATUS: Field = ("status", "status");
const OUTPUT: Field = ("output", "output");
const CANCELLED: Field = ("cancelled", "cancelled");
const SIGNAL_SENT: Field = ("signalSent", "signal_sent");
const RESUMED: Field = ("resumed", "resumed");
const FAILURE: Field = ("failure", "failure");
const CODE: Field = ("code", "code");
const MESSAGE: Field = ("message", "message");

/// Longest id and name the proto declares (`max_len` of the request fields).
const MAX_DEFINITION_FIELD: usize = 255;
const MAX_EXECUTION_ID: usize = 40;

fn malformed(detail: impl std::fmt::Display) -> WorkflowError {
    WorkflowError::Serialization(format!("Malformed workflow control JSON: {detail}"))
}

/// `value` as an object whose keys are all among `allowed`.
fn object<'a>(
    value: &'a Value,
    what: &str,
    allowed: &[Field],
) -> Result<&'a Map<String, Value>, WorkflowError> {
    let object = value
        .as_object()
        .ok_or_else(|| malformed(format!("{what} must be a JSON object")))?;
    for key in object.keys() {
        if !allowed
            .iter()
            .any(|(camel, original)| key == camel || key == original)
        {
            return Err(malformed(format!("unknown field '{key}' in {what}")));
        }
    }
    Ok(object)
}

/// The value of `field` by either of its names; both present is a conflict.
fn get<'a>(
    object: &'a Map<String, Value>,
    field: Field,
) -> Result<Option<&'a Value>, WorkflowError> {
    match (object.get(field.0), object.get(field.1)) {
        (Some(_), Some(_)) if field.0 != field.1 => {
            Err(malformed(format!("'{}' is given twice", field.0)))
        }
        (found, None) | (None, found) => Ok(found),
        (Some(found), Some(_)) => Ok(Some(found)),
    }
}

/// A required string of 1 to `max` bytes.
fn required_string(
    object: &Map<String, Value>,
    field: Field,
    max: usize,
) -> Result<String, WorkflowError> {
    let text = get(object, field)?
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| malformed(format!("'{}' must be a non-empty string", field.0)))?;
    if text.len() > max {
        return Err(malformed(format!(
            "'{}' is longer than {max} bytes",
            field.0
        )));
    }
    Ok(text.to_string())
}

/// An optional `google.protobuf.Value` field: absent stays `None`.
fn optional_value(
    object: &Map<String, Value>,
    field: Field,
) -> Result<Option<prost_types::Value>, WorkflowError> {
    get(object, field)?
        .map(json_value_to_prost_value)
        .transpose()
}

/// Parses a message payload as the proto3 JSON of a `WorkflowControlRequest`.
///
/// # Errors
/// `Serialization` when the payload is not JSON, else as [`request_from_json`].
pub fn request_from_slice(payload: &[u8]) -> Result<WorkflowControlRequest, WorkflowError> {
    let value = serde_json::from_slice::<Value>(payload).map_err(malformed)?;
    request_from_json(&value)
}

/// Parses the proto3 JSON of a `WorkflowControlRequest`.
///
/// # Errors
/// `Serialization` when `value` is not an object holding exactly one known operation with
/// valid fields.
pub fn request_from_json(value: &Value) -> Result<WorkflowControlRequest, WorkflowError> {
    let top = object(
        value,
        "the request",
        &[START, QUERY, CANCEL, SIGNAL, RESUME],
    )?;
    let mut members = top.iter();
    let (name, body) = match (members.next(), members.next()) {
        (Some(only), None) => only,
        (None, _) => return Err(malformed("the request names no operation")),
        _ => return Err(malformed("the request names more than one operation")),
    };
    let request = match name.as_str() {
        "start" => {
            let body = object(body, "start", &[DEFINITION_ID, DEFINITION_VERSION, INPUT])?;
            Request::Start(WorkflowControlStart {
                definition_id: required_string(body, DEFINITION_ID, MAX_DEFINITION_FIELD)?,
                definition_version: required_string(
                    body,
                    DEFINITION_VERSION,
                    MAX_DEFINITION_FIELD,
                )?,
                input: optional_value(body, INPUT)?,
            })
        }
        "query" => Request::Query(WorkflowControlQuery {
            execution_id: execution_id_of(body, "query")?,
        }),
        "cancel" => Request::Cancel(WorkflowControlCancel {
            execution_id: execution_id_of(body, "cancel")?,
        }),
        "resume" => Request::Resume(WorkflowControlResume {
            execution_id: execution_id_of(body, "resume")?,
        }),
        _ => {
            let body = object(body, "signal", &[EXECUTION_ID, SIGNAL_NAME, PAYLOAD])?;
            Request::Signal(WorkflowControlSignal {
                execution_id: required_string(body, EXECUTION_ID, MAX_EXECUTION_ID)?,
                signal_name: required_string(body, SIGNAL_NAME, MAX_DEFINITION_FIELD)?,
                payload: optional_value(body, PAYLOAD)?,
            })
        }
    };
    Ok(WorkflowControlRequest {
        request: Some(request),
    })
}

/// The `executionId` of a request body that carries nothing else.
fn execution_id_of(body: &Value, what: &str) -> Result<String, WorkflowError> {
    required_string(
        object(body, what, &[EXECUTION_ID])?,
        EXECUTION_ID,
        MAX_EXECUTION_ID,
    )
}

/// The proto3 JSON of a request, for Rust callers that build one (guests write the JSON by hand).
/// An unset `google.protobuf.Value` field is omitted.
pub fn request_to_json(request: &WorkflowControlRequest) -> Value {
    let mut body = Map::new();
    let name = match &request.request {
        None => return json!({}),
        Some(Request::Start(start)) => {
            body.insert(DEFINITION_ID.0.into(), json!(start.definition_id));
            body.insert(DEFINITION_VERSION.0.into(), json!(start.definition_version));
            put_value(&mut body, INPUT, &start.input);
            START
        }
        Some(Request::Query(query)) => {
            body.insert(EXECUTION_ID.0.into(), json!(query.execution_id));
            QUERY
        }
        Some(Request::Cancel(cancel)) => {
            body.insert(EXECUTION_ID.0.into(), json!(cancel.execution_id));
            CANCEL
        }
        Some(Request::Resume(resume)) => {
            body.insert(EXECUTION_ID.0.into(), json!(resume.execution_id));
            RESUME
        }
        Some(Request::Signal(signal)) => {
            body.insert(EXECUTION_ID.0.into(), json!(signal.execution_id));
            body.insert(SIGNAL_NAME.0.into(), json!(signal.signal_name));
            put_value(&mut body, PAYLOAD, &signal.payload);
            SIGNAL
        }
    };
    json!({ name.0: body })
}

fn put_value(body: &mut Map<String, Value>, field: Field, value: &Option<prost_types::Value>) {
    if let Some(value) = value {
        body.insert(field.0.into(), prost_value_to_json(value));
    }
}

/// The proto3 JSON of a reply: default values are omitted, so an acknowledgement is `{}`.
pub fn reply_to_json(reply: &WorkflowControlReply) -> Value {
    let mut body = Map::new();
    let name = match &reply.reply {
        None => return json!({}),
        Some(Reply::Started(started)) => {
            if !started.execution_id.is_empty() {
                body.insert(EXECUTION_ID.0.into(), json!(started.execution_id));
            }
            STARTED
        }
        Some(Reply::Status(status)) => {
            if status.status != 0 {
                body.insert(STATUS.0.into(), enum_json(status.status, status_name));
            }
            put_value(&mut body, OUTPUT, &status.output);
            STATUS
        }
        Some(Reply::Cancelled(_)) => CANCELLED,
        Some(Reply::SignalSent(_)) => SIGNAL_SENT,
        Some(Reply::Resumed(_)) => RESUMED,
        Some(Reply::Failure(failure)) => {
            if failure.code != 0 {
                body.insert(CODE.0.into(), enum_json(failure.code, code_name));
            }
            if !failure.message.is_empty() {
                body.insert(MESSAGE.0.into(), json!(failure.message));
            }
            FAILURE
        }
    };
    json!({ name.0: body })
}

/// An enum as its proto name; a number this build does not know stays a number.
fn enum_json(number: i32, name: fn(i32) -> Option<&'static str>) -> Value {
    name(number).map_or_else(|| json!(number), |name| json!(name))
}

fn status_name(number: i32) -> Option<&'static str> {
    ExecutionStatus::try_from(number)
        .ok()
        .map(|status| status.as_str_name())
}

fn code_name(number: i32) -> Option<&'static str> {
    WorkflowErrorProto::try_from(number)
        .ok()
        .map(|code| code.as_str_name())
}

/// An enum given as its proto name or its number.
fn enum_number(
    object: &Map<String, Value>,
    field: Field,
    by_name: fn(&str) -> Option<i32>,
) -> Result<i32, WorkflowError> {
    match get(object, field)? {
        None => Ok(0),
        Some(Value::String(name)) => by_name(name)
            .ok_or_else(|| malformed(format!("'{name}' is not a value of '{}'", field.0))),
        Some(Value::Number(number)) => number
            .as_i64()
            .and_then(|number| i32::try_from(number).ok())
            .ok_or_else(|| malformed(format!("'{}' is not an enum number", field.0))),
        Some(_) => Err(malformed(format!(
            "'{}' must be an enum name or number",
            field.0
        ))),
    }
}

/// Parses the proto3 JSON of a `WorkflowControlReply`, for Rust callers of the control actor.
///
/// # Errors
/// `Serialization` when `value` is not an object holding at most one known reply with valid
/// fields.
pub fn reply_from_json(value: &Value) -> Result<WorkflowControlReply, WorkflowError> {
    let top = object(
        value,
        "the reply",
        &[STARTED, STATUS, CANCELLED, SIGNAL_SENT, RESUMED, FAILURE],
    )?;
    let mut members = top.iter();
    let (name, body) = match (members.next(), members.next()) {
        (Some(only), None) => only,
        (None, _) => return Ok(WorkflowControlReply { reply: None }),
        _ => return Err(malformed("the reply names more than one outcome")),
    };
    let done = |name: &str| object(body, name, &[]).map(|_| WorkflowControlDone {});
    let reply = match name.as_str() {
        "started" => {
            let body = object(body, "started", &[EXECUTION_ID])?;
            let execution_id = get(body, EXECUTION_ID)?
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Reply::Started(WorkflowControlStarted { execution_id })
        }
        "status" => {
            let body = object(body, "status", &[STATUS, OUTPUT])?;
            let status = enum_number(body, STATUS, |name| {
                ExecutionStatus::from_str_name(name).map(|status| status as i32)
            })?;
            Reply::Status(WorkflowControlStatus {
                status,
                output: optional_value(body, OUTPUT)?,
            })
        }
        "cancelled" => Reply::Cancelled(done("cancelled")?),
        "signalSent" | "signal_sent" => Reply::SignalSent(done("signalSent")?),
        "resumed" => Reply::Resumed(done("resumed")?),
        _ => {
            let body = object(body, "failure", &[CODE, MESSAGE])?;
            let code = enum_number(body, CODE, |name| {
                WorkflowErrorProto::from_str_name(name).map(|code| code as i32)
            })?;
            let message = get(body, MESSAGE)?
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Reply::Failure(WorkflowControlFailure { code, message })
        }
    };
    Ok(WorkflowControlReply { reply: Some(reply) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(value: Value) -> String {
        match request_from_json(&value) {
            Err(WorkflowError::Serialization(message)) => message,
            other => panic!("expected a Serialization error, got {other:?}"),
        }
    }

    #[test]
    fn a_start_request_parses_from_camel_case_and_prints_the_same_json() {
        let json = json!({"start": {
            "definitionId": "order", "definitionVersion": "1.0", "input": {"n": 7}
        }});

        let request = request_from_json(&json).unwrap();

        let Some(Request::Start(start)) = &request.request else {
            panic!("{request:?}")
        };
        assert_eq!(start.definition_id, "order");
        assert_eq!(start.definition_version, "1.0");
        assert_eq!(
            prost_value_to_json(start.input.as_ref().unwrap()),
            json!({"n": 7})
        );
        assert_eq!(request_to_json(&request), json);
    }

    #[test]
    fn original_proto_field_names_are_accepted_as_proto3_json_requires() {
        let request = request_from_json(
            &json!({"signal": {"execution_id": "e1", "signal_name": "go", "payload": [1]}}),
        )
        .unwrap();

        assert_eq!(
            request_to_json(&request),
            json!({"signal": {"executionId": "e1", "signalName": "go", "payload": [1]}})
        );
    }

    #[test]
    fn every_request_kind_round_trips() {
        for json in [
            json!({"start": {"definitionId": "d", "definitionVersion": "1"}}),
            json!({"query": {"executionId": "e"}}),
            json!({"cancel": {"executionId": "e"}}),
            json!({"resume": {"executionId": "e"}}),
            json!({"signal": {"executionId": "e", "signalName": "s"}}),
        ] {
            assert_eq!(request_to_json(&request_from_json(&json).unwrap()), json);
        }
    }

    #[test]
    fn malformed_requests_are_serialization_errors_that_name_the_problem() {
        assert!(rejected(json!("start")).contains("JSON object"));
        assert!(rejected(json!({})).contains("no operation"));
        let two = json!({"query": {"executionId": "e"}, "cancel": {"executionId": "e"}});
        assert!(rejected(two).contains("more than one"));
        assert!(rejected(json!({"stop": {}})).contains("unknown field 'stop'"));
        assert!(rejected(json!({"query": {}})).contains("'executionId' must be a non-empty"));
        assert!(rejected(json!({"query": {"executionId": ""}})).contains("non-empty"));
        assert!(rejected(json!({"query": {"executionId": 5}})).contains("non-empty"));
        let extra = json!({"query": {"executionId": "e", "other": 1}});
        assert!(rejected(extra).contains("unknown field 'other'"));
        let twice = json!({"query": {"executionId": "e", "execution_id": "e"}});
        assert!(rejected(twice).contains("given twice"));
        let long = json!({"query": {"executionId": "x".repeat(41)}});
        assert!(rejected(long).contains("longer than 40"));
        let huge = json!({"start": {"definitionId": "d", "definitionVersion": "1",
            "input": 9_007_199_254_740_993_i64}});
        assert!(matches!(
            request_from_json(&huge),
            Err(WorkflowError::Serialization(_))
        ));
    }

    #[test]
    fn replies_print_as_proto3_json_with_defaults_omitted() {
        let reply = |reply| WorkflowControlReply { reply: Some(reply) };
        let started = reply(Reply::Started(WorkflowControlStarted {
            execution_id: "e1".into(),
        }));
        assert_eq!(
            reply_to_json(&started),
            json!({"started": {"executionId": "e1"}})
        );
        let status = reply(Reply::Status(WorkflowControlStatus {
            status: ExecutionStatus::ExecutionStatusCompleted as i32,
            output: Some(prost_types::Value {
                kind: Some(prost_types::value::Kind::StringValue("ok".into())),
            }),
        }));
        assert_eq!(
            reply_to_json(&status),
            json!({"status": {"status": "EXECUTION_STATUS_COMPLETED", "output": "ok"}})
        );
        let running = reply(Reply::Status(WorkflowControlStatus {
            status: 2,
            output: None,
        }));
        assert_eq!(
            reply_to_json(&running),
            json!({"status": {"status": "EXECUTION_STATUS_RUNNING"}})
        );
        let done = WorkflowControlDone {};
        let cancelled = reply(Reply::Cancelled(done.clone()));
        assert_eq!(reply_to_json(&cancelled), json!({"cancelled": {}}));
        let signalled = reply(Reply::SignalSent(done.clone()));
        assert_eq!(reply_to_json(&signalled), json!({"signalSent": {}}));
        assert_eq!(
            reply_to_json(&reply(Reply::Resumed(done))),
            json!({"resumed": {}})
        );
        let failure = reply(Reply::Failure(WorkflowControlFailure {
            code: WorkflowErrorProto::WorkflowErrorNotFound as i32,
            message: "gone".into(),
        }));
        assert_eq!(
            reply_to_json(&failure),
            json!({"failure": {"code": "WORKFLOW_ERROR_NOT_FOUND", "message": "gone"}})
        );
        assert_eq!(
            reply_to_json(&WorkflowControlReply { reply: None }),
            json!({})
        );
    }

    #[test]
    fn every_reply_kind_round_trips_and_numbers_are_accepted_for_enums() {
        for json in [
            json!({"started": {"executionId": "e"}}),
            json!({"status": {"status": "EXECUTION_STATUS_FAILED"}}),
            json!({"status": {"status": "EXECUTION_STATUS_COMPLETED", "output": {"a": [1, "b"]}}}),
            json!({"cancelled": {}}),
            json!({"signalSent": {}}),
            json!({"resumed": {}}),
            json!({"failure": {"code": "WORKFLOW_ERROR_SERIALIZATION", "message": "m"}}),
        ] {
            assert_eq!(reply_to_json(&reply_from_json(&json).unwrap()), json);
        }
        let numeric = reply_from_json(&json!({"status": {"status": 3}})).unwrap();
        assert_eq!(
            reply_to_json(&numeric),
            json!({"status": {"status": "EXECUTION_STATUS_COMPLETED"}})
        );
        assert!(matches!(
            reply_from_json(&json!({"status": {"status": "NOPE"}})),
            Err(WorkflowError::Serialization(_))
        ));
        assert!(matches!(
            reply_from_json(&json!({"status": {"status": true}})),
            Err(WorkflowError::Serialization(_))
        ));
        assert!(matches!(
            reply_from_json(&json!({"cancelled": {"x": 1}})),
            Err(WorkflowError::Serialization(_))
        ));
        assert!(matches!(
            reply_from_json(&json!({"cancelled": {}, "resumed": {}})),
            Err(WorkflowError::Serialization(_))
        ));
        assert_eq!(reply_from_json(&json!({})).unwrap().reply, None);
    }
}
