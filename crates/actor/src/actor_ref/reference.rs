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

//! The `ActorRef` handle: identity, location, scope and registration metadata.

use std::sync::{Arc, RwLock, Weak};
use std::time::SystemTime;

use plexspaces_channel::mailbox::Mailbox;
use plexspaces_proto::actor::v1::ActorVisibility;

use super::error::ActorRefError;
use crate::{ActorId, ActorRegistry, ActorStateHandle};

/// A handle for sending messages to one actor, wherever it runs (see the module docs).
///
/// Cheap to clone (clones share one metadata allocation) and `Send + Sync`. It carries the
/// actor's tenant and namespace, which every `tell`/`ask` is checked against.
///
/// A reference does not keep the node's [`ActorRegistry`] alive: the registry owns the senders
/// (including references like this one), so a strong pointer back would be a cycle. Once the
/// registry is dropped, sends that need it fail with [`ActorRefError::SendFailed`].
///
/// # Examples
/// ```ignore
/// // `actor_ref` comes from a spawn helper or the registry.
/// actor_ref.tell(&ctx, message).await?;
/// let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
/// ```
#[derive(Clone)]
pub struct ActorRef {
    pub(super) id: ActorId,

    /// Tenant of the actor: flows from the API request through the spawn path into the
    /// reference, and is the owner tenant that visibility checks compare callers against.
    pub(super) tenant_id: String,

    /// Namespace of the actor.
    pub(super) namespace: String,

    /// Where the actor lives and how sends reach it.
    pub(super) inner: ActorRefInner,

    /// Registration metadata shared by all clones of this reference.
    pub(super) metadata: Arc<RwLock<RefMetadata>>,

    /// Spawn time; only set by `local`.
    pub(super) created_at: Option<prost_types::Timestamp>,
}

/// Metadata the framework attaches to a reference once the actor is registered.
#[derive(Default)]
pub(super) struct RefMetadata {
    /// Actor type for typed discovery and observability; unset for temporary senders and some
    /// early lifecycle paths.
    pub(super) actor_type: Option<String>,
    /// Runtime behavior kind for behavior-aware discovery and dashboard filtering.
    pub(super) behavior_kind: Option<String>,
    /// Local-only runtime lifecycle/state access; remote references never expose it.
    pub(super) local_state_handle: Option<Arc<dyn ActorStateHandle>>,
}

/// Internal representation of how an actor is reached.
#[derive(Clone)]
pub(super) enum ActorRefInner {
    /// Actor on this node with a live mailbox.
    Local {
        mailbox: Arc<Mailbox>,
        /// Routes asks and replies; shared by all refs of the node.
        registry: Weak<ActorRegistry>,
        /// Spawn-time visibility, enforced on `tell`/`ask`.
        visibility: ActorVisibility,
    },
    /// Actor on this node reached through the registry on every send, so a passivated
    /// virtual actor is activated by the first message. Used where no live mailbox exists yet.
    Routed {
        /// Routes sends, activating the actor on demand.
        registry: Weak<ActorRegistry>,
        /// Visibility enforced on `tell`/`ask`.
        visibility: ActorVisibility,
    },
    /// Actor on another node; the registry forwards over the cached gRPC client of that node.
    Remote {
        node_id: String,
        /// Routes sends to the remote node.
        registry: Weak<ActorRegistry>,
        visibility: ActorVisibility,
    },
}

impl ActorRef {
    fn new(
        id: ActorId,
        tenant_id: String,
        namespace: String,
        inner: ActorRefInner,
        created_at: Option<prost_types::Timestamp>,
    ) -> Self {
        Self {
            id,
            tenant_id,
            namespace,
            inner,
            metadata: Arc::new(RwLock::new(RefMetadata::default())),
            created_at,
        }
    }

    /// Creates a reference to an actor on this node.
    ///
    /// `registry` routes asks and replies and is held weakly; `visibility` is enforced on
    /// `tell`/`ask`.
    pub fn local(
        id: impl Into<ActorId>,
        tenant_id: impl Into<String>,
        namespace: impl Into<String>,
        mailbox: Arc<Mailbox>,
        registry: Arc<ActorRegistry>,
        visibility: ActorVisibility,
    ) -> Self {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let created_at = Some(prost_types::Timestamp {
            seconds: now.as_secs() as i64,
            nanos: now.subsec_nanos() as i32,
        });
        Self::new(
            id.into(),
            tenant_id.into(),
            namespace.into(),
            ActorRefInner::Local {
                mailbox,
                registry: Arc::downgrade(&registry),
                visibility,
            },
            created_at,
        )
    }

    /// Creates a reference to an actor on this node that has no live mailbox yet (a passivated
    /// virtual actor). Every send goes through `registry`, which activates the actor on demand
    /// and delivers the message once it runs.
    pub fn routed(
        id: impl Into<ActorId>,
        tenant_id: impl Into<String>,
        namespace: impl Into<String>,
        registry: Arc<ActorRegistry>,
        visibility: ActorVisibility,
    ) -> Self {
        Self::new(
            id.into(),
            tenant_id.into(),
            namespace.into(),
            ActorRefInner::Routed {
                registry: Arc::downgrade(&registry),
                visibility,
            },
            None,
        )
    }

