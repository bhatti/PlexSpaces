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

//! Workflow Actor Integration
//!
//! ## Purpose
//! Provides workflow execution as a first-class actor capability.
//! Actors can execute workflows with full lifecycle management and supervision.
//!
//! ## Features
//! - Start workflows via actor messages
//! - Query workflow execution status
//! - Cancel running workflows
//! - Send signals to waiting workflows
//! - Resume paused workflows
//! - Integration with actor supervision

use plexspaces_actor::RequestContext;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::runner::{RunnerError, WorkflowRunner};
use crate::storage::WorkflowStorage;
use crate::types::{ExecutionStatus, WorkflowError, WorkflowExecutionOutputExt};

/// Message types for workflow control
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WorkflowMessage {
    /// Start a new workflow execution
    Start {
        /// Workflow definition ID
        definition_id: String,
        /// Workflow definition version
        definition_version: String,
        /// Workflow input data
        input: Value,
    },

    /// Query workflow execution status
    Query {
        /// Execution ID to query
        execution_id: String,
    },

    /// Cancel a running workflow
    Cancel {
        /// Execution ID to cancel
        execution_id: String,
    },

    /// Send a signal to a waiting workflow
    Signal {
        /// Execution ID to signal
        execution_id: String,
        /// Signal name
        signal_name: String,
        /// Signal payload
        payload: Value,
    },

    /// Resume an interrupted workflow through the runner (claimed if its owner is stale, then
    /// run detached with a heartbeat): steps the step history records as COMPLETED are skipped
    /// and only the unfinished ones run (see `WorkflowExecutor::execute_from_state`)
    Resume {
        /// Execution ID to resume
        execution_id: String,
    },
}

/// Response types from workflow operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WorkflowResponse {
    /// Workflow started successfully
    Started {
        /// Execution ID of the started workflow
        execution_id: String,
    },

    /// Workflow status query response
    Status {
        /// Execution status as i32 (proto enum value)
        status_code: i32,
        /// Optional workflow output value
        output: Option<Value>,
    },

    /// Workflow cancelled
    Cancelled,

    /// Signal sent successfully
    SignalSent,

    /// Workflow resumed
    Resumed,

    /// Error occurred
    Error {
        /// Error message describing what went wrong
        message: String,
    },
}

impl WorkflowResponse {
    /// Get the execution status from a Status response
    pub fn execution_status(&self) -> Option<ExecutionStatus> {
        if let WorkflowResponse::Status { status_code, .. } = self {
            ExecutionStatus::try_from(*status_code).ok()
        } else {
            None
        }
    }
}

/// Workflow Actor - executes workflows as an actor behavior
///
/// ## Purpose
/// Wraps workflow execution in an actor, providing:
/// - Message-based workflow control
/// - Integration with actor lifecycle
/// - Support for supervision and fault tolerance
///
/// ## Usage
/// ```rust,no_run
/// use plexspaces_workflow::*;
/// use plexspaces_actor::{RequestContext, RequestContextExt};
/// use serde_json::json;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
/// let storage: std::sync::Arc<dyn WorkflowStorage> =
///     std::sync::Arc::new(SqlWorkflowStorage::new_in_memory().await?);
/// let runner = WorkflowRunner::new(storage, "node-1", std::sync::Arc::new(SystemClock), RunnerConfig::default())?;
/// let actor = WorkflowActor::new(ctx, "my-workflow-actor", runner).await?;
///
/// // Start a workflow
/// let msg = WorkflowMessage::Start {
///     definition_id: "my-workflow".to_string(),
///     definition_version: "1.0".to_string(),
///     input: json!({}),
/// };
///
/// let response = actor.handle_message(msg).await?;
/// # Ok(())
/// # }
/// ```
pub struct WorkflowActor {
    /// Actor ID
    id: String,

    /// Request context (tenant/namespace scope for this actor)
    ctx: RequestContext,

    /// The runner that owns, runs, cancels and supervises the executions of this node.
    ///
    /// Design decision: `Start` and `Cancel` delegate to the node's [`WorkflowRunner`] instead
    /// of the actor keeping a map of its own running executions. Consequences: `Start` returns
    /// the id at once with the execution RUNNING instead of after the run, and a node that stops
    /// releases the executions the actor started. Rejected: keeping a second owner of running
    /// executions in the actor.
    runner: WorkflowRunner,
}

impl WorkflowActor {
    /// Create a new workflow actor that starts and cancels executions through `runner`
    pub async fn new(
        ctx: RequestContext,
        id: impl Into<String>,
        runner: WorkflowRunner,
    ) -> Result<Self, WorkflowError> {
        Ok(Self {
            id: id.into(),
            ctx,
            runner,
        })
    }

