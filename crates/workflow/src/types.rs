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

//! Workflow type definitions
//!
//! ## Purpose
//! Core types for workflow orchestration following proto-first design.
//! All data models are defined in `workflow.proto` — this module re-exports
//! the proto-generated types as the canonical types and adds extension traits
//! for SQL string serialization.
//!
//! ## Proto-First Design
//! See `proto/plexspaces/v1/workflow.proto` for the source of truth.

// Re-export proto-generated types as the canonical types
pub use plexspaces_proto::workflow::v1::{
    ExecutionStatus, Step, StepExecution, StepStatus, StepType, WorkflowDefinition,
    WorkflowExecution,
};
pub use plexspaces_proto::common::v1::RetryPolicy;
use plexspaces_proto::json_value::{check_json, json_to_prost_value, prost_value_to_json};

// Re-export proto-generated error enum
pub use plexspaces_proto::workflow::v1::WorkflowError as WorkflowErrorProto;

/// Extension trait for WorkflowExecution — ergonomic status and input access
pub trait WorkflowExecutionExt {
    /// Get the execution status as the proto enum variant
    fn execution_status(&self) -> ExecutionStatus;
    /// Get the input as serde_json Value; `None` if it was never set
    fn input_value(&self) -> Option<serde_json::Value>;
}

impl WorkflowExecutionExt for WorkflowExecution {
    fn execution_status(&self) -> ExecutionStatus {
        ExecutionStatus::try_from(self.status)
            .unwrap_or(ExecutionStatus::ExecutionStatusUnspecified)
    }

    fn input_value(&self) -> Option<serde_json::Value> {
        self.input.as_ref().map(prost_value_to_json)
    }
}

/// Extension trait for StepExecution — ergonomic status access
pub trait StepExecutionExt {
    /// Get the step status as the proto enum variant
    fn step_status(&self) -> StepStatus;
    /// Get output as serde_json Value
    fn output_value(&self) -> Option<serde_json::Value>;
    /// Get input as serde_json Value
    fn input_value(&self) -> Option<serde_json::Value>;
}

impl StepExecutionExt for StepExecution {
    fn step_status(&self) -> StepStatus {
        StepStatus::try_from(self.status).unwrap_or(StepStatus::StepStatusUnspecified)
    }

    fn output_value(&self) -> Option<serde_json::Value> {
        self.output.as_ref().map(prost_value_to_json)
    }

    fn input_value(&self) -> Option<serde_json::Value> {
        self.input.as_ref().map(prost_value_to_json)
    }
}

/// Extension trait for WorkflowExecution — ergonomic output access
pub trait WorkflowExecutionOutputExt {
    /// Get output as serde_json Value
    fn output_value(&self) -> Option<serde_json::Value>;
}

impl WorkflowExecutionOutputExt for WorkflowExecution {
    fn output_value(&self) -> Option<serde_json::Value> {
        self.output.as_ref().map(prost_value_to_json)
    }
}

/// Convert a serde_json::Value to a protobuf `Value`; see `plexspaces_proto::json_value`
/// for the rules. Fails with `Serialization` if an integer cannot be stored exactly in a
/// protobuf number.
pub fn json_value_to_prost_value(
    v: &serde_json::Value,
) -> Result<prost_types::Value, WorkflowError> {
    json_to_prost_value(v).map_err(|e| WorkflowError::Serialization(e.to_string()))
}

/// Fails with `Serialization` if `v` could not be converted by [`json_value_to_prost_value`].
/// Every storage write of a JSON value calls this first, so nothing is stored that reads
/// back as an error.
pub fn check_json_value(v: &serde_json::Value) -> Result<(), WorkflowError> {
    check_json(v).map_err(|e| WorkflowError::Serialization(e.to_string()))
}

