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

//! How a task step runs
//!
//! The executor records and retries task steps; a [`StepDispatcher`] runs one attempt. The
//! production dispatcher, [`ActorStepDispatcher`], sends the step to an actor and uses the
//! reply as the step output. The executor holds an `Arc<dyn StepDispatcher>` (see `WorkflowExecutor::new`). Tests of the
//! executor inject a fake; `simulated::SimulatedStepDispatcher` (feature `test-support`) runs
//! the `action` steps the workflow tests use.
//!
//! ## Message convention
//! The step config is a [`TaskStepConfig`] (`actor`, `method`, `timeout_ms`). The actor gets a
//! `call` message whose JSON payload is
//! `{"action": <method>, "input": <step input>, "idempotency_key": "<execution>:<step>"}`.
//! The key is the same for every attempt of a step, so a handler can drop a redelivery; it is
//! the handler's duty to do so, delivery is at-least-once.
//!
//! ## Failure classes
//! `StepFailed` and `TargetUnavailable` are retried per the step's retry policy;
//! `InvalidStep` never is.

use async_trait::async_trait;
use plexspaces_actor::{ActorService, RequestContext};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::workflow::v1::StepDispatchErrorCode;
pub use plexspaces_proto::workflow::v1::TaskStepConfig;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::executor::WorkflowExecutor;
use crate::types::Step;

/// The wait for a reply when the step config sets no `timeout_ms`.
const DEFAULT_TASK_TIMEOUT_MS: u64 = 30_000;

/// The `message_type` of the reply a GenServer sends when its handler failed.
const ERROR_REPLY_TYPE: &str = "error_reply";

/// One attempt of a task step.
#[derive(Debug, Clone, Copy)]
pub struct StepCall<'a> {
    /// The execution the step belongs to.
    pub execution_id: &'a str,
    /// The step to run (a branch or item of a parallel or map step is a step of its own).
    pub step: &'a Step,
    /// The output of the previous step, or the execution input for the first.
    pub input: &'a Value,
    /// 1-based attempt number; it keeps counting across a resume.
    pub attempt: u32,
}

/// Why a [`StepDispatcher`] did not produce an output.
///
/// The executor retries on the kind: see the module docs.
#[derive(Debug, thiserror::Error)]
pub enum StepDispatchError {
    /// The step ran and failed, for example the actor answered with an error.
    #[error("{0}")]
    StepFailed(String),

    /// The target could not be reached: it does not exist, is unavailable or did not answer in
    /// time.
    #[error("{0}")]
    TargetUnavailable(String),

    /// The step is not runnable as configured; a retry fails the same way.
    #[error("{0}")]
    InvalidStep(String),
}

impl StepDispatchError {
    /// The proto code of the failure.
    pub fn code(&self) -> StepDispatchErrorCode {
        match self {
            Self::StepFailed(_) => StepDispatchErrorCode::StepDispatchErrorCodeStepFailed,
            Self::TargetUnavailable(_) => {
                StepDispatchErrorCode::StepDispatchErrorCodeTargetUnavailable
            }
            Self::InvalidStep(_) => StepDispatchErrorCode::StepDispatchErrorCodeInvalidStep,
        }
    }
}

/// Runs one attempt of a task step.
///
/// The seam between the executor (history, retries) and whatever runs the step.
///
/// Decision: a trait owned by the workflow crate, implemented over the actor service by
/// [`ActorStepDispatcher`]. Rejected: calling an `ActorRef` from the executor (it would tie
/// the crate to actor routing and make the executor untestable without a node).
#[async_trait]
pub trait StepDispatcher: Send + Sync {
    /// Runs the attempt in the workflow's own tenant and namespace (`ctx`) and returns the step
    /// output.
    async fn dispatch(
        &self,
        ctx: &RequestContext,
        call: StepCall<'_>,
    ) -> Result<Value, StepDispatchError>;
}

/// Reads the config of a task step that an [`ActorStepDispatcher`] runs.
pub trait TaskStepConfigExt: Sized {
    /// Parses the config of a step.
    ///
    /// # Errors
    /// `InvalidStep` if `actor` or `method` is missing, empty or not a string, or `timeout_ms`
    /// is not a non-negative whole number.
    fn from_value(config: &Value) -> Result<Self, StepDispatchError>;

    /// How long to wait for the reply.
    fn timeout(&self) -> Duration;
}

impl TaskStepConfigExt for TaskStepConfig {
    fn from_value(config: &Value) -> Result<Self, StepDispatchError> {
        let timeout_ms = match config.get("timeout_ms") {
            None | Some(Value::Null) => 0,
            Some(value) => WorkflowExecutor::json_as_u64(value).ok_or_else(|| {
                StepDispatchError::InvalidStep(
                    "'timeout_ms' must be a non-negative whole number".to_string(),
                )
            })?,
        };
        Ok(Self {
            actor: required_string(config, "actor")?,
            method: required_string(config, "method")?,
            timeout_ms,
        })
    }