    /// Handle a workflow message
    ///
    /// ## Arguments
    /// * `message` - Workflow control message
    ///
    /// ## Returns
    /// WorkflowResponse indicating result of operation
    ///
    /// ## Errors
    /// WorkflowError if operation fails
    pub async fn handle_message(
        &self,
        message: WorkflowMessage,
    ) -> Result<WorkflowResponse, WorkflowError> {
        match message {
            WorkflowMessage::Start {
                definition_id,
                definition_version,
                input,
            } => {
                self.start_workflow(definition_id, definition_version, input)
                    .await
            }
            WorkflowMessage::Query { execution_id } => self.query_workflow(execution_id).await,
            WorkflowMessage::Cancel { execution_id } => self.cancel_workflow(execution_id).await,
            WorkflowMessage::Signal {
                execution_id,
                signal_name,
                payload,
            } => self.send_signal(execution_id, signal_name, payload).await,
            WorkflowMessage::Resume { execution_id } => self.resume_workflow(execution_id).await,
        }
    }

    /// Start a new workflow execution: the runner creates it owned by the node and runs it
    /// detached, so the id is returned while the execution is RUNNING (query it for the result).
    ///
    /// # Errors
    /// As [`WorkflowRunner::start`]; its `ShuttingDown` and `AtCapacity` become `Execution`.
    async fn start_workflow(
        &self,
        definition_id: String,
        definition_version: String,
        input: Value,
    ) -> Result<WorkflowResponse, WorkflowError> {
        let execution_id = self
            .runner
            .start(
                &self.ctx,
                &definition_id,
                &definition_version,
                input,
                HashMap::new(),
            )
            .await
            .map_err(RunnerError::into_workflow_error)?;

        Ok(WorkflowResponse::Started { execution_id })
    }

    /// Query workflow execution status
    async fn query_workflow(
        &self,
        execution_id: String,
    ) -> Result<WorkflowResponse, WorkflowError> {
        let execution = self
            .runner
            .storage()
            .get_execution(&self.ctx, &execution_id)
            .await?;

        Ok(WorkflowResponse::Status {
            status_code: execution.status,
            output: execution.output_value(),
        })
    }

    /// Cancel a workflow: the runner stops it if this node runs it, then marks it CANCELLED
    async fn cancel_workflow(
        &self,
        execution_id: String,
    ) -> Result<WorkflowResponse, WorkflowError> {
        self.runner.cancel(&self.ctx, &execution_id).await?;
        Ok(WorkflowResponse::Cancelled)
    }

    /// Send a signal to a waiting workflow
    async fn send_signal(
        &self,
        execution_id: String,
        signal_name: String,
        payload: Value,
    ) -> Result<WorkflowResponse, WorkflowError> {
        self.runner
            .storage()
            .send_signal(&self.ctx, &execution_id, &signal_name, payload)
            .await?;
        Ok(WorkflowResponse::SignalSent)
    }

    /// Resume an interrupted workflow through the runner: [`WorkflowRunner::resume`] claims the
    /// execution if its owner's heartbeat is stale and runs it detached under the runner's
    /// heartbeat, capacity and shutdown rules (decision: never inline in the actor's call, where
    /// nothing would heartbeat it, bound it or join it at shutdown). `Resumed` therefore means
    /// "resume started"; query the execution for the result. An execution whose owner is alive
    /// is refused with `ConcurrentUpdate`.
    ///
    /// # Errors
    /// As [`WorkflowRunner::resume`]; its `ShuttingDown` and `AtCapacity` become `Execution`.
    async fn resume_workflow(
        &self,
        execution_id: String,
    ) -> Result<WorkflowResponse, WorkflowError> {
        self.runner
            .resume(&self.ctx, &execution_id)
            .await
            .map_err(RunnerError::into_workflow_error)?;
        Ok(WorkflowResponse::Resumed)
    }

    /// Get actor ID
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Get workflow storage
    pub fn storage(&self) -> &Arc<dyn WorkflowStorage> {
        self.runner.storage()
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
            "node-1",
            Arc::new(SystemClock),
            RunnerConfig::default(),
        )
        .unwrap()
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

