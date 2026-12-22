// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// A started node runs a workflow whose task step calls an actor through the node's
// `ActorService`, in the workflow's own tenant and namespace.

use async_trait::async_trait;
use plexspaces_actor::behavior::GenServer;
use plexspaces_actor::{
    Actor as ActorTrait, ActorBuilder, ActorContext, ActorId, BehaviorError, BehaviorType, Message,
    RequestContext, RequestContextExt,
};
use plexspaces_node::NodeBuilder;
use plexspaces_test_utils::messages::create_test_message;
use plexspaces_test_utils::wait::{wait_for, HANG_GUARD};
use plexspaces_workflow::{
    make_step, make_workflow_definition, ExecutionStatus, StepType, WorkflowExecutionExt,
    WorkflowExecutionOutputExt,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::test_helpers::{spawn_actor_helper, test_runtime_actor_id};

/// Answers every call with the fields of the payload it got, plus a fixed marker.
pub(super) struct EchoActor;

#[async_trait]
impl ActorTrait for EchoActor {
    async fn handle_message(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        self.route_message(ctx, msg).await
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

#[async_trait]
impl GenServer for EchoActor {
    async fn handle_request(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let request: Value = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(format!("Failed to parse: {e}")))?;
        if request["action"] == "explode" {
            return Err(BehaviorError::ProcessingError(
                "the handler failed".to_string(),
            ));
        }
        let reply = create_test_message(
            serde_json::to_vec(&json!({
                "handled": request["action"],
                "input": request["input"],
                "idempotency_key": request["idempotency_key"],
                "message_type": msg.message_type,
            }))
            .unwrap(),
        );
        let from = ActorId::from_canonical(&msg.receiver_id)
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
        ctx.send_reply(
            Some(msg.correlation_id.as_str()),
            &msg.sender_id,
            from,
            reply,
        )
        .await
        .map_err(|e| BehaviorError::ProcessingError(format!("Failed to send reply: {e}")))
    }
}

/// Saves a one-step workflow whose task calls `method` of `actor`, runs it on the node's runner
/// and returns the finished execution and its step history.
async fn run_task_workflow(
    node: &Arc<plexspaces_node::Node>,
    scope: &RequestContext,
    actor: &str,
    method: &str,
) -> (
    plexspaces_workflow::WorkflowExecution,
    Vec<plexspaces_workflow::StepExecution>,
) {
    let runner = wait_for(HANG_GUARD, || async { node.workflow_runner() })
        .await
        .expect("start never created the workflow runner");
    let step = make_step(
        "call-echo",
        "Call the echo actor",
        StepType::StepTypeTask,
        json!({"actor": actor, "method": method, "timeout_ms": 5000}),
        None,
        None,
        None,
    )
    .unwrap();
    let storage = runner.storage().clone();
    storage
        .save_definition(
            scope,
            &make_workflow_definition("call", "Call", "1.0", vec![step]),
        )
        .await
        .unwrap();
    let id = runner
        .start(scope, "call", "1.0", json!({"n": 7}), Default::default())
        .await
        .unwrap();
    let finished = wait_for(HANG_GUARD, || {
        let (storage, scope, id) = (storage.clone(), scope.clone(), id.clone());
        async move {
            let execution = storage.get_execution(&scope, &id).await.ok()?;
            matches!(
                execution.execution_status(),
                ExecutionStatus::ExecutionStatusCompleted | ExecutionStatus::ExecutionStatusFailed
            )
            .then_some(execution)
        }
    })
    .await
    .expect("the execution never finished");
    let history = storage
        .get_step_execution_history(
            scope,
            &id,
            plexspaces_workflow::CursorPageRequest::first(10),
        )
        .await
        .unwrap()
        .items;
    (finished, history)
}

pub(super) async fn started_node(name: &str) -> Arc<plexspaces_node::Node> {
    let node = Arc::new(
        NodeBuilder::new(name)
            .with_in_memory_backends()
            .with_auth_disabled()
            .with_listen_addr("127.0.0.1:0")
            .build()
            .await,
    );
    let serving = node.clone();
    tokio::spawn(async move { serving.start().await });
    node
}

pub(super) async fn spawn_echo(node: &plexspaces_node::Node, name: &str) -> ActorId {
    let actor_id = test_runtime_actor_id(name, node.id().as_str());
    let actor = ActorBuilder::new(Box::new(EchoActor))
        .with_name(actor_id.name().to_string())
        .with_tenant_id("default")
        .with_namespace("default")
        .build(
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    spawn_actor_helper(node, actor).await.unwrap();
    actor_id
}

#[tokio::test]
async fn a_task_step_calls_the_actor_and_its_reply_is_the_output() {
    let node = started_node("task-dispatch-node").await;
    wait_for(HANG_GUARD, || async { node.workflow_runner() })
        .await
        .unwrap();
    let actor_id = spawn_echo(&node, "echo-ok").await;
    let scope = RequestContext::new_without_auth("default".into(), "default".into());

    let (execution, history) =
        run_task_workflow(&node, &scope, &actor_id.to_string(), "greet").await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusCompleted
    );
    let output = execution
        .output_value()
        .expect("the execution has an output");
    assert_eq!(output["handled"], "greet");
    assert_eq!(output["input"], json!({"n": 7}));
    assert_eq!(output["message_type"], "call");
    let key = output["idempotency_key"].as_str().unwrap();
    assert!(key.ends_with(":call-echo"), "{key}");
    assert_eq!(history.len(), 1);
}

#[tokio::test]
async fn a_failing_handler_fails_the_step_with_the_actors_error() {
    let node = started_node("task-dispatch-failing-node").await;
    wait_for(HANG_GUARD, || async { node.workflow_runner() })
        .await
        .unwrap();
    let actor_id = spawn_echo(&node, "echo-failing").await;
    let scope = RequestContext::new_without_auth("default".into(), "default".into());

    let (execution, history) =
        run_task_workflow(&node, &scope, &actor_id.to_string(), "explode").await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert!(
        history[0].error.contains("the handler failed"),
        "{}",
        history[0].error
    );
}

#[tokio::test]
async fn a_task_step_never_reaches_an_actor_of_another_tenant() {
    let node = started_node("task-dispatch-tenant-node").await;
    wait_for(HANG_GUARD, || async { node.workflow_runner() })
        .await
        .unwrap();
    let actor_id = spawn_echo(&node, "echo-tenant").await;
    let other = RequestContext::new_without_auth("other-tenant".into(), "default".into());

    let (execution, history) =
        run_task_workflow(&node, &other, &actor_id.to_string(), "greet").await;

    assert_eq!(
        execution.execution_status(),
        ExecutionStatus::ExecutionStatusFailed
    );
    assert!(!history.is_empty());
}