    fn timeout(&self) -> Duration {
        match self.timeout_ms {
            0 => Duration::from_millis(DEFAULT_TASK_TIMEOUT_MS),
            ms => Duration::from_millis(ms),
        }
    }
}

/// The non-empty string at `key` of a step config.
fn required_string(config: &Value, key: &str) -> Result<String, StepDispatchError> {
    match config.get(key).and_then(Value::as_str) {
        Some(text) if !text.is_empty() => Ok(text.to_string()),
        _ => Err(StepDispatchError::InvalidStep(format!(
            "A task step needs a non-empty string '{key}' in its config"
        ))),
    }
}

/// Runs a task step by calling an actor.
///
/// The actor named in the step config handles the call and its reply is the step output. Built
/// over the node's [`ActorService`], so the call routes like any other (local registry or remote
/// node) and runs in the caller's tenant and namespace.
///
/// ```rust,ignore
/// let dispatcher = ActorStepDispatcher::new(actor_service);
/// let executor = WorkflowExecutor::new(storage, Arc::new(dispatcher));
/// ```
pub struct ActorStepDispatcher {
    actor_service: Arc<dyn ActorService>,
}

impl ActorStepDispatcher {
    /// A dispatcher that calls actors through `actor_service`.
    pub fn new(actor_service: Arc<dyn ActorService>) -> Self {
        Self { actor_service }
    }

    /// The call message for `call`; the payload is built from the parsed config, never from the
    /// raw one, so an unrelated config key cannot reach the actor.
    fn call_message(
        config: &TaskStepConfig,
        call: &StepCall<'_>,
    ) -> Result<Message, StepDispatchError> {
        let payload = json!({
            "action": config.method,
            "input": call.input,
            "idempotency_key": format!("{}:{}", call.execution_id, call.step.id),
        });
        let payload = serde_json::to_vec(&payload).map_err(|e| {
            StepDispatchError::StepFailed(format!("The step input cannot be encoded: {e}"))
        })?;
        Ok(Message {
            id: ulid::Ulid::new().to_string(),
            message_type: "call".to_string(),
            payload,
            ..Default::default()
        })
    }

