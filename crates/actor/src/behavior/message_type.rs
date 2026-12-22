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

//! Routing message types and their extraction from a message.

use plexspaces_proto::common::v1::Message;

/// How a message should be handled, read from its `message_type` string.
///
/// `call`, `cast` and `info` follow Erlang's `gen_server:call`, `gen_server:cast` and
/// `handle_info`; the `workflow_*` variants route to a `Workflow` actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageType {
    /// `"call"`: the caller waits for a reply.
    Call,
    /// `"cast"`: fire-and-forget.
    Cast,
    /// `"info"`: system or timeout message; also the default when no type is set.
    Info,
    /// `"workflow_run"`: start the workflow.
    WorkflowRun,
    /// `"workflow_signal:<name>"`: outside event for the workflow.
    WorkflowSignal(String),
    /// `"workflow_query:<name>"`: read-only question to the workflow.
    WorkflowQuery(String),
}

impl std::fmt::Display for MessageType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MessageType::Call => write!(f, "call"),
            MessageType::Cast => write!(f, "cast"),
            MessageType::Info => write!(f, "info"),
            MessageType::WorkflowRun => write!(f, "workflow_run"),
            MessageType::WorkflowSignal(name) => write!(f, "workflow_signal:{}", name),
            MessageType::WorkflowQuery(name) => write!(f, "workflow_query:{}", name),
        }
    }
}

/// Adds [`MessageType`] extraction to a proto `Message`.
pub trait MessageTypeExt {
    /// The type from the `message_type` field, else the `message_type` header, else `Info`;
    /// an unrecognised string counts as `Cast`.
    fn message_type(&self) -> MessageType;
}

impl MessageTypeExt for Message {
    fn message_type(&self) -> MessageType {
        let msg_type = if !self.message_type.is_empty() {
            self.message_type.as_str()
        } else if let Some(mt) = self.headers.get("message_type") {
            mt.as_str()
        } else {
            "info"
        };

        match msg_type {
            "call" => MessageType::Call,
            "cast" => MessageType::Cast,
            "info" => MessageType::Info,
            "workflow_run" => MessageType::WorkflowRun,
            other => {
                if let Some(name) = other.strip_prefix("workflow_signal:") {
                    MessageType::WorkflowSignal(name.to_string())
                } else if let Some(name) = other.strip_prefix("workflow_query:") {
                    MessageType::WorkflowQuery(name.to_string())
                } else {
                    MessageType::Cast
                }
            }
        }
    }
}