/// Workflow error type (wraps proto enum for thiserror compatibility)
///
/// ## Proto-First Design
/// The proto enum (`WorkflowErrorProto`) is the wire contract. This wrapper adds:
/// - String payloads (proto enum values carry no message)
/// - `thiserror::Error` implementation for `?` ergonomics
#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    /// Storage operation failed
    #[error("Storage error: {0}")]
    Storage(String),

    /// The storage backend refused or lost the operation for a transient cause (pool exhausted,
    /// database busy or locked, serialization conflict, throttling): the same call can succeed
    /// on retry. Clients see `UNAVAILABLE`, which their retry policies already handle.
    #[error("Storage unavailable: {0}")]
    StorageUnavailable(String),

    /// Serialization/deserialization failed
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// Workflow or execution not found
    #[error("Not found: {0}")]
    NotFound(String),

    /// Invalid workflow definition
    #[error("Invalid definition: {0}")]
    InvalidDefinition(String),

    /// Execution error
    #[error("Execution error: {0}")]
    Execution(String),

    /// Concurrent update detected (optimistic locking failure)
    #[error("Concurrent update: {0}")]
    ConcurrentUpdate(String),

    /// The caller's tenant/namespace scope is missing, malformed or not allowed. Carries no
    /// detail so that the message cannot leak what the scope was checked against.
    #[error("Permission denied")]
    PermissionDenied,

    /// The node is stopping and starts no new executions (retry on another node).
    #[error("The workflow runner is shutting down and starts no new executions")]
    ShuttingDown,

    /// The node runs as many executions as its configured limit allows; the message names it.
    #[error("At capacity: {0}")]
    AtCapacity(String),
}

impl WorkflowError {
    /// Return the proto error code for this error.
    pub fn code(&self) -> WorkflowErrorProto {
        match self {
            WorkflowError::Storage(_) => WorkflowErrorProto::WorkflowErrorStorage,
            WorkflowError::StorageUnavailable(_) => {
                WorkflowErrorProto::WorkflowErrorStorageUnavailable
            }
            WorkflowError::Serialization(_) => WorkflowErrorProto::WorkflowErrorSerialization,
            WorkflowError::NotFound(_) => WorkflowErrorProto::WorkflowErrorNotFound,
            WorkflowError::InvalidDefinition(_) => {
                WorkflowErrorProto::WorkflowErrorInvalidDefinition
            }
            WorkflowError::Execution(_) => WorkflowErrorProto::WorkflowErrorExecution,
            WorkflowError::ConcurrentUpdate(_) => WorkflowErrorProto::WorkflowErrorConcurrentUpdate,
            WorkflowError::PermissionDenied => WorkflowErrorProto::WorkflowErrorPermissionDenied,
            WorkflowError::ShuttingDown => WorkflowErrorProto::WorkflowErrorShuttingDown,
            WorkflowError::AtCapacity(_) => WorkflowErrorProto::WorkflowErrorAtCapacity,
        }
    }
}

impl From<WorkflowError> for WorkflowErrorProto {
    fn from(err: WorkflowError) -> Self {
        err.code()
    }
}

impl From<WorkflowErrorProto> for WorkflowError {
    fn from(proto: WorkflowErrorProto) -> Self {
        match proto {
            WorkflowErrorProto::WorkflowErrorUnspecified => {
                WorkflowError::Execution("Unspecified error".to_string())
            }
            WorkflowErrorProto::WorkflowErrorStorage => {
                WorkflowError::Storage("Storage error".to_string())
            }
            WorkflowErrorProto::WorkflowErrorStorageUnavailable => {
                WorkflowError::StorageUnavailable("Storage unavailable".to_string())
            }
            WorkflowErrorProto::WorkflowErrorSerialization => {
                WorkflowError::Serialization("Serialization error".to_string())
            }
            WorkflowErrorProto::WorkflowErrorNotFound => {
                WorkflowError::NotFound("Not found".to_string())
            }
            WorkflowErrorProto::WorkflowErrorInvalidDefinition => {
                WorkflowError::InvalidDefinition("Invalid definition".to_string())
            }
            WorkflowErrorProto::WorkflowErrorExecution => {
                WorkflowError::Execution("Execution error".to_string())
            }
            WorkflowErrorProto::WorkflowErrorConcurrentUpdate => {
                WorkflowError::ConcurrentUpdate("Concurrent update".to_string())
            }
            WorkflowErrorProto::WorkflowErrorPermissionDenied => WorkflowError::PermissionDenied,
            WorkflowErrorProto::WorkflowErrorShuttingDown => WorkflowError::ShuttingDown,
            WorkflowErrorProto::WorkflowErrorAtCapacity => {
                WorkflowError::AtCapacity("At capacity".to_string())
            }
        }
    }
}

/// Extension trait for ExecutionStatus — needed by SQL/DDB storage for string serialization
pub trait ExecutionStatusExt {
    /// Serialize to SQL string representation
    fn as_sql_str(&self) -> &'static str;
    /// Parse from SQL string representation
    fn from_sql_str(s: &str) -> Result<ExecutionStatus, WorkflowError>;
}

