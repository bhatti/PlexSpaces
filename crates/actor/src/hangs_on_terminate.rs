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


//! A behavior whose cleanup never finishes, for tests of bounded and forced stops.

use tokio::sync::mpsc::UnboundedSender;

use crate::{Actor, ActorContext, ActorError, BehaviorError, BehaviorType, ExitReason};

/// An actor whose `terminate` never returns, so its stop can only end by force. With
/// [`Self::reporting`] it also signals when the cleanup has started, so a test waits for that
/// instead of guessing.
pub struct HangsOnTerminate(Option<UnboundedSender<()>>);

impl HangsOnTerminate {
    /// A hanging actor that reports nothing.
    pub fn silent() -> Self {
        Self(None)
    }

    /// A hanging actor that sends one `()` on `entered` when its cleanup starts.
    pub fn reporting(entered: UnboundedSender<()>) -> Self {
        Self(Some(entered))
    }
}

#[async_trait::async_trait]
impl Actor for HangsOnTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        if let Some(entered) = &self.0 {
            entered.send(()).ok();
        }
        std::future::pending().await
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("HangsOnTerminate".to_string())
    }
}
