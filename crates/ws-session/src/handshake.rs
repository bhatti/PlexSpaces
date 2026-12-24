// SPDX-License-Identifier: AGPL-3.0-or-later
//! Opening a session: the upgrade request, registration and the keep-alive frame.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use plexspaces_proto::node::v1::{
    NodeRegistration, NodeResourceHints, NodeRole, SendHeartbeatRequest,
};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};
use prost::Message as _;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// How long registration may take before the connect fails.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(10);
/// Interval of the keep-alive heartbeat.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

/// What a session is opened with.
pub struct SessionRequest<'a> {
    /// WebSocket URL, e.g. `ws://leader:8091/ws`.
    pub ws_url: &'a str,
    /// JWT bearer token, sent as `?token=`; `None` when the leader runs without authentication.
    pub jwt_token: Option<&'a str>,
    /// The id to register; the leader assigns one when it is `None` or taken.
    pub node_id: Option<&'a str>,
    /// Tenant of the session: sent as the `x-tenant-id` upgrade header (the leader reads it only
    /// with authentication off; with it on the token names the tenant) and as a capability.
    pub tenant: &'a str,
    /// Sent as `capabilities["namespace"]`.
    pub namespace: &'a str,
}

/// An open, registered session.
pub struct Connected {
    /// The id the leader gave the session (`thin:{tenant}:{id}`).
    pub node_id: String,
    /// Send half.
    pub sink: SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>,
    /// Receive half.
    pub stream: SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
}

/// Connects, registers as a thin node and waits for the ack.
///
/// # Errors
/// The connect fails, the leader refuses the registration (its reason is in the error), or no
/// answer arrives within 10 s.
pub async fn connect(request: &SessionRequest<'_>) -> Result<Connected> {
    let url = url_with_token(request.ws_url, request.jwt_token);
    let (socket, _) =
        tokio_tungstenite::connect_async(upgrade_request(&url, request.tenant)?)
            .await
            .context("WebSocket connect failed")?;
    let (mut sink, mut stream) = socket.split();
    let requested_id = request
        .node_id
        .map_or_else(|| ulid::Ulid::new().to_string(), str::to_string);
    sink.send(Message::Binary(
        registration_frame(&requested_id, request).encode_to_vec(),
    ))
    .await
    .context("sending the registration failed")?;
    let node_id = tokio::time::timeout(REGISTRATION_TIMEOUT, registration_ack(&mut stream))
        .await
        .map_err(|_| anyhow!("registration timed out"))??;
    Ok(Connected {
        node_id,
        sink,
        stream,
    })
}

/// The URL with the token as a query parameter, percent-encoded.
fn url_with_token(url: &str, token: Option<&str>) -> String {
    let Some(token) = token else {
        return url.to_string();
    };
    let mut encoded = String::with_capacity(token.len());
    for byte in token.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}token={encoded}")
}

/// The upgrade request, naming the tenant in `x-tenant-id` when there is one.
fn upgrade_request(
    url: &str,
    tenant: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().context("invalid WebSocket URL")?;
    if !tenant.is_empty() {
        request.headers_mut().insert(
            plexspaces_common::scope_names::TENANT_HEADER,
            tenant.parse().context("tenant is not a valid header value")?,
        );
    }
    Ok(request)
}

fn registration_frame(node_id: &str, opts: &SessionRequest<'_>) -> WsFrame {
    let mut capabilities = HashMap::new();
    if !opts.tenant.is_empty() {
        capabilities.insert("tenant".to_string(), opts.tenant.to_string());
    }
    if !opts.namespace.is_empty() {
        capabilities.insert("namespace".to_string(), opts.namespace.to_string());
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    capabilities.insert("cpu_cores".to_string(), cores.to_string());
    WsFrame {
        request_id: ulid::Ulid::new().to_string(),
        payload: Some(ws_frame::Payload::NodeRegister(NodeRegistration {
            node_id: node_id.to_string(),
            capabilities,
            node_role: NodeRole::NodeRoleThin as i32,
            resource_hints: Some(NodeResourceHints {
                available_cores: cores,
                ..Default::default()
            }),
            ..Default::default()
        })),
    }
}

/// The keep-alive frame of the session of `node_id`.
pub fn heartbeat_frame(node_id: &str) -> WsFrame {
    let request_id = ulid::Ulid::new().to_string();
    WsFrame {
        request_id: request_id.clone(),
        payload: Some(ws_frame::Payload::Heartbeat(SendHeartbeatRequest {
            request_id,
            node_id: node_id.to_string(),
            capacity: None,
        })),
    }
}

/// Reads frames until the registration answer; returns the node id the session was given.
async fn registration_ack<S>(stream: &mut S) -> Result<String>
where
    S: futures::Stream<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    while let Some(message) = stream.next().await {
        let Message::Binary(bytes) = message.context("WebSocket failed during registration")?
        else {
            continue;
        };
        match WsFrame::decode(bytes.as_slice())
            .context("undecodable frame")?
            .payload
        {
            Some(ws_frame::Payload::NodeRegisterAck(ack)) if ack.success => {
                return Ok(ack.assigned_node_id)
            }
            Some(ws_frame::Payload::NodeRegisterAck(ack)) => {
                bail!("registration failed: {}", ack.error_message)
            }
            Some(ws_frame::Payload::Error(error)) => {
                bail!("registration refused: {} ({})", error.message, error.code)
            }
            _ => {}
        }
    }
    bail!("WebSocket closed during registration")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_percent_encoded_into_the_query() {
        assert_eq!(url_with_token("ws://h/ws", None), "ws://h/ws");
        assert_eq!(
            url_with_token("ws://h/ws", Some("a.b-c_d")),
            "ws://h/ws?token=a.b-c_d"
        );
        assert_eq!(
            url_with_token("ws://h/ws?x=1", Some("a b+")),
            "ws://h/ws?x=1&token=a%20b%2B"
        );
    }
}
