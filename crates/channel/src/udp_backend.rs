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

//! UDP backend for multicast pub/sub channels
//!
//! Lightweight distributed channel implementation using UDP multicast for pub/sub messaging within a cluster.
//!
//! UDP backend enables:
//! - **Pub/Sub**: Broadcast messages to all subscribers via multicast
//! - **Cluster-Based**: Nodes sharing a multicast address and port can communicate
//! - **Best-Effort**: No persistence, messages may be lost
//!
//! ## Design Decisions
//! - **Multicast**: Uses UDP multicast for pub/sub (one-to-many)
//! - **No ACK/NACK**: UDP is best-effort; `ack` and `nack` return
//!   [`ChannelError::NotSupported`]
//! - **Scope on the wire**: all scopes and channels of a cluster share one multicast group, so
//!   every datagram carries [`ChannelScope::key`] of its channel in `Message.channel`.
//!   Receivers drop datagrams for any other scope or channel and restore the plain channel
//!   name on the messages they deliver.

use crate::observability::{ChannelOperation, ChannelTelemetry};
use crate::scope::ChannelScope;
use crate::{Channel, ChannelError, ChannelResult};
use async_trait::async_trait;
use futures::stream::BoxStream;
use plexspaces_proto::channel::v1::{
    channel_config, ChannelConfig, ChannelProvider, ChannelStats, UdpConfig,
};
use plexspaces_proto::common::v1::Message;
use prost::Message as _;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket as TokioUdpSocket;
use tokio::sync::{broadcast, Notify};
use tokio::time::timeout;
use tracing::warn;

/// Largest payload of one UDP datagram.
const MAX_DATAGRAM_BYTES: usize = 65507;
/// How long `receive` waits for the first datagram before returning an empty batch.
const RECEIVE_WAIT: Duration = Duration::from_secs(5);
const DEFAULT_MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 0, 1);
const DEFAULT_PORT: u16 = 9999;

/// Shared state of a [`UdpChannel`] and its receive loop.
struct Shared {
    /// Scope-qualified channel name carried in `Message.channel` on the wire.
    wire_name: String,
    name: String,
    telemetry: ChannelTelemetry,
    closed: AtomicBool,
    close_signal: Notify,
}

/// UDP channel implementation using UDP multicast
///
/// Lightweight distributed channel backend using UDP multicast for
/// pub/sub messaging within a cluster.
///
/// ## Invariants
/// - Multicast address: Must be in multicast range (224.0.0.0 to 239.255.255.255)
/// - Best-effort delivery: No ACK/NACK, messages may be lost
/// - No persistence: Messages lost on restart
/// - Only datagrams of this channel's scope and name are delivered
pub struct UdpChannel {
    config: ChannelConfig,
    socket: Arc<TokioUdpSocket>,
    multicast_addr: SocketAddr,
    shared: Arc<Shared>,
    broadcast_tx: broadcast::Sender<Message>,
}

/// Multicast group, port and bind address resolved from a `UdpConfig`.
#[derive(Clone, Copy)]
struct Endpoint {
    multicast_ip: Ipv4Addr,
    port: u16,
    bind_ip: Ipv4Addr,
}

fn parse_ipv4(value: &str, what: &str, default: Ipv4Addr) -> ChannelResult<Ipv4Addr> {
    if value.is_empty() {
        return Ok(default);
    }
    value
        .parse()
        .map_err(|e| ChannelError::InvalidConfiguration(format!("Invalid {what} '{value}': {e}")))
}

fn resolve_endpoint(cfg: &UdpConfig) -> ChannelResult<Endpoint> {
    let multicast_ip = parse_ipv4(
        &cfg.multicast_address,
        "multicast address",
        DEFAULT_MULTICAST,
    )?;
    if !multicast_ip.is_multicast() {
        return Err(ChannelError::InvalidConfiguration(format!(
            "Address {multicast_ip} is not a multicast address (must be in 224.0.0.0-239.255.255.255)"
        )));
    }
    let port = if cfg.multicast_port == 0 {
        DEFAULT_PORT
    } else {
        u16::try_from(cfg.multicast_port).map_err(|_| {
            ChannelError::InvalidConfiguration(format!(
                "Invalid multicast port {}",
                cfg.multicast_port
            ))
        })?
    };
    let bind_ip = parse_ipv4(&cfg.bind_address, "bind address", Ipv4Addr::UNSPECIFIED)?;
    Ok(Endpoint {
        multicast_ip,
        port,
        bind_ip,
    })
}