    /// The step output carried by an actor's reply.
    fn step_output(reply: Message) -> Result<Value, StepDispatchError> {
        let body = serde_json::from_slice::<Value>(&reply.payload);
        if reply.message_type == ERROR_REPLY_TYPE {
            let text = body
                .ok()
                .and_then(|body| {
                    body.get("error")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "The actor answered with an error".to_string());
            return Err(StepDispatchError::StepFailed(text));
        }
        body.map_err(|e| {
            StepDispatchError::StepFailed(format!("The actor's reply is not JSON: {e}"))
        })
    }

    /// Classifies the failure of `send_and_wait`.
    ///
    /// The local route reports a `tonic::Status` (see `ActorServiceImpl::ask_local_actor`);
    /// other routes report a text, which cannot be classified and is a step failure.
    fn send_error(error: Box<dyn std::error::Error + Send + Sync>) -> StepDispatchError {
        use tonic::Code;
        match error.downcast::<tonic::Status>() {
            Ok(status) => {
                let text = status.message().to_string();
                match status.code() {
                    Code::NotFound
                    | Code::Unavailable
                    | Code::DeadlineExceeded
                    | Code::ResourceExhausted
                    | Code::Aborted => StepDispatchError::TargetUnavailable(text),
                    _ => StepDispatchError::StepFailed(text),
                }
            }
            Err(other) => StepDispatchError::StepFailed(other.to_string()),
        }
    }
}

#[async_trait]
impl StepDispatcher for ActorStepDispatcher {
    async fn dispatch(
        &self,
        ctx: &RequestContext,
        call: StepCall<'_>,
    ) -> Result<Value, StepDispatchError> {
        let config = TaskStepConfig::from_value(&crate::step_config_value(call.step))?;
        let message = Self::call_message(&config, &call)?;
        let reply = self
            .actor_service
            .send_and_wait(ctx, &config.actor, message, Some(config.timeout()))
            .await
            .map_err(Self::send_error)?;
        Self::step_output(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::definition_codec::make_step;
    use crate::types::*;
    use plexspaces_actor::actor_context::ActorSendError;
    use plexspaces_actor::{RequestContextExt, SpawnedActorRef};
    use plexspaces_proto::actor::v1::ActorSpawnSpec;
    use std::sync::Mutex;

    type BoxError = Box<dyn std::error::Error + Send + Sync>;

    /// What the fake saw of one `send_and_wait`.
    struct Seen {
        tenant: String,
        namespace: String,
        actor_id: String,
        message: Message,
        timeout: Option<Duration>,
    }

    /// An actor service that records the call and answers with a programmed result.
    struct FakeActorService {
        answer: Mutex<Option<Result<Message, BoxError>>>,
        seen: Mutex<Vec<Seen>>,
    }

    impl FakeActorService {
        fn answering(answer: Result<Message, BoxError>) -> Arc<Self> {
            Arc::new(Self {
                answer: Mutex::new(Some(answer)),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl ActorService for FakeActorService {
        async fn send(
            &self,
            _: &RequestContext,
            _: &str,
            _: Message,
        ) -> Result<String, ActorSendError> {
            Err(ActorSendError::Failed("send is not used".into()))
        }

        async fn send_and_wait(
            &self,
            ctx: &RequestContext,
            actor_id: &str,
            message: Message,
            timeout: Option<Duration>,
        ) -> Result<Message, BoxError> {
            self.seen.lock().unwrap().push(Seen {
                tenant: ctx.tenant_id().to_string(),
                namespace: ctx.namespace().to_string(),
                actor_id: actor_id.to_string(),
                message,
                timeout,
            });
            self.answer
                .lock()
                .unwrap()
                .take()
                .expect("one call per fake")
        }

        async fn spawn_actor(
            &self,
            _: &RequestContext,
            _: &ActorSpawnSpec,
        ) -> Result<SpawnedActorRef, BoxError> {
            Err("spawn is not used".into())
        }
    }

    fn ctx() -> RequestContext {
        RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string())
    }

    fn reply(message_type: &str, body: Value) -> Message {
        Message {
            message_type: message_type.to_string(),
            payload: serde_json::to_vec(&body).unwrap(),
            ..Default::default()
        }
    }

    fn task(config: Value) -> Step {
        make_step(
            "charge",
            "Charge".to_string(),
            StepType::StepTypeTask,
            config,
            None,
            None,
            None,
        )
        .unwrap()
    }

    async fn run(
        service: &Arc<FakeActorService>,
        config: Value,
    ) -> Result<Value, StepDispatchError> {
        let step = task(config);
        let input = json!({ "amount": 5 });
        let call = StepCall {
            execution_id: "exec-1",
            step: &step,
            input: &input,
            attempt: 1,
        };
        ActorStepDispatcher::new(service.clone())
            .dispatch(&ctx(), call)
            .await
    }

    fn actor_config() -> Value {
        json!({ "actor": "payments//gen_server::ns-a@node-1", "method": "charge" })
    }

    #[test]
    fn test_error_codes() {
        use StepDispatchErrorCode as Code;
        assert_eq!(
            StepDispatchError::StepFailed("x".into()).code(),
            Code::StepDispatchErrorCodeStepFailed
        );
        assert_eq!(
            StepDispatchError::TargetUnavailable("x".into()).code(),
            Code::StepDispatchErrorCodeTargetUnavailable
        );
        assert_eq!(
            StepDispatchError::InvalidStep("x".into()).code(),
            Code::StepDispatchErrorCodeInvalidStep
        );
    }

    #[test]
    fn test_error_text_is_the_message() {
        assert_eq!(
            StepDispatchError::StepFailed("boom".into()).to_string(),
            "boom"
        );
    }

    #[test]
    fn test_config_reads_actor_method_and_timeout() {
        let config = TaskStepConfig::from_value(
            &json!({ "actor": "a", "method": "m", "timeout_ms": 250, "other": true }),
        )
        .unwrap();
        assert_eq!(config.actor, "a");
        assert_eq!(config.method, "m");
        assert_eq!(config.timeout(), Duration::from_millis(250));
    }

    #[test]
    fn test_config_timeout_defaults_to_thirty_seconds() {
        let config = TaskStepConfig::from_value(&json!({ "actor": "a", "method": "m" })).unwrap();
        assert_eq!(config.timeout(), Duration::from_secs(30));
        let zero =
            TaskStepConfig::from_value(&json!({ "actor": "a", "method": "m", "timeout_ms": 0 }))
                .unwrap();
        assert_eq!(zero.timeout(), Duration::from_secs(30));
    }

    #[test]
    fn test_config_rejects_missing_empty_and_mistyped_fields() {
        let invalid = [
            json!({ "method": "m" }),
            json!({ "actor": "a" }),
            json!({ "actor": "", "method": "m" }),
            json!({ "actor": "a", "method": "" }),
            json!({ "actor": 7, "method": "m" }),
            json!({ "actor": "a", "method": ["m"] }),
            json!({ "actor": "a", "method": "m", "timeout_ms": "soon" }),
            json!({ "actor": "a", "method": "m", "timeout_ms": -5 }),
            json!({ "actor": "a", "method": "m", "timeout_ms": 1.5 }),
            json!({}),
        ];
        for config in invalid {
            assert!(
                matches!(
                    TaskStepConfig::from_value(&config),
                    Err(StepDispatchError::InvalidStep(_))
                ),
                "{config} must be an invalid step"
            );
        }
    }

    #[tokio::test]
    async fn test_dispatch_sends_a_call_with_action_input_and_idempotency_key() {
        let service = FakeActorService::answering(Ok(reply("reply", json!({ "ok": true }))));
        let mut config = actor_config();
        config["timeout_ms"] = json!(1500);
        config["extra"] = json!("must not reach the actor");

        let output = run(&service, config).await.unwrap();

        assert_eq!(output, json!({ "ok": true }));
        let seen = service.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let seen = &seen[0];
        assert_eq!(seen.actor_id, "payments//gen_server::ns-a@node-1");
        assert_eq!(seen.timeout, Some(Duration::from_millis(1500)));
        assert_eq!(seen.message.message_type, "call");
        assert!(ulid::Ulid::from_string(&seen.message.id).is_ok());
        let payload: Value = serde_json::from_slice(&seen.message.payload).unwrap();
        assert_eq!(
            payload,
            json!({
                "action": "charge",
                "input": { "amount": 5 },
                "idempotency_key": "exec-1:charge",
            })
        );
    }

    #[tokio::test]
    async fn test_dispatch_runs_in_the_callers_tenant_and_namespace() {
        let service = FakeActorService::answering(Ok(reply("reply", json!(1))));
        run(&service, actor_config()).await.unwrap();
        let seen = service.seen.lock().unwrap();
        assert_eq!(
            (seen[0].tenant.as_str(), seen[0].namespace.as_str()),
            ("tenant-a", "ns-a")
        );
    }

    #[tokio::test]
    async fn test_dispatch_uses_the_default_timeout_without_one_in_the_config() {
        let service = FakeActorService::answering(Ok(reply("reply", json!(1))));
        run(&service, actor_config()).await.unwrap();
        assert_eq!(
            service.seen.lock().unwrap()[0].timeout,
            Some(Duration::from_secs(30))
        );
    }

    #[tokio::test]
    async fn test_invalid_config_sends_nothing() {
        let service = FakeActorService::answering(Ok(reply("reply", json!(1))));
        let error = run(&service, json!({ "method": "charge" }))
            .await
            .unwrap_err();
        assert!(matches!(error, StepDispatchError::InvalidStep(_)));
        assert!(service.seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_error_reply_is_a_step_failure_with_the_actors_text() {
        let service = FakeActorService::answering(Ok(reply(
            "error_reply",
            json!({ "error": "card declined", "success": false }),
        )));
        let error = run(&service, actor_config()).await.unwrap_err();
        assert!(matches!(&error, StepDispatchError::StepFailed(text) if text == "card declined"));
    }

    #[tokio::test]
    async fn test_error_reply_without_a_text_is_still_a_step_failure() {
        let service = FakeActorService::answering(Ok(Message {
            message_type: "error_reply".to_string(),
            payload: b"not json".to_vec(),
            ..Default::default()
        }));
        let error = run(&service, actor_config()).await.unwrap_err();
        assert!(matches!(error, StepDispatchError::StepFailed(_)));
    }

    #[tokio::test]
    async fn test_a_reply_that_is_not_json_is_a_step_failure() {
        let service = FakeActorService::answering(Ok(Message {
            message_type: "reply".to_string(),
            payload: b"\xff\xfe".to_vec(),
            ..Default::default()
        }));
        let error = run(&service, actor_config()).await.unwrap_err();
        assert!(matches!(error, StepDispatchError::StepFailed(_)));
    }

    #[tokio::test]
    async fn test_send_failures_are_classified_by_status_code() {
        use tonic::Status;
        let cases: [(Status, bool); 7] = [
            (Status::not_found("gone"), true),
            (Status::unavailable("down"), true),
            (Status::deadline_exceeded("late"), true),
            (Status::resource_exhausted("full"), true),
            (Status::aborted("busy"), true),
            (Status::permission_denied("no"), false),
            (Status::internal("bug"), false),
        ];
        for (status, unavailable) in cases {
            let code = status.code();
            let service = FakeActorService::answering(Err(Box::new(status)));
            let error = run(&service, actor_config()).await.unwrap_err();
            assert_eq!(
                matches!(error, StepDispatchError::TargetUnavailable(_)),
                unavailable,
                "{code:?}"
            );
            assert!(unavailable || matches!(error, StepDispatchError::StepFailed(_)));
        }
    }

    #[tokio::test]
    async fn test_an_untyped_send_failure_is_a_step_failure_with_its_text() {
        let service = FakeActorService::answering(Err("No response received".into()));
        let error = run(&service, actor_config()).await.unwrap_err();
        assert!(
            matches!(&error, StepDispatchError::StepFailed(text) if text == "No response received")
        );
    }
}