    /// Creates a reference to an actor on another node.
    ///
    /// `id` is the canonical actor id (`name//actor_type::namespace@node_id`). `registry` is the
    /// local node's registry (held weakly); it forwards sends over the cached gRPC client of
    /// `node_id`. `node_id` must not be the local node (sends fail with `SendFailed`).
    ///
    /// # Examples
    /// ```ignore
    /// let actor_ref = ActorRef::remote(
    ///     "payment-service//payment::production@node-2",
    ///     "tenant",
    ///     "production",
    ///     "node-2",
    ///     registry,
    ///     ActorVisibility::ActorVisibilityPublic,
    /// );
    /// actor_ref.tell(&ctx, message).await?;
    /// ```
    pub fn remote(
        id: impl Into<ActorId>,
        tenant_id: impl Into<String>,
        namespace: impl Into<String>,
        node_id: impl Into<String>,
        registry: Arc<ActorRegistry>,
        visibility: ActorVisibility,
    ) -> Self {
        Self::new(
            id.into(),
            tenant_id.into(),
            namespace.into(),
            ActorRefInner::Remote {
                node_id: node_id.into(),
                registry: Arc::downgrade(&registry),
                visibility,
            },
            None,
        )
    }

    /// The actor's id.
    pub fn id(&self) -> &ActorId {
        &self.id
    }

    /// True for an actor on this node (live mailbox or passivated).
    pub fn is_local(&self) -> bool {
        matches!(
            self.inner,
            ActorRefInner::Local { .. } | ActorRefInner::Routed { .. }
        )
    }

    /// True for an actor on another node.
    pub fn is_remote(&self) -> bool {
        matches!(self.inner, ActorRefInner::Remote { .. })
    }

    /// Data messages queued in the actor's mailbox; `None` for a reference without a live local
    /// mailbox (remote, or a passivated virtual actor).
    pub fn queue_depth(&self) -> Option<usize> {
        match &self.inner {
            ActorRefInner::Local { mailbox, .. } => Some(mailbox.size()),
            ActorRefInner::Routed { .. } | ActorRefInner::Remote { .. } => None,
        }
    }

    /// Namespace of the actor.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Tenant of the actor.
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// Spawn time; `None` for routed and remote refs.
    pub fn created_at(&self) -> Option<prost_types::Timestamp> {
        self.created_at
    }

    /// Registered actor type, if known.
    pub async fn actor_type(&self) -> Option<String> {
        self.read_metadata(|m| m.actor_type.clone())
    }

    /// Sets the actor type (visible to all clones).
    pub async fn set_actor_type(&self, actor_type: Option<String>) {
        self.write_metadata(|m| m.actor_type = actor_type);
    }

    /// Registered behavior kind (GenServer, Workflow, ...), if known.
    pub async fn behavior_kind(&self) -> Option<String> {
        self.read_metadata(|m| m.behavior_kind.clone())
    }

    /// Sets the behavior kind (visible to all clones).
    pub async fn set_behavior_kind(&self, behavior_kind: Option<String>) {
        self.write_metadata(|m| m.behavior_kind = behavior_kind);
    }

    /// Handle to observe and stop the actor; local actors only.
    pub async fn local_state_handle(&self) -> Option<Arc<dyn ActorStateHandle>> {
        self.read_metadata(|m| m.local_state_handle.clone())
    }

    /// Sets the state handle; the framework calls this when it registers a local actor.
    pub async fn set_local_state_handle(&self, handle: Option<Arc<dyn ActorStateHandle>>) {
        self.write_metadata(|m| m.local_state_handle = handle);
    }

    /// Reads the shared metadata. The lock is never held across an await, so a plain
    /// `std::sync::RwLock` is enough and metadata reads need no executor.
    pub(super) fn read_metadata<T>(&self, read: impl FnOnce(&RefMetadata) -> T) -> T {
        read(&self.metadata.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn write_metadata(&self, write: impl FnOnce(&mut RefMetadata)) {
        write(&mut self.metadata.write().unwrap_or_else(|e| e.into_inner()));
    }

    /// Node id of a remote actor; `None` for local refs.
    pub fn remote_node_id(&self) -> Option<&str> {
        match &self.inner {
            ActorRefInner::Remote { node_id, .. } => Some(node_id),
            ActorRefInner::Local { .. } | ActorRefInner::Routed { .. } => None,
        }
    }

    /// The node's actor registry that routes this reference's traffic, or an error once the
    /// registry has been dropped.
    pub(super) fn routing_registry(&self) -> Result<Arc<ActorRegistry>, ActorRefError> {
        let registry = match &self.inner {
            ActorRefInner::Local { registry, .. }
            | ActorRefInner::Routed { registry, .. }
            | ActorRefInner::Remote { registry, .. } => registry,
        };
        registry.upgrade().ok_or_else(|| {
            ActorRefError::SendFailed(format!(
                "the actor registry of '{}' no longer exists",
                self.id
            ))
        })
    }
}

impl std::fmt::Debug for ActorRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            ActorRefInner::Local { .. } => f
                .debug_struct("ActorRef")
                .field("id", &self.id)
                .field("location", &"Local")
                .finish(),
            ActorRefInner::Routed { .. } => f
                .debug_struct("ActorRef")
                .field("id", &self.id)
                .field("location", &"Routed")
                .finish(),
            ActorRefInner::Remote { node_id, .. } => f
                .debug_struct("ActorRef")
                .field("id", &self.id)
                .field("location", &"Remote")
                .field("node_id", node_id)
                .finish(),
        }
    }
}

/// Two references are equal when they name the same actor in the same tenant and namespace
/// and reach it the same way (both local, both routed, or both remote on the same node).
impl PartialEq for ActorRef {
    fn eq(&self, other: &Self) -> bool {
        if self.id != other.id
            || self.tenant_id != other.tenant_id
            || self.namespace != other.namespace
        {
            return false;
        }

        match (&self.inner, &other.inner) {
            (ActorRefInner::Local { .. }, ActorRefInner::Local { .. })
            | (ActorRefInner::Routed { .. }, ActorRefInner::Routed { .. }) => true,
            (
                ActorRefInner::Remote { node_id: id1, .. },
                ActorRefInner::Remote { node_id: id2, .. },
            ) => id1 == id2,
            _ => false,
        }
    }
}