impl ExecutionStatusExt for ExecutionStatus {
    fn as_sql_str(&self) -> &'static str {
        match self {
            ExecutionStatus::ExecutionStatusPending => "PENDING",
            ExecutionStatus::ExecutionStatusRunning => "RUNNING",
            ExecutionStatus::ExecutionStatusCompleted => "COMPLETED",
            ExecutionStatus::ExecutionStatusFailed => "FAILED",
            ExecutionStatus::ExecutionStatusCancelled => "CANCELLED",
            ExecutionStatus::ExecutionStatusTimedOut => "TIMED_OUT",
            ExecutionStatus::ExecutionStatusUnspecified => "UNSPECIFIED",
        }
    }

    fn from_sql_str(s: &str) -> Result<ExecutionStatus, WorkflowError> {
        match s.to_uppercase().as_str() {
            "PENDING" => Ok(ExecutionStatus::ExecutionStatusPending),
            "RUNNING" => Ok(ExecutionStatus::ExecutionStatusRunning),
            "COMPLETED" => Ok(ExecutionStatus::ExecutionStatusCompleted),
            "FAILED" => Ok(ExecutionStatus::ExecutionStatusFailed),
            "CANCELLED" => Ok(ExecutionStatus::ExecutionStatusCancelled),
            "TIMED_OUT" | "TIMEDOUT" => Ok(ExecutionStatus::ExecutionStatusTimedOut),
            _ => Err(WorkflowError::InvalidDefinition(format!(
                "Unknown status: {}",
                s
            ))),
        }
    }
}

/// Extension trait for StepStatus — needed by SQL/DDB storage for string serialization
pub trait StepStatusExt {
    /// Serialize to SQL string representation
    fn as_sql_str(&self) -> &'static str;
    /// Parse from SQL string representation
    fn from_sql_str(s: &str) -> Result<StepStatus, WorkflowError>;
}