/// Binds a non-blocking socket that shares the multicast port and joins the group.
fn bind_multicast(endpoint: &Endpoint) -> std::io::Result<std::net::UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    // Several sockets (channels, nodes) share the multicast port.
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    // Tokio requires non-blocking sockets.
    socket.set_nonblocking(true)?;
    let bind_addr = SocketAddr::new(IpAddr::V4(endpoint.bind_ip), endpoint.port);
    socket.bind(&bind_addr.into())?;
    // TTL 1: local network only.
    socket.set_multicast_ttl_v4(1)?;
    socket.join_multicast_v4(&endpoint.multicast_ip, &Ipv4Addr::UNSPECIFIED)?;
    Ok(socket.into())
}

/// Decodes a datagram and keeps it only when it was sent to `wire_name`; the delivered message
/// carries the plain channel `name`.
fn decode_for_channel(data: &[u8], wire_name: &str, name: &str) -> Option<Message> {
    let mut message = Message::decode(data).ok()?;
    if message.channel != wire_name {
        return None;
    }
    message.channel = name.to_string();
    Some(message)
}

impl UdpChannel {
    /// Create a new UDP channel
    ///
    /// ## Errors
    /// - [`ChannelError::InvalidConfiguration`]: Missing UDP config or invalid multicast address
    /// - [`ChannelError::BackendError`]: Failed to bind socket or join multicast group
    pub async fn new(scope: &ChannelScope, config: ChannelConfig) -> ChannelResult<Self> {
        if config.provider() != ChannelProvider::ChannelProviderUdp {
            return Err(ChannelError::InvalidConfiguration(format!(
                "Invalid backend for UdpChannel: {:?}",
                config.provider()
            )));
        }
        let Some(channel_config::BackendConfig::Udp(udp_config)) = &config.backend_config else {
            return Err(ChannelError::InvalidConfiguration(
                "Missing UDP configuration".to_string(),
            ));
        };
        let endpoint = resolve_endpoint(udp_config)?;
        let std_socket = tokio::task::spawn_blocking(move || bind_multicast(&endpoint))
            .await
            .map_err(|e| ChannelError::BackendError(format!("Socket task failed: {e}")))?
            .map_err(|e| ChannelError::BackendError(format!("Failed to create UDP socket: {e}")))?;
        let socket =
            Arc::new(TokioUdpSocket::from_std(std_socket).map_err(|e| {
                ChannelError::BackendError(format!("Failed to convert socket: {e}"))
            })?);
        let shared = Arc::new(Shared {
            wire_name: scope.key(&config.name),
            name: config.name.clone(),
            telemetry: ChannelTelemetry::new(config.provider(), scope, &config.name),
            closed: AtomicBool::new(false),
            close_signal: Notify::new(),
        });
        let (broadcast_tx, _) = broadcast::channel(1024);
        tokio::spawn(Self::receive_loop(
            socket.clone(),
            broadcast_tx.clone(),
            shared.clone(),
        ));
        Ok(UdpChannel {
            multicast_addr: SocketAddr::new(IpAddr::V4(endpoint.multicast_ip), endpoint.port),
            config,
            socket,
            shared,
            broadcast_tx,
        })
    }

    /// Reads datagrams until the channel is closed, forwarding this channel's messages to local
    /// subscribers.
    async fn receive_loop(
        socket: Arc<TokioUdpSocket>,
        broadcast_tx: broadcast::Sender<Message>,
        shared: Arc<Shared>,
    ) {
        let mut buf = vec![0u8; MAX_DATAGRAM_BYTES];
        loop {
            if shared.closed.load(Ordering::Relaxed) {
                break;
            }
            tokio::select! {
                _ = shared.close_signal.notified() => break,
                read = socket.recv_from(&mut buf) => match read {
                    Ok((len, _)) => {
                        if let Some(msg) = decode_for_channel(&buf[..len], &shared.wire_name, &shared.name) {
                            shared.telemetry.received(1);
                            let _ = broadcast_tx.send(msg);
                        }
                    }
                    Err(e) => {
                        shared.telemetry.failed(ChannelOperation::Receive);
                        warn!(channel = %shared.name, error = %e, "UDP receive failed");
                    }
                }
            }
        }
    }

