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

//! A non-blocking way for synchronous code to report that a node became (un)reachable.
//!
//! # Purpose
//! The WebSocket registry's `release` is deliberately not async (a `Drop` calls it) and SWIM
//! transitions happen under membership locks, yet both must tell the [`EventBus`] that a node
//! came back or went away so pending messages retry at once. A [`ReachabilitySink`] is an
//! unbounded queue plus one forwarder task: `reachable`/`unreachable` never block, never
//! `await`, and are safe to call from `Drop` and from outside a runtime.
//!
//! # Architecture Context
//! The node always has one bus, so the sink is built over it directly. A reachability event is a
//! hint: the relay's periodic sweep and retry backoff remain the guarantee. The queue holds one
//! small entry per transition (never per probe), so its growth is bounded by the rate of real
//! state changes.

use std::sync::Arc;

use plexspaces_proto::events::v1::{NodeReachableEvent, NodeReachableSource, NodeUnreachableEvent};
use tokio::sync::mpsc;

use crate::event_bus::EventBus;

/// One observed transition.
enum Change {
    Reachable {
        node_id: String,
        source: NodeReachableSource,
    },
    Unreachable {
        node_id: String,
    },
}

/// Handle producers call; cheap to clone. The forwarder ends when every clone is dropped.
#[derive(Clone)]
pub struct ReachabilitySink {
    changes: mpsc::UnboundedSender<Change>,
}

impl ReachabilitySink {
    /// Starts the forwarder that publishes onto `bus`. Must be called inside a Tokio runtime.
    pub fn spawn(bus: Arc<EventBus>) -> Self {
        let (changes, mut queue) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(change) = queue.recv().await {
                let now = Some(prost_types::Timestamp::from(std::time::SystemTime::now()));
                let published = match change {
                    Change::Reachable { node_id, source } => {
                        bus.publish_system(&NodeReachableEvent {
                            node_id,
                            source: source as i32,
                            observed_at: now,
                        })
                        .await
                    }
                    Change::Unreachable { node_id } => {
                        bus.publish_system(&NodeUnreachableEvent {
                            node_id,
                            observed_at: now,
                        })
                        .await
                    }
                };
                if let Err(error) = published {
                    tracing::debug!(%error, "reachability event not published");
                }
            }
        });
        Self { changes }
    }

    /// `node_id` was observed reachable through `source`.
    pub fn reachable(&self, node_id: &str, source: NodeReachableSource) {
        // A closed queue means the node is shutting down: nothing is listening.
        let _ = self.changes.send(Change::Reachable {
            node_id: node_id.to_string(),
            source,
        });
    }

    /// `node_id` was observed unreachable.
    pub fn unreachable(&self, node_id: &str) {
        let _ = self.changes.send(Change::Unreachable {
            node_id: node_id.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_service::{ChannelService, ChannelServiceError, MessageStream};
    use crate::RequestContext;
    use async_trait::async_trait;
    use plexspaces_proto::common::v1::Message;

    /// Delivers every published message to one in-memory receiver, whatever the topic.
    struct Tap(mpsc::UnboundedSender<Message>);

    #[async_trait]
    impl ChannelService for Tap {
        async fn send_to_queue(
            &self,
            _: &RequestContext,
            _: &str,
            _: Message,
        ) -> Result<String, ChannelServiceError> {
            unreachable!()
        }
        async fn publish_to_topic(
            &self,
            _: &RequestContext,
            _: &str,
            m: Message,
        ) -> Result<String, ChannelServiceError> {
            let _ = self.0.send(m);
            Ok("1".into())
        }
        async fn subscribe_to_topic(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<MessageStream, ChannelServiceError> {
            unreachable!()
        }
        async fn receive_from_queue(
            &self,
            _: &RequestContext,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<Option<Message>, ChannelServiceError> {
            unreachable!()
        }
        async fn shutdown(&self) {}
    }

    fn tapped_bus() -> (Arc<EventBus>, mpsc::UnboundedReceiver<Message>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Arc::new(EventBus::new(Arc::new(Tap(tx)))), rx)
    }

    #[tokio::test]
    async fn reachable_and_unreachable_reach_the_bus_in_order() {
        let (bus, mut seen) = tapped_bus();
        let sink = ReachabilitySink::spawn(bus);
        sink.reachable(
            "n1",
            NodeReachableSource::NodeReachableSourceWebsocketConnect,
        );
        sink.unreachable("n1");
        let first = seen.recv().await.unwrap();
        let second = seen.recv().await.unwrap();
        assert_eq!(first.message_type, "sys/node-reachable");
        assert_eq!(second.message_type, "sys/node-unreachable");
    }

    #[test]
    fn calling_outside_a_runtime_after_the_forwarder_ended_does_not_panic() {
        let (changes, queue) = mpsc::unbounded_channel();
        drop(queue);
        let sink = ReachabilitySink { changes };
        sink.reachable(
            "n",
            NodeReachableSource::NodeReachableSourceWebsocketConnect,
        );
        sink.unreachable("n");
    }
}