impl StepStatusExt for StepStatus {
    fn as_sql_str(&self) -> &'static str {
        match self {
            StepStatus::StepStatusPending => "PENDING",
            StepStatus::StepStatusRunning => "RUNNING",
            StepStatus::StepStatusCompleted => "COMPLETED",
            StepStatus::StepStatusFailed => "FAILED",
            StepStatus::StepStatusRetrying => "RETRYING",
            StepStatus::StepStatusCancelled => "CANCELLED",
            StepStatus::StepStatusUnspecified => "UNSPECIFIED",
        }
    }

    fn from_sql_str(s: &str) -> Result<StepStatus, WorkflowError> {
        match s.to_uppercase().as_str() {
            "PENDING" => Ok(StepStatus::StepStatusPending),
            "RUNNING" => Ok(StepStatus::StepStatusRunning),
            "COMPLETED" => Ok(StepStatus::StepStatusCompleted),
            "FAILED" => Ok(StepStatus::StepStatusFailed),
            "RETRYING" => Ok(StepStatus::StepStatusRetrying),
            "CANCELLED" => Ok(StepStatus::StepStatusCancelled),
            _ => Err(WorkflowError::InvalidDefinition(format!(
                "Unknown step status: {}",
                s
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_execution_status_from_sql_str() {
        assert_eq!(
            ExecutionStatus::from_sql_str("PENDING").unwrap(),
            ExecutionStatus::ExecutionStatusPending
        );
        assert_eq!(
            ExecutionStatus::from_sql_str("running").unwrap(),
            ExecutionStatus::ExecutionStatusRunning
        );
        assert_eq!(
            ExecutionStatus::from_sql_str("COMPLETED").unwrap(),
            ExecutionStatus::ExecutionStatusCompleted
        );
        assert!(matches!(
            ExecutionStatus::from_sql_str("INVALID"),
            Err(WorkflowError::InvalidDefinition(m)) if m == "Unknown status: INVALID"
        ));
    }

    #[test]
    fn test_execution_status_as_sql_str() {
        assert_eq!(
            ExecutionStatus::ExecutionStatusPending.as_sql_str(),
            "PENDING"
        );
        assert_eq!(
            ExecutionStatus::ExecutionStatusRunning.as_sql_str(),
            "RUNNING"
        );
        assert_eq!(
            ExecutionStatus::ExecutionStatusCompleted.as_sql_str(),
            "COMPLETED"
        );
        assert_eq!(
            ExecutionStatus::ExecutionStatusFailed.as_sql_str(),
            "FAILED"
        );
    }

    #[test]
    fn test_step_status_all_variants() {
        assert_eq!(
            StepStatus::from_sql_str("PENDING").unwrap(),
            StepStatus::StepStatusPending
        );
        assert_eq!(
            StepStatus::from_sql_str("RUNNING").unwrap(),
            StepStatus::StepStatusRunning
        );
        assert_eq!(
            StepStatus::from_sql_str("COMPLETED").unwrap(),
            StepStatus::StepStatusCompleted
        );
        assert_eq!(
            StepStatus::from_sql_str("FAILED").unwrap(),
            StepStatus::StepStatusFailed
        );
        assert_eq!(
            StepStatus::from_sql_str("RETRYING").unwrap(),
            StepStatus::StepStatusRetrying
        );
        assert_eq!(
            StepStatus::from_sql_str("CANCELLED").unwrap(),
            StepStatus::StepStatusCancelled
        );
        assert!(matches!(
            StepStatus::from_sql_str("INVALID"),
            Err(WorkflowError::InvalidDefinition(m)) if m == "Unknown step status: INVALID"
        ));

        assert_eq!(StepStatus::StepStatusPending.as_sql_str(), "PENDING");
        assert_eq!(StepStatus::StepStatusRunning.as_sql_str(), "RUNNING");
        assert_eq!(StepStatus::StepStatusCompleted.as_sql_str(), "COMPLETED");
        assert_eq!(StepStatus::StepStatusFailed.as_sql_str(), "FAILED");
        assert_eq!(StepStatus::StepStatusRetrying.as_sql_str(), "RETRYING");
        assert_eq!(StepStatus::StepStatusCancelled.as_sql_str(), "CANCELLED");
    }

    #[test]
    fn json_conversion_rejects_inexact_integers_as_serialization_error() {
        let err = json_value_to_prost_value(&serde_json::json!({"n": i64::MAX})).unwrap_err();
        assert!(matches!(err, WorkflowError::Serialization(_)));
        let err = check_json_value(&serde_json::json!({"n": i64::MAX})).unwrap_err();
        assert!(matches!(err, WorkflowError::Serialization(_)));
        assert!(check_json_value(&serde_json::json!({"n": 1i64 << 53})).is_ok());
    }

    #[test]
    fn json_conversion_round_trips_through_ext_traits() {
        let step = StepExecution {
            input: Some(json_value_to_prost_value(&serde_json::json!([1, 2])).unwrap()),
            output: Some(json_value_to_prost_value(&serde_json::json!({"n": 3})).unwrap()),
            ..Default::default()
        };
        assert_eq!(step.input_value(), Some(serde_json::json!([1, 2])));
        assert_eq!(StepExecutionExt::output_value(&step), Some(serde_json::json!({"n": 3})));
    }

    #[test]
    fn unset_and_null_values_stay_distinguishable() {
        let unset = WorkflowExecution::default();
        assert_eq!(unset.input_value(), None);
        let null = WorkflowExecution {
            input: Some(json_value_to_prost_value(&serde_json::Value::Null).unwrap()),
            ..Default::default()
        };
        assert_eq!(null.input_value(), Some(serde_json::Value::Null));
    }

    #[test]
    fn permission_denied_has_a_fixed_message_and_round_trips_its_code() {
        let err = WorkflowError::PermissionDenied;
        assert_eq!(err.to_string(), "Permission denied");
        assert_eq!(err.code(), WorkflowErrorProto::WorkflowErrorPermissionDenied);
        assert!(matches!(
            WorkflowError::from(WorkflowErrorProto::WorkflowErrorPermissionDenied),
            WorkflowError::PermissionDenied
        ));
    }

    #[test]
    fn shutting_down_and_at_capacity_map_to_their_own_codes() {
        let shutting_down = WorkflowError::ShuttingDown;
        assert_eq!(shutting_down.code(), WorkflowErrorProto::WorkflowErrorShuttingDown);
        assert!(matches!(
            WorkflowError::from(WorkflowErrorProto::WorkflowErrorShuttingDown),
            WorkflowError::ShuttingDown
        ));
        let at_capacity = WorkflowError::AtCapacity("limit 2".into());
        assert_eq!(at_capacity.code(), WorkflowErrorProto::WorkflowErrorAtCapacity);
        assert!(at_capacity.to_string().contains("limit 2"));
        assert!(matches!(
            WorkflowError::from(WorkflowErrorProto::WorkflowErrorAtCapacity),
            WorkflowError::AtCapacity(_)
        ));
    }
}