    #[tokio::test]
    async fn test_workflow_actor_creation() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        let actor = WorkflowActor::new(test_ctx(), "test-actor", runner_over(&storage))
            .await
            .unwrap();
        assert_eq!(actor.id(), "test-actor");
    }

    #[tokio::test]
    async fn test_workflow_actor_start_simple() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());

        let definition = make_workflow_definition(
            "test-workflow",
            "Test Workflow",
            "1.0",
            vec![make_step(
                "step1",
                "Step 1",
                StepType::StepTypeTask,
                json!({"action": "succeed"}),
                None,
                None,
                None,
            )
            .unwrap()],
        );
        let ctx = test_ctx();
        storage.save_definition(&ctx, &definition).await.unwrap();

        let actor = WorkflowActor::new(ctx, "test-actor", runner_over(&storage))
            .await
            .unwrap();

        let msg = WorkflowMessage::Start {
            definition_id: "test-workflow".to_string(),
            definition_version: "1.0".to_string(),
            input: json!({}),
        };

        let response = actor.handle_message(msg).await.unwrap();

        match response {
            WorkflowResponse::Started { execution_id } => {
                assert!(!execution_id.is_empty());
                // The start is detached: the run finishes on its own
                wait_until_final(&storage, &execution_id).await;

                let execution = storage
                    .get_execution(&test_ctx(), &execution_id)
                    .await
                    .unwrap();
                assert_eq!(
                    execution.execution_status(),
                    ExecutionStatus::ExecutionStatusCompleted
                );
            }
            _ => panic!("Expected Started response"),
        }
    }

    #[tokio::test]
    async fn test_workflow_actor_query() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());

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
        let ctx = test_ctx();
        storage.save_definition(&ctx, &definition).await.unwrap();

        let actor = WorkflowActor::new(ctx, "test-actor", runner_over(&storage))
            .await
            .unwrap();

        let start_msg = WorkflowMessage::Start {
            definition_id: "test-workflow".to_string(),
            definition_version: "1.0".to_string(),
            input: json!({}),
        };

        let start_response = actor.handle_message(start_msg).await.unwrap();

        if let WorkflowResponse::Started { execution_id } = start_response {
            wait_until_final(&storage, &execution_id).await;
            let query_msg = WorkflowMessage::Query { execution_id };
            let query_response = actor.handle_message(query_msg).await.unwrap();

            match query_response {
                WorkflowResponse::Status {
                    status_code,
                    output,
                } => {
                    assert_eq!(
                        ExecutionStatus::try_from(status_code).unwrap(),
                        ExecutionStatus::ExecutionStatusCompleted
                    );
                    assert!(output.is_some());
                }
                _ => panic!("Expected Status response"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_actor_cancel() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());

        let definition = make_workflow_definition(
            "test-workflow",
            "Test Workflow",
            "1.0",
            vec![make_step(
                "step1",
                "Step 1",
                StepType::StepTypeTask,
                json!({"action": "succeed"}),
                None,
                None,
                None,
            )
            .unwrap()],
        );
        let ctx = test_ctx();
        storage.save_definition(&ctx, &definition).await.unwrap();

        let actor = WorkflowActor::new(ctx, "test-actor", runner_over(&storage))
            .await
            .unwrap();

        let start_msg = WorkflowMessage::Start {
            definition_id: "test-workflow".to_string(),
            definition_version: "1.0".to_string(),
            input: json!({}),
        };

        // Once the detached run finished the execution is final: a finished execution cannot
        // be cancelled (the storage never rewrites a final status)
        let WorkflowResponse::Started { execution_id: finished } =
            actor.handle_message(start_msg).await.unwrap()
        else {
            panic!("Expected Started response");
        };
        wait_until_final(&storage, &finished).await;
        let refused = actor
            .handle_message(WorkflowMessage::Cancel {
                execution_id: finished.clone(),
            })
            .await;
        assert!(matches!(refused, Err(WorkflowError::ConcurrentUpdate(_))), "{refused:?}");
        let unchanged = storage.get_execution(&test_ctx(), &finished).await.unwrap();
        assert_eq!(unchanged.execution_status(), ExecutionStatus::ExecutionStatusCompleted);

        // An unfinished execution is cancelled
        let running = storage
            .create_execution(&test_ctx(), "test-workflow", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
        let cancel_response = actor
            .handle_message(WorkflowMessage::Cancel {
                execution_id: running.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(cancel_response, WorkflowResponse::Cancelled));
        let cancelled = storage.get_execution(&test_ctx(), &running).await.unwrap();
        assert_eq!(cancelled.execution_status(), ExecutionStatus::ExecutionStatusCancelled);
    }

    #[tokio::test]
    async fn test_workflow_actor_signal() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());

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
        let ctx = test_ctx();
        storage.save_definition(&ctx, &definition).await.unwrap();

        let actor = WorkflowActor::new(ctx, "test-actor", runner_over(&storage))
            .await
            .unwrap();

        let execution_id = storage
            .create_execution(
                &test_ctx(),
                "signal-workflow",
                "1.0",
                json!({}),
                HashMap::new(),
            )
            .await
            .unwrap();

        let signal_msg = WorkflowMessage::Signal {
            execution_id: execution_id.clone(),
            signal_name: "approval".to_string(),
            payload: json!({"approved": true}),
        };

        let signal_response = actor.handle_message(signal_msg).await.unwrap();

        match signal_response {
            WorkflowResponse::SignalSent => {
                let signal = storage
                    .check_signal(&test_ctx(), &execution_id, "approval")
                    .await
                    .unwrap();
                assert!(signal.is_some());
            }
            _ => panic!("Expected SignalSent response"),
        }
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
        storage.save_definition(&test_ctx(), &definition).await.unwrap();
    }

    #[tokio::test]
    async fn the_actor_starts_through_the_runner_and_cancel_stops_the_live_run() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowActor::new(test_ctx(), "test-actor", runner.clone())
            .await
            .unwrap();

        let WorkflowResponse::Started { execution_id } = actor
            .handle_message(WorkflowMessage::Start {
                definition_id: "parked".to_string(),
                definition_version: "1.0".to_string(),
                input: json!({}),
            })
            .await
            .unwrap()
        else {
            panic!("Expected Started response");
        };
        // The start returned while the run is live and owned by the runner's node
        assert_eq!(runner.live_runs(), 1);
        let status = runner.status(&test_ctx(), &execution_id).await.unwrap();
        assert!(status.running_here);
        assert_eq!(status.execution.node_id, "node-1");

        let cancelled = actor
            .handle_message(WorkflowMessage::Cancel {
                execution_id: execution_id.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(cancelled, WorkflowResponse::Cancelled));
        // Cancel joined the task before it returned
        assert_eq!(runner.live_runs(), 0);
        let stored = storage.get_execution(&test_ctx(), &execution_id).await.unwrap();
        assert_eq!(stored.execution_status(), ExecutionStatus::ExecutionStatusCancelled);
    }

    #[tokio::test]
    async fn a_start_after_the_runner_closed_is_an_execution_error() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowActor::new(test_ctx(), "test-actor", runner.clone())
            .await
            .unwrap();
        runner.close().await;

        let refused = actor
            .handle_message(WorkflowMessage::Start {
                definition_id: "parked".to_string(),
                definition_version: "1.0".to_string(),
                input: json!({}),
            })
            .await;
        assert!(matches!(refused, Err(WorkflowError::Execution(_))), "{refused:?}");
        assert_eq!(runner.live_runs(), 0);
    }

    /// A RUNNING execution of `parked:1.0` owned by `owner`.
    async fn running_execution_of(storage: &Arc<dyn WorkflowStorage>, owner: &str) -> String {
        let id = storage
            .create_execution_with_node(&test_ctx(), "parked", "1.0", json!({}), HashMap::new(), Some(owner))
            .await
            .unwrap();
        let running = ExecutionStatus::ExecutionStatusRunning;
        storage.update_execution_status(&test_ctx(), &id, running).await.unwrap();
        id
    }

    #[tokio::test]
    async fn resume_goes_through_the_runner_and_is_joined_at_shutdown() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowActor::new(test_ctx(), "test-actor", runner.clone()).await.unwrap();
        // The owner died: its release leaves the execution stale
        let id = running_execution_of(&storage, "dead-node").await;
        storage.release_ownership(&test_ctx(), "dead-node").await.unwrap();

        let resumed = actor
            .handle_message(WorkflowMessage::Resume { execution_id: id.clone() })
            .await
            .unwrap();

        assert!(matches!(resumed, WorkflowResponse::Resumed));
        // Claimed by this node and live in the runner (not run inline in the call)
        assert_eq!(runner.live_runs(), 1);
        let status = runner.status(&test_ctx(), &id).await.unwrap();
        assert!(status.running_here);
        assert_eq!(status.execution.node_id, "node-1");
        // A second resume of the same execution is refused while it runs
        let again = actor.handle_message(WorkflowMessage::Resume { execution_id: id.clone() }).await;
        assert!(matches!(again, Err(WorkflowError::ConcurrentUpdate(_))), "{again:?}");
        // The shutdown joins it and releases it
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        let report = runner.stop_and_release(deadline).await;
        assert!(report.is_complete(), "{report:?}");
        assert_eq!((report.runs_stopped, report.released), (1, 1));
        assert_eq!(runner.live_runs(), 0);
    }

    #[tokio::test]
    async fn resume_of_an_execution_whose_owner_is_alive_is_refused() {
        let storage: Arc<dyn WorkflowStorage> =
            Arc::new(SqlWorkflowStorage::new_in_memory().await.unwrap());
        parked_workflow(&storage).await;
        let runner = runner_over(&storage);
        let actor = WorkflowActor::new(test_ctx(), "test-actor", runner.clone()).await.unwrap();
        let id = running_execution_of(&storage, "peer").await;
        storage.update_heartbeat(&test_ctx(), &id, "peer").await.unwrap();

        let refused = actor.handle_message(WorkflowMessage::Resume { execution_id: id }).await;

        assert!(matches!(refused, Err(WorkflowError::ConcurrentUpdate(_))), "{refused:?}");
        assert_eq!(runner.live_runs(), 0);
    }
}
