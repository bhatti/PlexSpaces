// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// The workflow control actor on a started node: an actor of a tenant asks it, with JSON `call`
// messages, to start a workflow and to query it; the control actor of another tenant cannot see
// the execution.

use plexspaces_actor::{ActorRef, RequestContext, RequestContextExt};
use plexspaces_test_utils::messages::create_call_message;
use plexspaces_test_utils::wait::{wait_for, HANG_GUARD};
use plexspaces_workflow::{
    make_step, make_workflow_definition, spawn_workflow_control, StepType, WorkflowRunner,
};
use serde_json::{json, Value};

use super::workflow_task_dispatch_tests::{spawn_echo, started_node};

/// Asks `control` as `caller` and returns the JSON of its reply.
async fn ask(control: &ActorRef, caller: &RequestContext, request: Value) -> Value {
    let message = create_call_message(&request.to_string());
    let reply = control
        .ask(caller, message, HANG_GUARD)
        .await
        .expect("the control actor did not answer");
    assert_eq!(reply.message_type, "call");
    serde_json::from_slice(&reply.payload).expect("the reply is JSON")
}

async fn save_one_step_workflow(runner: &WorkflowRunner, scope: &RequestContext, actor: &str) {
    let step = make_step(
        "call-echo",
        "Call the echo actor",
        StepType::StepTypeTask,
        json!({"actor": actor, "method": "greet", "timeout_ms": 5000}),
        None,
        None,
        None,
    )
    .unwrap();
    let definition = make_workflow_definition("call", "Call", "1.0", vec![step]);
    runner
        .storage()
        .save_definition(scope, &definition)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_control_actor_starts_and_queries_in_its_tenant_and_no_other_tenant_sees_it() {
    let node = started_node("workflow-control-node").await;
    let runner = wait_for(HANG_GUARD, || async { node.workflow_runner() })
        .await
        .expect("start never created the workflow runner");
    let echo = spawn_echo(&node, "echo-control").await;
    let tenant_a = RequestContext::new_without_auth("default".into(), "default".into());
    let tenant_b = RequestContext::new_without_auth("other-tenant".into(), "default".into());
    save_one_step_workflow(&runner, &tenant_a, &echo.to_string()).await;
    let locator = node.service_locator();
    let control_a = spawn_workflow_control(
        &tenant_a,
        locator.clone(),
        "workflow-control",
        runner.clone(),
    )
    .await
    .unwrap();
    let control_b = spawn_workflow_control(&tenant_b, locator, "workflow-control", runner)
        .await
        .unwrap();

    let started = ask(
        &control_a,
        &tenant_a,
        json!({"start": {"definitionId": "call", "definitionVersion": "1.0", "input": {"n": 7}}}),
    )
    .await;
    let id = started["started"]["executionId"]
        .as_str()
        .expect("a started reply")
        .to_string();

    // The run is detached: poll the status through the actor until it is COMPLETED
    let completed = wait_for(HANG_GUARD, || {
        let (control, scope, id) = (control_a.clone(), tenant_a.clone(), id.clone());
        async move {
            let reply = ask(&control, &scope, json!({"query": {"executionId": id}})).await;
            (reply["status"]["status"] == "EXECUTION_STATUS_COMPLETED").then_some(reply)
        }
    })
    .await
    .expect("the execution never completed");
    assert_eq!(completed["status"]["output"]["handled"], "greet");
    assert_eq!(completed["status"]["output"]["input"], json!({"n": 7}));

    // The second tenant's control actor does not see the execution or the definition
    let query = ask(&control_b, &tenant_b, json!({"query": {"executionId": id}})).await;
    assert_eq!(
        query["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND",
        "{query}"
    );
    let cancel = ask(
        &control_b,
        &tenant_b,
        json!({"cancel": {"executionId": id}}),
    )
    .await;
    assert_eq!(
        cancel["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND",
        "{cancel}"
    );
    let start = ask(
        &control_b,
        &tenant_b,
        json!({"start": {"definitionId": "call", "definitionVersion": "1.0"}}),
    )
    .await;
    assert_eq!(
        start["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND",
        "{start}"
    );

    // A malformed request is a typed failure reply and the actor keeps answering
    let scoped = json!({"query": {"tenantId": "other-tenant"}});
    let malformed = ask(&control_a, &tenant_a, scoped).await;
    assert_eq!(
        malformed["failure"]["code"], "WORKFLOW_ERROR_SERIALIZATION",
        "{malformed}"
    );
    let again = ask(&control_a, &tenant_a, json!({"query": {"executionId": id}})).await;
    assert_eq!(again["status"]["status"], "EXECUTION_STATUS_COMPLETED");
}

#[tokio::test]
async fn a_non_json_call_is_a_failure_reply_and_the_actor_keeps_answering() {
    let node = started_node("workflow-control-cast-node").await;
    let runner = wait_for(HANG_GUARD, || async { node.workflow_runner() })
        .await
        .expect("start never created the workflow runner");
    let scope = RequestContext::new_without_auth("default".into(), "default".into());
    let control =
        spawn_workflow_control(&scope, node.service_locator(), "workflow-control", runner)
            .await
            .unwrap();

    let message = create_call_message("not json");
    let reply = control.ask(&scope, message, HANG_GUARD).await.unwrap();
    let reply: Value = serde_json::from_slice(&reply.payload).unwrap();
    assert_eq!(
        reply["failure"]["code"], "WORKFLOW_ERROR_SERIALIZATION",
        "{reply}"
    );
    let ok = ask(
        &control,
        &scope,
        json!({"query": {"executionId": "missing"}}),
    )
    .await;
    assert_eq!(ok["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND");
}
