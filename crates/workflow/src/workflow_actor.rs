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

//! Workflow control actor
//!
//! The control plane of the workflow engine for actors and WASM guests: ask it to start, query,
//! cancel, signal or resume an execution, without gRPC.
//!
//! A `call` message carries the proto3 JSON of a `WorkflowControlRequest` (see
//! [`control_json`](crate::control_json)); the reply is a `call` message with the proto3 JSON of
//! a `WorkflowControlReply`. A failure of any kind, a malformed payload included, is a reply with
//! a typed `failure`: a bad request never crashes the actor, so a supervisor restarts it only for
//! a real fault.
//!
//! Spawn it with [`spawn_workflow_control`](crate::spawn_workflow_control), supervise it like any
//! actor.

use async_trait::async_trait;
use plexspaces_actor::behavior::GenServer;
use plexspaces_actor::{
    Actor, ActorContext, ActorId, BehaviorError, BehaviorType, Message, RequestContext,
};
use plexspaces_proto::json_value::prost_value_to_json;
use plexspaces_proto::workflow::v1::workflow_control_reply::Reply;
use plexspaces_proto::workflow::v1::workflow_control_request::Request;
use plexspaces_proto::workflow::v1::{
    WorkflowControlDone, WorkflowControlFailure, WorkflowControlReply, WorkflowControlRequest,
    WorkflowControlStarted, WorkflowControlStatus,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::control_json::{reply_to_json, request_from_slice};
use crate::runner::{RunnerError, WorkflowRunner};
use crate::storage::WorkflowStorage;
use crate::types::WorkflowError;

/// Type of the reply message: the answer to a `call`.
const REPLY_MESSAGE_TYPE: &str = "call";

/// Workflow control actor: starts, queries, cancels, signals and resumes executions on request.
///
/// Lets any actor or WASM guest drive workflows by messaging, in the tenant and namespace the
/// actor was spawned in.
///
/// ## Decision
/// The scope is the `RequestContext` given at construction; a request has no scope field (the
/// codec refuses one), so it can never name another tenant or namespace. Rejected: a controller
/// the node spawns per tenant (needs a system-scope behavior registry and a new `ServiceLocator`
/// accessor) and Rust-only serde message enums (unusable from guests, no typed failure).
///
/// ## Usage
/// ```rust,no_run
/// use plexspaces_workflow::*;
/// use plexspaces_workflow::simulated::SimulatedStepDispatcher;
/// use plexspaces_actor::{RequestContext, RequestContextExt};
/// use serde_json::json;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
/// let storage: std::sync::Arc<dyn WorkflowStorage> =
///     std::sync::Arc::new(SqlWorkflowStorage::new_in_memory().await?);
/// let runner = WorkflowRunner::new(
///     storage,
///     std::sync::Arc::new(SimulatedStepDispatcher),
///     "node-1",
///     std::sync::Arc::new(SystemClock),
///     RunnerConfig::default(),
/// )?;
/// let actor = WorkflowControlActor::new(ctx, runner);
///
/// let request = json!({"start": {"definitionId": "order", "definitionVersion": "1.0"}});
/// let reply = actor.handle_payload(&serde_json::to_vec(&request)?).await;
/// # Ok(())
/// # }
/// ```
pub struct WorkflowControlActor {
    /// Tenant and namespace every operation of this actor runs in
    ctx: RequestContext,

    /// The runner that owns, runs, cancels and supervises the executions of this node.
    ///
    /// Design decision: `start` and `cancel` delegate to the node's [`WorkflowRunner`] instead
    /// of the actor keeping a map of its own running executions. Consequences: `start` returns
    /// the id at once with the execution in progress instead of after the run, and a node that
    /// stops releases the executions the actor started. Rejected: keeping a second owner of
    /// running executions in the actor.
    runner: WorkflowRunner,
}

impl WorkflowControlActor {
    /// Create a control actor that works in the scope of `ctx` through `runner`
    pub fn new(ctx: RequestContext, runner: WorkflowRunner) -> Self {
        Self { ctx, runner }
    }

    /// Answers a request payload (the JSON of a `WorkflowControlRequest`). Never fails: a
    /// payload that is not a valid request is a `failure` reply with code SERIALIZATION.
    pub async fn handle_payload(&self, payload: &[u8]) -> WorkflowControlReply {
        match request_from_slice(payload) {
            Ok(request) => self.handle(request).await,
            Err(error) => failure(error),
        }
    }

    /// Answers a request; an error of the operation is a `failure` reply.
    pub async fn handle(&self, request: WorkflowControlRequest) -> WorkflowControlReply {
        match self.perform(request).await {
            Ok(reply) => WorkflowControlReply { reply: Some(reply) },
            Err(error) => failure(error),
        }
    }

    async fn perform(&self, request: WorkflowControlRequest) -> Result<Reply, WorkflowError> {
        let Some(request) = request.request else {
            return Err(WorkflowError::Serialization(
                "The request names no operation".into(),
            ));
        };
        match request {
            Request::Start(start) => {
                let input = start
                    .input
                    .as_ref()
                    .map(prost_value_to_json)
                    .unwrap_or(Value::Null);
                // The runner creates the execution owned by its node and runs it detached
                // (`ShuttingDown` and `AtCapacity` keep their own failure codes)
                let execution_id = self
                    .runner
                    .start(
                        &self.ctx,
                        &start.definition_id,
                        &start.definition_version,
                        input,
                        HashMap::new(),
                    )
                    .await
                    .map_err(RunnerError::into_workflow_error)?;
                Ok(Reply::Started(WorkflowControlStarted { execution_id }))
            }
            Request::Query(query) => {
                let execution = self
                    .storage()
                    .get_execution(&self.ctx, &query.execution_id)
                    .await?;
                Ok(Reply::Status(WorkflowControlStatus {
                    status: execution.status,
                    output: execution.output,
                }))
            }
            Request::Cancel(cancel) => {
                // The runner stops the run if this node runs it, then marks it CANCELLED
                self.runner.cancel(&self.ctx, &cancel.execution_id).await?;
                Ok(Reply::Cancelled(WorkflowControlDone {}))
            }
            Request::Signal(signal) => {
                let payload = signal.payload.as_ref().map(prost_value_to_json);
                self.storage()
                    .send_signal(
                        &self.ctx,
                        &signal.execution_id,
                        &signal.signal_name,
                        payload.unwrap_or(Value::Null),
                    )
                    .await?;
                Ok(Reply::SignalSent(WorkflowControlDone {}))
            }
            Request::Resume(resume) => {
                // Decision: the runner claims the execution if its owner's heartbeat is stale
                // and runs it detached under its heartbeat, capacity and shutdown rules, never
                // inline in the actor's call. `resumed` therefore means "resume started"; query
                // for the result. An execution whose owner is alive is refused with
                // `ConcurrentUpdate`.
                self.runner
                    .resume(&self.ctx, &resume.execution_id)
                    .await
                    .map_err(RunnerError::into_workflow_error)?;
                Ok(Reply::Resumed(WorkflowControlDone {}))
            }
        }
    }

    /// Get workflow storage
    pub fn storage(&self) -> &Arc<dyn WorkflowStorage> {
        self.runner.storage()
    }
}

/// The `failure` reply for `error`, with its typed code.
fn failure(error: WorkflowError) -> WorkflowControlReply {
    WorkflowControlReply {
        reply: Some(Reply::Failure(WorkflowControlFailure {
            code: error.code() as i32,
            message: error.to_string(),
        })),
    }
}

#[async_trait]
impl Actor for WorkflowControlActor {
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
impl GenServer for WorkflowControlActor {
    async fn handle_request(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let reply = self.handle_payload(&msg.payload).await;
        // A message without a sender (a cast) has nobody to answer
        if msg.sender_id.is_empty() {
            return Ok(());
        }
        let payload = serde_json::to_vec(&reply_to_json(&reply))
            .map_err(|e| BehaviorError::ProcessingError(format!("Cannot encode the reply: {e}")))?;
        let reply = Message {
            message_type: REPLY_MESSAGE_TYPE.to_string(),
            payload,
            ..Default::default()
        };
        let from = ActorId::from_canonical(&msg.receiver_id)
            .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
        ctx.send_reply(
            Some(msg.correlation_id.as_str()),
            &msg.sender_id,
            from,
            reply,
        )
        .await
        .map_err(|e| BehaviorError::ProcessingError(format!("Cannot send the reply: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::definition_codec::{make_step, make_workflow_definition};
    use crate::storage::SqlWorkflowStorage;
    use crate::types::{ExecutionStatus, StepType, WorkflowExecutionExt};
    use plexspaces_actor::RequestContextExt;
    use serde_json::json;

    use crate::runner::RunnerConfig;
    use plexspaces_common::SystemClock;
    use plexspaces_test_utils::wait::{wait_until, HANG_GUARD};

    fn test_ctx() -> RequestContext {
        RequestContext::new_without_auth("test-tenant".into(), "test-ns".into())
    }

    /// A runner over `storage` for node "node-1".
    fn runner_over(storage: &Arc<dyn WorkflowStorage>) -> WorkflowRunner {
        WorkflowRunner::new(
            storage.clone(),
            Arc::new(crate::simulated::SimulatedStepDispatcher),
            "node-1",
            Arc::new(SystemClock),
            RunnerConfig::default(),
        )
        .unwrap()
    }

    async fn new_storage() -> Arc<dyn WorkflowStorage> {
        Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap())
    }

    /// Sends `request` as the JSON payload of a call and returns the JSON of the reply.
    async fn ask(actor: &WorkflowControlActor, request: Value) -> Value {
        let payload = serde_json::to_vec(&request).unwrap();
        reply_to_json(&actor.handle_payload(&payload).await)
    }

    /// The execution id of a `started` reply.
    fn started_id(reply: &Value) -> String {
        reply["started"]["executionId"]
            .as_str()
            .expect("a started reply")
            .to_string()
    }

    fn start_request(definition: &str) -> Value {
        json!({"start": {"definitionId": definition, "definitionVersion": "1.0", "input": {}}})
    }

    /// Waits (without a sleep) until the detached run of `execution_id` has finished.
    async fn wait_until_final(storage: &Arc<dyn WorkflowStorage>, execution_id: &str) {
        let finished = wait_until(HANG_GUARD, || async {
            let status = storage
                .get_execution(&test_ctx(), execution_id)
                .await
                .unwrap()
                .execution_status();
            crate::storage::is_final(&status)
        })
        .await;
        assert!(finished, "the run did not finish");
    }

    /// Saves a one-step `succeed` workflow `test-workflow:1.0` whose output is `{"result": ..}`.
    async fn succeeding_workflow(storage: &Arc<dyn WorkflowStorage>) {
        let definition = make_workflow_definition(
            "test-workflow",
            "Test Workflow",
            "1.0",
            vec![make_step(
                "step1",
                "Step 1",
                StepType::StepTypeTask,
                json!({"action": "succeed", "output": {"result": "done"}}),
                None,
                None,
                None,
            )
            .unwrap()],
        );
        storage
            .save_definition(&test_ctx(), &definition)
            .await
            .unwrap();
    }

    /// A workflow whose only step waits for a signal nobody sends, so its run stays live.
    async fn parked_workflow(storage: &Arc<dyn WorkflowStorage>) {
        let definition = make_workflow_definition(
            "parked",
            "Parked",
            "1.0",
            vec![make_step(
                "wait",
                "Wait",
                StepType::StepTypeSignal,
                json!({"signal_name": "never", "timeout_ms": 3_600_000}),
                None,
                None,
                None,
            )
            .unwrap()],
        );
        storage
            .save_definition(&test_ctx(), &definition)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn start_returns_the_id_and_the_detached_run_completes() {
        let storage = new_storage().await;
        succeeding_workflow(&storage).await;
        let actor = WorkflowControlActor::new(test_ctx(), runner_over(&storage));

        let reply = ask(&actor, start_request("test-workflow")).await;

        let id = started_id(&reply);
        assert!(!id.is_empty());
        wait_until_final(&storage, &id).await;
        let execution = storage.get_execution(&test_ctx(), &id).await.unwrap();
        assert_eq!(
            execution.execution_status(),
            ExecutionStatus::ExecutionStatusCompleted
        );
    }

    #[tokio::test]
    async fn a_started_execution_is_in_progress_when_the_reply_arrives() {
        let storage = new_storage().await;
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowControlActor::new(test_ctx(), runner.clone());

        let id = started_id(&ask(&actor, start_request("parked")).await);

        // PENDING until the detached run task writes RUNNING; never final while the run is live
        let status = ask(&actor, json!({"query": {"executionId": id}})).await;
        let name = status["status"]["status"].as_str().unwrap();
        assert!(
            ["EXECUTION_STATUS_PENDING", "EXECUTION_STATUS_RUNNING"].contains(&name),
            "{status}"
        );
        assert!(status["status"].get("output").is_none(), "{status}");
        // The runner owns the live run of this node
        assert_eq!(runner.live_runs(), 1);
        let owned = runner.status(&test_ctx(), &id).await.unwrap();
        assert!(owned.running_here);
        assert_eq!(owned.execution.node_id, "node-1");
    }

    #[tokio::test]
    async fn query_reports_the_status_and_the_output_of_a_completed_execution() {
        let storage = new_storage().await;
        succeeding_workflow(&storage).await;
        let actor = WorkflowControlActor::new(test_ctx(), runner_over(&storage));
        let id = started_id(&ask(&actor, start_request("test-workflow")).await);
        wait_until_final(&storage, &id).await;

        let reply = ask(&actor, json!({"query": {"executionId": id}})).await;

        assert_eq!(reply["status"]["status"], "EXECUTION_STATUS_COMPLETED");
        assert_eq!(reply["status"]["output"], json!({"result": "done"}));
    }

    #[tokio::test]
    async fn cancel_stops_a_live_run_and_a_finished_execution_is_refused() {
        let storage = new_storage().await;
        succeeding_workflow(&storage).await;
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowControlActor::new(test_ctx(), runner.clone());

        // A finished execution cannot be cancelled (the storage never rewrites a final status)
        let finished = started_id(&ask(&actor, start_request("test-workflow")).await);
        wait_until_final(&storage, &finished).await;
        let refused = ask(&actor, json!({"cancel": {"executionId": finished}})).await;
        assert_eq!(
            refused["failure"]["code"],
            "WORKFLOW_ERROR_CONCURRENT_UPDATE"
        );
        let unchanged = storage.get_execution(&test_ctx(), &finished).await.unwrap();
        assert_eq!(
            unchanged.execution_status(),
            ExecutionStatus::ExecutionStatusCompleted
        );

        // A live run is stopped and joined before the reply
        let live = started_id(&ask(&actor, start_request("parked")).await);
        assert_eq!(runner.live_runs(), 1);
        let cancelled = ask(&actor, json!({"cancel": {"executionId": live}})).await;
        assert_eq!(cancelled, json!({"cancelled": {}}));
        assert_eq!(runner.live_runs(), 0);
        let stored = storage.get_execution(&test_ctx(), &live).await.unwrap();
        assert_eq!(
            stored.execution_status(),
            ExecutionStatus::ExecutionStatusCancelled
        );
    }

    #[tokio::test]
    async fn signal_is_delivered_to_the_storage_with_its_payload() {
        let storage = new_storage().await;
        let definition = make_workflow_definition(
            "signal-workflow",
            "Signal Workflow",
            "1.0",
            vec![make_step(
                "wait-signal",
                "Wait Signal",
                StepType::StepTypeSignal,
                json!({"signal_name": "approval", "timeout_ms": 5000}),
                None,
                None,
                None,
            )
            .unwrap()],
        );
        storage
            .save_definition(&test_ctx(), &definition)
            .await
            .unwrap();
        let actor = WorkflowControlActor::new(test_ctx(), runner_over(&storage));
        let id = storage
            .create_execution(
                &test_ctx(),
                "signal-workflow",
                "1.0",
                json!({}),
                HashMap::new(),
            )
            .await
            .unwrap();

        let reply = ask(
            &actor,
            json!({"signal": {
                "executionId": id, "signalName": "approval", "payload": {"approved": true}
            }}),
        )
        .await;

        assert_eq!(reply, json!({"signalSent": {}}));
        let signal = storage
            .check_signal(&test_ctx(), &id, "approval")
            .await
            .unwrap();
        assert_eq!(signal, Some(json!({"approved": true})));
    }

    /// A RUNNING execution of `parked:1.0` owned by `owner`.
    async fn running_execution_of(storage: &Arc<dyn WorkflowStorage>, owner: &str) -> String {
        let id = storage
            .create_execution_with_node(
                &test_ctx(),
                "parked",
                "1.0",
                json!({}),
                HashMap::new(),
                Some(owner),
            )
            .await
            .unwrap();
        let running = ExecutionStatus::ExecutionStatusRunning;
        storage
            .update_execution_status(&test_ctx(), &id, running)
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn resume_goes_through_the_runner_and_is_joined_at_shutdown() {
        let storage = new_storage().await;
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowControlActor::new(test_ctx(), runner.clone());
        // The owner died: its release leaves the execution stale
        let id = running_execution_of(&storage, "dead-node").await;
        storage
            .release_ownership(&test_ctx(), "dead-node")
            .await
            .unwrap();

        let resumed = ask(&actor, json!({"resume": {"executionId": id}})).await;

        assert_eq!(resumed, json!({"resumed": {}}));
        // Claimed by this node and live in the runner (not run inline in the call)
        assert_eq!(runner.live_runs(), 1);
        let status = runner.status(&test_ctx(), &id).await.unwrap();
        assert!(status.running_here);
        assert_eq!(status.execution.node_id, "node-1");
        // A second resume of the same execution is refused while it runs
        let again = ask(&actor, json!({"resume": {"executionId": id}})).await;
        assert_eq!(again["failure"]["code"], "WORKFLOW_ERROR_CONCURRENT_UPDATE");
        // The shutdown joins it and releases it
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        let report = runner.stop_and_release(deadline).await;
        assert!(report.is_complete(), "{report:?}");
        assert_eq!((report.runs_stopped, report.released), (1, 1));
        assert_eq!(runner.live_runs(), 0);
    }

    #[tokio::test]
    async fn resume_of_an_execution_whose_owner_is_alive_is_refused() {
        let storage = new_storage().await;
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowControlActor::new(test_ctx(), runner.clone());
        let id = running_execution_of(&storage, "peer").await;
        storage
            .update_heartbeat(&test_ctx(), &id, "peer")
            .await
            .unwrap();

        let refused = ask(&actor, json!({"resume": {"executionId": id}})).await;

        assert_eq!(
            refused["failure"]["code"],
            "WORKFLOW_ERROR_CONCURRENT_UPDATE"
        );
        assert_eq!(runner.live_runs(), 0);
    }

    #[tokio::test]
    async fn a_start_after_the_runner_closed_is_a_shutting_down_failure() {
        let storage = new_storage().await;
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowControlActor::new(test_ctx(), runner.clone());
        runner.close().await;

        let refused = ask(&actor, start_request("parked")).await;

        assert_eq!(refused["failure"]["code"], "WORKFLOW_ERROR_SHUTTING_DOWN");
        assert_eq!(runner.live_runs(), 0);
    }

    #[tokio::test]
    async fn a_start_at_the_run_limit_is_an_at_capacity_failure_naming_the_limit() {
        let storage = new_storage().await;
        parked_workflow(&storage).await;
        let limited = RunnerConfig {
            max_concurrent_runs: 1,
            ..RunnerConfig::default()
        };
        let runner = WorkflowRunner::new(
            storage.clone(),
            Arc::new(crate::simulated::SimulatedStepDispatcher),
            "node-1",
            Arc::new(SystemClock),
            limited,
        )
        .unwrap();
        let actor = WorkflowControlActor::new(test_ctx(), runner.clone());
        started_id(&ask(&actor, start_request("parked")).await);

        let refused = ask(&actor, start_request("parked")).await;

        assert_eq!(refused["failure"]["code"], "WORKFLOW_ERROR_AT_CAPACITY");
        assert!(refused["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("limit of 1"));
        assert_eq!(runner.live_runs(), 1);
        runner.close().await;
    }

    #[tokio::test]
    async fn an_unknown_execution_or_definition_is_a_not_found_failure() {
        let storage = new_storage().await;
        let actor = WorkflowControlActor::new(test_ctx(), runner_over(&storage));
        for request in [
            json!({"query": {"executionId": "missing"}}),
            json!({"cancel": {"executionId": "missing"}}),
            json!({"signal": {"executionId": "missing", "signalName": "s"}}),
            json!({"resume": {"executionId": "missing"}}),
            start_request("no-such-definition"),
        ] {
            let reply = ask(&actor, request.clone()).await;
            assert_eq!(
                reply["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND",
                "{request}: {reply}"
            );
            assert!(!reply["failure"]["message"].as_str().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_malformed_payload_is_a_serialization_failure_and_the_actor_keeps_serving() {
        let storage = new_storage().await;
        succeeding_workflow(&storage).await;
        let actor = WorkflowControlActor::new(test_ctx(), runner_over(&storage));

        let not_json = reply_to_json(&actor.handle_payload(b"{not json").await);
        assert_eq!(not_json["failure"]["code"], "WORKFLOW_ERROR_SERIALIZATION");
        let empty = reply_to_json(&actor.handle_payload(b"").await);
        assert_eq!(empty["failure"]["code"], "WORKFLOW_ERROR_SERIALIZATION");
        for request in [
            json!([]),
            json!({}),
            json!({"bogus": {}}),
            json!({"query": {}}),
        ] {
            let reply = ask(&actor, request.clone()).await;
            assert_eq!(
                reply["failure"]["code"], "WORKFLOW_ERROR_SERIALIZATION",
                "{request}"
            );
        }
        // A request holds no scope field: another tenant cannot be named
        let scoped = json!({"query": {"executionId": "e", "tenantId": "other"}});
        let refused = ask(&actor, scoped).await;
        assert_eq!(refused["failure"]["code"], "WORKFLOW_ERROR_SERIALIZATION");
        assert!(refused["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("tenantId"));
        // An empty `WorkflowControlRequest` (no oneof member) is refused the same way
        let none = actor.handle(WorkflowControlRequest { request: None }).await;
        let serialization = crate::types::WorkflowErrorProto::WorkflowErrorSerialization as i32;
        assert!(
            matches!(none.reply, Some(Reply::Failure(ref f)) if f.code == serialization),
            "{none:?}"
        );

        let served = ask(&actor, start_request("test-workflow")).await;
        assert!(served["started"]["executionId"].is_string(), "{served}");
    }

    #[tokio::test]
    async fn an_execution_of_another_tenant_is_not_found() {
        let storage = new_storage().await;
        succeeding_workflow(&storage).await;
        let owner = WorkflowControlActor::new(test_ctx(), runner_over(&storage));
        let other_ctx = RequestContext::new_without_auth("other-tenant".into(), "test-ns".into());
        let other = WorkflowControlActor::new(other_ctx, runner_over(&storage));
        let id = started_id(&ask(&owner, start_request("test-workflow")).await);
        wait_until_final(&storage, &id).await;

        let query = ask(&other, json!({"query": {"executionId": id}})).await;
        assert_eq!(query["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND");
        let cancel = ask(&other, json!({"cancel": {"executionId": id}})).await;
        assert_eq!(cancel["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND");
        // The definition of the owner is not visible to the other tenant either
        let start = ask(&other, start_request("test-workflow")).await;
        assert_eq!(start["failure"]["code"], "WORKFLOW_ERROR_NOT_FOUND");
        let seen = ask(&owner, json!({"query": {"executionId": id}})).await;
        assert_eq!(seen["status"]["status"], "EXECUTION_STATUS_COMPLETED");
    }
}
