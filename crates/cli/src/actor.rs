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

//! Actor management commands
//!
//! ## Purpose
//! - `invoke` - Send message to actor
//!
//! Actors are created by deploying an application (`plexspaces deploy`).

use anyhow::{Context, Result};
use plexspaces_proto::v1::actor::{actor_service_client::ActorServiceClient, SendMessageRequest};

/// Invoke an actor (like AWS Lambda invoke)
pub async fn invoke(node_addr: &str, actor_id: &str, payload: &str) -> Result<()> {
    let channel = crate::node_channel::connect(node_addr).await?;

    let mut actor_client = ActorServiceClient::new(channel);

    println!("📨 Sending message to actor: {}", actor_id);

    let request = SendMessageRequest {
        namespace: String::new(),
        actor_type: actor_id.to_string(),
        http_method: "POST".to_string(),
        payload: payload.as_bytes().to_vec(),
        headers: Default::default(),
        query_params: Default::default(),
        path: String::new(),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "command".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
        ..Default::default()
    };

    let _response = actor_client
        .send_message(tonic::Request::new(request))
        .await
        .context("Failed to send message")?;

    println!("✅ Message sent successfully");

    Ok(())
}
