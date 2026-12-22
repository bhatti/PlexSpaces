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

//! Tests of behavior types and the GenEvent behavior.

use plexspaces_proto::common::v1::Message;

use super::genserver::{trace_route_start, CallInfo};
use super::workflow::{build_workflow_reply, ReplyKind};
use super::{GenEventBehavior, MessageType};
use crate::{Actor, BehaviorType};

#[test]
fn test_behavior_type_equality() {
    assert_eq!(BehaviorType::GenServer, BehaviorType::GenServer);
    assert_ne!(BehaviorType::GenServer, BehaviorType::GenEvent);

    let custom1 = BehaviorType::Custom("test".to_string());
    let custom2 = BehaviorType::Custom("test".to_string());
    assert_eq!(custom1, custom2);
}

#[tokio::test]
async fn test_gen_event_behavior() {
    let mut behavior = GenEventBehavior::new();
    assert_eq!(behavior.behavior_type(), BehaviorType::GenEvent);

    // Test with no handlers (should succeed) - Go-style: context first, then message
    use crate::ActorContext;
    use std::sync::Arc;
    let service_locator: Arc<dyn crate::ServiceLocator> =
        Arc::new(crate::TestServiceLocatorStub::new());
    let ctx = Arc::new(ActorContext::new(
        "test-node".to_string(),
        String::new(),         // tenant_id (empty if auth disabled)
        "test-ns".to_string(), // namespace
        service_locator,
        None,
    ));
    let msg = Message {
        id: ulid::Ulid::new().to_string(),
        payload: vec![],
        ..Default::default()
    };
    behavior.handle_message(&*ctx, msg).await.unwrap();
}

fn call(sender: &str, receiver: &str, correlation: &str) -> Message {
    Message {
        id: "req-1".to_string(),
        sender_id: sender.to_string(),
        receiver_id: receiver.to_string(),
        correlation_id: correlation.to_string(),
        message_type: "call".to_string(),
        ..Default::default()
    }
}

#[test]
fn a_call_with_sender_and_correlation_expects_a_reply() {
    assert!(CallInfo::of(&call("a", "b", "c1")).expects_reply());
    assert!(!CallInfo::of(&call("", "b", "c1")).expects_reply());
    assert!(!CallInfo::of(&call("a", "b", "")).expects_reply());
}

#[test]
fn the_error_reply_is_addressed_back_and_carries_the_error() {
    let reply = CallInfo::of(&call("caller", "server", "c1")).error_reply("boom");
    assert_eq!(reply.receiver_id, "caller");
    assert_eq!(reply.sender_id, "server");
    assert_eq!(reply.correlation_id, "c1");
    assert_eq!(reply.message_type, "error_reply");
    assert!(reply.id.starts_with("res-"));
    let payload: serde_json::Value = serde_json::from_slice(&reply.payload).unwrap();
    assert_eq!(payload["error"], "boom");
    assert_eq!(payload["success"], false);
}

#[test]
fn a_message_an_actor_sent_to_itself_is_rejected() {
    let msg = call("same", "same", "c1");
    let err = trace_route_start(&msg, &MessageType::Call).unwrap_err();
    assert!(err.to_string().contains("Self-messaging"));
    assert!(trace_route_start(&call("a", "b", "c1"), &MessageType::Call).is_ok());
    assert!(trace_route_start(&call("", "b", ""), &MessageType::Cast).is_ok());
}

#[test]
fn a_workflow_reply_is_correlated_and_addressed_to_the_requester() {
    let request = call("temp-sender", "workflow", "c9");
    let reply = build_workflow_reply(&request, Message::default(), &ReplyKind::Run);
    assert_eq!(reply.correlation_id, "c9");
    assert_eq!(reply.receiver_id, "temp-sender");
    assert_eq!(reply.sender_id, "workflow");
    assert!(reply.id.is_empty(), "a run reply keeps its own id");
}

#[test]
fn a_query_reply_gets_a_response_id_unless_it_has_one() {
    let request = call("temp-sender", "workflow", "c9");
    let fresh = build_workflow_reply(&request, Message::default(), &ReplyKind::Query("status"));
    assert!(fresh.id.starts_with("res-"));
    let keep = |id: &str| {
        let reply = Message {
            id: id.to_string(),
            ..Default::default()
        };
        build_workflow_reply(&request, reply, &ReplyKind::Query("status")).id
    };
    assert_eq!(keep("res-1"), "res-1");
    assert_eq!(keep("req-2"), "req-2");
    assert!(keep("plain").starts_with("res-"));
}
