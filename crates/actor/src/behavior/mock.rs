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

//! A behavior that records the messages it receives, for tests.

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;

use crate::{Actor, BehaviorError, BehaviorType};

/// Test behavior that stores every message it receives and replies to none.
pub struct MockBehavior {
    /// Messages received so far, in arrival order.
    pub messages_received: Vec<Message>,
}

impl Default for MockBehavior {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBehavior {
    /// Creates a behavior with no messages recorded.
    pub fn new() -> Self {
        MockBehavior {
            messages_received: Vec::new(),
        }
    }
}

#[async_trait]
impl Actor for MockBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &crate::ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        self.messages_received.push(msg);
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("Mock".to_string())
    }
}