    fn ensure_open(&self) -> ChannelResult<()> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.config.name.clone()));
        }
        Ok(())
    }
}

#[async_trait]
impl Channel for UdpChannel {
    async fn send(&self, message: Message) -> ChannelResult<String> {
        self.ensure_open()?;
        let start = Instant::now();
        let id = message.id.clone();
        let wire = Message {
            channel: self.shared.wire_name.clone(),
            ..message
        };
        let payload = wire.encode_to_vec();
        if payload.len() > MAX_DATAGRAM_BYTES {
            return Err(ChannelError::BackendError(format!(
                "Message size {} exceeds max datagram size {MAX_DATAGRAM_BYTES}",
                payload.len()
            )));
        }
        if let Err(e) = self.socket.send_to(&payload, self.multicast_addr).await {
            self.shared.telemetry.failed(ChannelOperation::Send);
            return Err(ChannelError::BackendError(format!(
                "Failed to send UDP message: {e}"
            )));
        }
        self.shared.telemetry.sent(ChannelOperation::Send, start);
        Ok(id)
    }

    /// Waits up to five seconds for a datagram, then returns it with any others already
    /// received; an empty batch means nothing arrived.
    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.ensure_open()?;
        let mut subscriber = self.broadcast_tx.subscribe();
        let mut messages = Vec::new();
        if max_messages == 0 {
            return Ok(messages);
        }
        if let Ok(Ok(first)) = timeout(RECEIVE_WAIT, subscriber.recv()).await {
            messages.push(first);
        }
        while messages.len() < max_messages as usize {
            match subscriber.try_recv() {
                Ok(msg) => messages.push(msg),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        Ok(messages)
    }

    /// Returns datagrams that arrived since the call began; because every call starts a fresh
    /// subscription this is normally empty. Use [`Channel::subscribe`] for a continuous feed.
    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.ensure_open()?;
        let mut subscriber = self.broadcast_tx.subscribe();
        let mut messages = Vec::new();
        while messages.len() < max_messages as usize {
            match subscriber.try_recv() {
                Ok(msg) => messages.push(msg),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        Ok(messages)
    }

    async fn subscribe(
        &self,
        _consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>> {
        self.ensure_open()?;
        let mut subscriber = self.broadcast_tx.subscribe();
        let shared = self.shared.clone();
        let stream = async_stream::stream! {
            while !shared.closed.load(Ordering::Relaxed) {
                match subscriber.recv().await {
                    Ok(msg) => yield msg,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };
        Ok(Box::pin(stream))
    }

    /// Multicasts `message`; the subscriber count is unknowable, so the result is always zero.
    async fn publish(&self, message: Message) -> ChannelResult<u32> {
        self.send(message).await?;
        Ok(0)
    }

    async fn ack(&self, _message_id: &str) -> ChannelResult<()> {
        Err(ChannelError::NotSupported(
            "UDP delivery is best-effort; there is nothing to acknowledge".to_string(),
        ))
    }

    async fn nack(
        &self,
        _message_id: &str,
        _requeue: bool,
        _delay: Option<Duration>,
    ) -> ChannelResult<()> {
        Err(ChannelError::NotSupported(
            "UDP delivery is best-effort; messages cannot be redelivered".to_string(),
        ))
    }

    /// This backend has no deferral to clear.
    async fn expedite(&self) -> ChannelResult<u64> {
        Err(ChannelError::NotSupported("expedite".to_string()))
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        let mut stats = self.shared.telemetry.snapshot(0);
        stats.backend_stats = HashMap::from([(
            "multicast_address".to_string(),
            self.multicast_addr.to_string(),
        )]);
        Ok(stats)
    }

    async fn close(&self) -> ChannelResult<()> {
        self.shared.closed.store(true, Ordering::Relaxed);
        self.shared.close_signal.notify_one();
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    fn get_config(&self) -> &ChannelConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::{run_all, Fixture, Options};
    use std::sync::atomic::AtomicU32;

    static PORTS: AtomicU32 = AtomicU32::new(21000);

    fn config(name: &str, port: u32) -> ChannelConfig {
        ChannelConfig {
            name: name.to_string(),
            provider: ChannelProvider::ChannelProviderUdp as i32,
            backend_config: Some(channel_config::BackendConfig::Udp(UdpConfig {
                multicast_address: "239.255.0.1".to_string(),
                multicast_port: port,
                bind_address: "0.0.0.0".to_string(),
                message_ttl_seconds: 60,
            })),
            ..Default::default()
        }
    }

    fn encoded(channel: &str) -> Vec<u8> {
        Message {
            id: "m".to_string(),
            channel: channel.to_string(),
            ..Default::default()
        }
        .encode_to_vec()
    }

    #[test]
    fn datagrams_of_another_scope_or_channel_are_dropped() {
        let mine = ChannelScope::new("t", "n:x").key("q");
        let other_scope = ChannelScope::new("t:n", "x").key("q");
        let other_channel = ChannelScope::new("t", "n:x").key("r");
        assert_eq!(
            decode_for_channel(&encoded(&mine), &mine, "q")
                .unwrap()
                .channel,
            "q"
        );
        assert!(decode_for_channel(&encoded(&other_scope), &mine, "q").is_none());
        assert!(decode_for_channel(&encoded(&other_channel), &mine, "q").is_none());
        assert!(decode_for_channel(b"\xff\xff garbage", &mine, "q").is_none());
    }

    #[test]
    fn endpoint_validation_rejects_non_multicast_and_bad_ports() {
        let cfg = |addr: &str, port: u32| UdpConfig {
            multicast_address: addr.to_string(),
            multicast_port: port,
            ..Default::default()
        };
        assert!(matches!(
            resolve_endpoint(&cfg("10.0.0.1", 1)),
            Err(ChannelError::InvalidConfiguration(m))
                if m.starts_with("Address 10.0.0.1 is not a multicast address")
        ));
        assert!(matches!(
            resolve_endpoint(&cfg("not-an-ip", 1)),
            Err(ChannelError::InvalidConfiguration(m))
                if m.starts_with("Invalid multicast address 'not-an-ip'")
        ));
        assert!(matches!(
            resolve_endpoint(&cfg("239.1.1.1", 70000)),
            Err(ChannelError::InvalidConfiguration(m)) if m == "Invalid multicast port 70000"
        ));
        let defaults = resolve_endpoint(&cfg("", 0)).unwrap();
        assert_eq!(
            (defaults.multicast_ip, defaults.port),
            (DEFAULT_MULTICAST, DEFAULT_PORT)
        );
    }

    #[tokio::test]
    async fn rejects_missing_config_and_wrong_provider() {
        let scope = ChannelScope::new("t", "n");
        let mut missing = config("q", 22000);
        missing.backend_config = None;
        assert!(matches!(
            UdpChannel::new(&scope, missing).await,
            Err(ChannelError::InvalidConfiguration(_))
        ));
        let mut wrong = config("q", 22000);
        wrong.provider = ChannelProvider::ChannelProviderRedis as i32;
        assert!(matches!(
            UdpChannel::new(&scope, wrong).await,
            Err(ChannelError::InvalidConfiguration(_))
        ));
    }

    struct UdpFixture {
        port: u32,
    }

    #[async_trait]
    impl Fixture for UdpFixture {
        fn provider(&self) -> ChannelProvider {
            ChannelProvider::ChannelProviderUdp
        }

        async fn open(
            &self,
            scope: &ChannelScope,
            name: &str,
            _options: &Options,
        ) -> Arc<dyn Channel> {
            Arc::new(
                UdpChannel::new(scope, config(name, self.port))
                    .await
                    .expect("udp channel"),
            )
        }

        async fn dead_lettered(&self, _: &ChannelScope, _: &str, _: &dyn Channel) -> usize {
            unreachable!("UDP cannot dead-letter")
        }
    }

    /// Needs working loopback multicast, which CI sandboxes may lack.
    #[tokio::test]
    #[ignore = "requires loopback multicast"]
    async fn conformance() {
        run_all(&UdpFixture {
            port: PORTS.fetch_add(1, Ordering::Relaxed),
        })
        .await;
    }
}
