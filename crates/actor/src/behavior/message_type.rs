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

/// Message types for routing
/// These correspond to different handling patterns in Erlang/OTP:
/// - Call: Synchronous request expecting a reply (gen_server:call)
/// - Cast: Asynchronous message with no reply expected (gen_server:cast)
/// - Info: System or timeout messages (handle_info)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageType {
    /// Synchronous call (expects reply)
    Call,
    /// Asynchronous cast (fire-and-forget)
    Cast,
    /// System info message
    Info,
    /// Workflow run command
    WorkflowRun,
    /// Workflow signal
    WorkflowSignal(String),
    /// Workflow query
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

/// Extension trait to add message_type() method to mailbox::Message
pub trait MessageTypeExt {
    /// Get message type for routing
    fn message_type(&self) -> MessageType;
}

impl MessageTypeExt for Message {
    fn message_type(&self) -> MessageType {
        // Extract from message_type field or headers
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
            s if s.starts_with("workflow_signal:") => {
                let name = s.strip_prefix("workflow_signal:").unwrap();
                MessageType::WorkflowSignal(name.to_string())
            }
            s if s.starts_with("workflow_query:") => {
                let name = s.strip_prefix("workflow_query:").unwrap();
                MessageType::WorkflowQuery(name.to_string())
            }
            _ => MessageType::Cast,
        }
    }
}
