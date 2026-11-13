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

//! Error types of the typed references.

/// Error type for GenServer operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum GenServerError {
    /// Serialization/deserialization error
    #[error("GenServer serialization error: {0}")]
    Serialization(String),

    /// Call (request-reply) error
    #[error("GenServer call error: {0}")]
    Call(String),

    /// Cast (fire-and-forget) error
    #[error("GenServer cast error: {0}")]
    Cast(String),

    /// Spawn error
    #[error("GenServer spawn error: {0}")]
    Spawn(String),
}

impl GenServerError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::GenServerErrorCode {
        use plexspaces_proto::actor::v1::GenServerErrorCode;
        match self {
            GenServerError::Serialization(_) => GenServerErrorCode::GenServerErrorSerialization,
            GenServerError::Call(_) => GenServerErrorCode::GenServerErrorCall,
            GenServerError::Cast(_) => GenServerErrorCode::GenServerErrorCast,
            GenServerError::Spawn(_) => GenServerErrorCode::GenServerErrorSpawn,
        }
    }
}

/// Error type for FSM operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum FsmError {
    /// Serialization/deserialization error
    #[error("FSM serialization error: {0}")]
    Serialization(String),

    /// State transition error
    #[error("FSM transition error: {0}")]
    Transition(String),

    /// Query error
    #[error("FSM query error: {0}")]
    Query(String),

    /// Spawn error
    #[error("FSM spawn error: {0}")]
    Spawn(String),
}

impl FsmError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::FsmErrorCode {
        use plexspaces_proto::actor::v1::FsmErrorCode;
        match self {
            FsmError::Serialization(_) => FsmErrorCode::FsmErrorSerialization,
            FsmError::Transition(_) => FsmErrorCode::FsmErrorTransition,
            FsmError::Query(_) => FsmErrorCode::FsmErrorQuery,
            FsmError::Spawn(_) => FsmErrorCode::FsmErrorSpawn,
        }
    }
}

/// Error type for event operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum EventError {
    /// Serialization error
    #[error("Event serialization error: {0}")]
    Serialization(String),

    /// Event emission error
    #[error("Event emit error: {0}")]
    Emit(String),

    /// Spawn error
    #[error("Event spawn error: {0}")]
    Spawn(String),
}

impl EventError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::EventErrorCode {
        use plexspaces_proto::actor::v1::EventErrorCode;
        match self {
            EventError::Serialization(_) => EventErrorCode::EventErrorSerialization,
            EventError::Emit(_) => EventErrorCode::EventErrorEmit,
            EventError::Spawn(_) => EventErrorCode::EventErrorSpawn,
        }
    }
}

/// Error type for workflow operations.
///
/// Provides detailed error categorization for workflow execution.
#[derive(Debug, Clone, thiserror::Error)]
pub enum WorkflowRefError {
    /// Serialization/deserialization error
    #[error("Workflow serialization error: {0}")]
    Serialization(String),

    /// Workflow execution error
    #[error("Workflow execution error: {0}")]
    Execution(String),

    /// Spawn error
    #[error("Workflow spawn error: {0}")]
    Spawn(String),
}

impl WorkflowRefError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::WorkflowRefErrorCode {
        use plexspaces_proto::actor::v1::WorkflowRefErrorCode;
        match self {
            WorkflowRefError::Serialization(_) => {
                WorkflowRefErrorCode::WorkflowRefErrorSerialization
            }
            WorkflowRefError::Execution(_) => WorkflowRefErrorCode::WorkflowRefErrorExecution,
            WorkflowRefError::Spawn(_) => WorkflowRefErrorCode::WorkflowRefErrorSpawn,
        }
    }
}
