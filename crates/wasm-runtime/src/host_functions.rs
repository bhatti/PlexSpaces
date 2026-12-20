// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Host functions provided to WASM actors

use async_trait::async_trait;
use plexspaces_actor::actor_context::ObjectRegistry;
use plexspaces_actor::process_groups::ProcessGroupRegistry;
use plexspaces_service_traits::JournalStorage;
use plexspaces_actor::{
    ChannelService, LockManager, RequestContext, RequestContextExt,
};
use plexspaces_common::channel_service::ChannelServiceError;
use plexspaces_common::{AppGrant, KeyValueStore};
use plexspaces_proto::channel::v1::ChannelErrorCode;
use plexspaces_service_traits::elastic_pool::ElasticPoolService;
use plexspaces_proto::actor::v1::{
    AllReduceShardGroupRequest, AllReduceShardGroupResponse, BarrierShardGroupRequest,
    BarrierShardGroupResponse, BroadcastShardGroupRequest, BroadcastShardGroupResponse,
    BulkUpdateShardGroupRequest, BulkUpdateShardGroupResponse, CreateShardGroupRequest,
    CreateShardGroupResponse, MapShardGroupRequest, MapShardGroupResponse, ReduceShardGroupRequest,
    ReduceShardGroupResponse, ScatterGatherRequest, ScatterGatherResponse, SpawnActorsRequest,
    SpawnActorsResponse,
};
use plexspaces_proto::application::v1::{ApplicationInfo, ApplicationMetrics};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::wasm::v1::HttpFetchRequest;
use std::sync::Arc;
use std::sync::Mutex;

use plexspaces_common::blob::BlobServiceTrait;

/// Error text of a durable send when the node has no outbox: the message was not persisted.
pub const OUTBOX_UNAVAILABLE: &str = "outbox not available: message not persisted";

/// Error text of a task call when the node runs no task service (`runtime.tasks` is empty).
pub const TASKS_UNAVAILABLE: &str = "background tasks are not enabled on this node";

/// Why a tell or ask failed, as far as a guest or the outbox dispatcher acts on it.
///
/// The sender classifies at the source, where the typed registry error is still known, so no
/// consumer has to guess from error text (an actor named `timeout-worker` is not a timeout).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendErrorKind {
    /// Backpressure: the target mailbox or the tenant's ask budget is full. Retry later.
    ResourceExhausted,
    /// No reply arrived in time.
    Timeout,
    /// The target does not exist.
    ActorNotFound,
    /// Anything else.
    Internal,
}

/// A failed tell or ask: a [`SendErrorKind`] and the message a guest or log reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestSendError {
    /// What went wrong.
    pub kind: SendErrorKind,
    /// Human-readable text; the polyglot world passes it to guests as is.
    pub message: String,
}

impl GuestSendError {
    /// An error of `kind` with `message`.
    pub fn new(kind: SendErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

impl std::fmt::Display for GuestSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GuestSendError {}

/// An unclassified failure (setup, resolution, a missing dependency).
impl From<String> for GuestSendError {
    fn from(message: String) -> Self {
        Self::new(SendErrorKind::Internal, message)
    }
}

impl From<&str> for GuestSendError {
    fn from(message: &str) -> Self {
        Self::new(SendErrorKind::Internal, message)
    }
}

/// Trait for sending messages from WASM actors to other actors
///
/// ## Purpose
/// Enables WASM actors to send messages to other actors (local or remote).
/// Implemented by the node/actor system to route messages.
///
/// ## Design (Simplicity + Extensibility)
/// - Simple trait interface
/// - Can be implemented by any message routing system
/// - Supports both local and remote actors
#[async_trait]
pub trait GuestMessageSender: Send + Sync {
    /// Send a message to an actor
    ///
    /// ## Arguments
    /// * `from` - Sender actor ID
    /// * `to` - Recipient actor ID in canonical format `name//actor_type::namespace@node_id`
    /// * `message_type` - Message type (handler name, e.g. "ping", "cleanup_expired")
    /// * `message` - Message payload bytes
    ///
    /// ## Returns
    /// Success or error
    async fn send_message(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
    ) -> Result<(), GuestSendError>;

    /// Extended send that carries idempotency metadata to the target mailbox.
    /// Default delegates to `send_message` (drops meta) — override to propagate.
    async fn send_message_ex(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
        idempotency_key: &str,
        conflict_resolution: i32,
    ) -> Result<(), GuestSendError> {
        let _ = (idempotency_key, conflict_resolution);
        self.send_message(from, to, message_type, message).await
    }

    /// Store the message in the node outbox for relayed, at-least-once delivery (the fallback
    /// of a dispatch that gave up). Default: no outbox, so the message is not persisted.
    async fn send_message_durable(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
        idempotency_key: &str,
        conflict_resolution: i32,
    ) -> Result<(), String> {
        let _ = (from, to, message_type, message, idempotency_key, conflict_resolution);
        Err(OUTBOX_UNAVAILABLE.to_string())
    }

    /// Submit a background task on behalf of the actor `from`; the scope is the actor's own.
    /// Default: no task service, so the task is not accepted.
    async fn task_submit(
        &self,
        from: &str,
        queue: &str,
        method: &str,
        payload: &[u8],
        idempotency_key: &str,
        delay_ms: u64,
    ) -> Result<String, String> {
        let _ = (from, queue, method, payload, idempotency_key, delay_ms);
        Err(TASKS_UNAVAILABLE.to_string())
    }

    /// The encoded `TaskRecord` of `task_id` in the scope of the actor `from`.
    async fn task_get(&self, from: &str, task_id: &str) -> Result<Vec<u8>, String> {
        let _ = (from, task_id);
        Err(TASKS_UNAVAILABLE.to_string())
    }

    /// Cancel a task that has not started, in the scope of the actor `from`.
    async fn task_cancel(&self, from: &str, task_id: &str) -> Result<(), String> {
        let _ = (from, task_id);
        Err(TASKS_UNAVAILABLE.to_string())
    }

    /// Send a message and wait for reply (request-reply pattern)
    ///
    /// ## Arguments
    /// * `from` - Sender actor ID
    /// * `to` - Recipient actor ID
    /// * `message_type` - Message type for behavior routing
    /// * `payload` - Request payload bytes
    /// * `timeout_ms` - Maximum time to wait for reply (0 = default timeout)
    ///
    /// ## Returns
    /// Reply payload bytes or error
    async fn ask(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        payload: Vec<u8>,
        timeout_ms: u64,
    ) -> Result<Vec<u8>, GuestSendError>;

    /// Spawn a new actor from a WASM module
    ///
    /// ## Arguments
    /// * `from` - Spawning actor ID
    /// * `module_ref` - Module reference / actor_type name
    /// * `role` - Role discriminator; non-empty only when multiple actors share the same module_ref
    /// * `args` - Key-value init arguments forwarded to the new actor's Init()
    /// * `actor_id` - Optional actor ID (if None, system generates a ULID)
    ///
    /// ## Returns
    /// Canonical spawned actor ID or error
    async fn spawn_actor(
        &self,
        from: &str,
        module_ref: &str,
        role: String,
        args: Vec<(String, String)>,
        actor_name: Option<String>,
    ) -> Result<String, String>;

    /// Stop an actor gracefully
    ///
    /// ## Arguments
    /// * `from` - Actor requesting stop
    /// * `actor_id` - Actor to stop
    /// * `timeout_ms` - Maximum time to wait for graceful shutdown
    ///
    /// ## Returns
    /// Success or error
    async fn stop_actor(&self, from: &str, actor_id: &str, timeout_ms: u64) -> Result<(), String>;

    /// Link two actors (bidirectional death propagation)
    ///
    /// ## Arguments
    /// * `from` - Actor requesting link
    /// * `actor_id` - First actor ID
    /// * `linked_actor_id` - Second actor ID
    ///
    /// ## Returns
    /// Success or error
    async fn link_actor(
        &self,
        from: &str,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), String>;

    /// Unlink two actors
    ///
    /// ## Arguments
    /// * `from` - Actor requesting unlink
    /// * `actor_id` - First actor ID
    /// * `linked_actor_id` - Second actor ID
    ///
    /// ## Returns
    /// Success or error
    async fn unlink_actor(
        &self,
        from: &str,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), String>;

    /// Monitor an actor (one-way notification on termination)
    ///
    /// ## Arguments
    /// * `from` - Actor doing the monitoring
    /// * `actor_id` - Actor to monitor
    ///
    /// ## Returns
    /// Monitor reference (u64) or error
    async fn monitor_actor(&self, from: &str, actor_id: &str) -> Result<u64, String>;

    /// Remove monitoring for an actor
    ///
    /// ## Arguments
    /// * `from` - Actor doing the demonitoring
    /// * `monitor_ref` - Monitor reference returned from monitor_actor; the sender knows which
    ///   actor it watches
    ///
    /// ## Returns
    /// Success or error; the reference stays valid after an error so the call can be retried
    async fn demonitor_actor(&self, from: &str, monitor_ref: u64) -> Result<(), String>;

    /// Drops every monitor reference `from` holds, called when that actor stops or is undeployed.
    /// A sender that keeps no per-actor state needs no override.
    async fn forget_actor_monitors(&self, from: &str) {
        let _ = from;
    }

    /// Create a shard group via the framework actor service.
    async fn create_shard_group(
        &self,
        ctx: &RequestContext,
        req: CreateShardGroupRequest,
    ) -> Result<CreateShardGroupResponse, String> {
        let _ = (ctx, req);
        Err("create_shard_group not implemented".to_string())
    }

    /// Bulk update a shard group via the framework actor service.
    async fn bulk_update_shard_group(
        &self,
        ctx: &RequestContext,
        req: BulkUpdateShardGroupRequest,
    ) -> Result<BulkUpdateShardGroupResponse, String> {
        let _ = (ctx, req);
        Err("bulk_update_shard_group not implemented".to_string())
    }

    /// Map across a shard group via the framework actor service.
    async fn map_shard_group(
        &self,
        ctx: &RequestContext,
        req: MapShardGroupRequest,
    ) -> Result<MapShardGroupResponse, String> {
        let _ = (ctx, req);
        Err("map_shard_group not implemented".to_string())
    }

    /// Scatter-gather via the framework actor service.
    async fn scatter_gather(
        &self,
        ctx: &RequestContext,
        req: ScatterGatherRequest,
    ) -> Result<ScatterGatherResponse, String> {
        let _ = (ctx, req);
        Err("scatter_gather not implemented".to_string())
    }

    /// Broadcast via the framework actor service.
    async fn broadcast_shard_group(
        &self,
        ctx: &RequestContext,
        req: BroadcastShardGroupRequest,
    ) -> Result<BroadcastShardGroupResponse, String> {
        let _ = (ctx, req);
        Err("broadcast_shard_group not implemented".to_string())
    }

    /// Reduce via the framework actor service.
    async fn reduce_shard_group(
        &self,
        ctx: &RequestContext,
        req: ReduceShardGroupRequest,
    ) -> Result<ReduceShardGroupResponse, String> {
        let _ = (ctx, req);
        Err("reduce_shard_group not implemented".to_string())
    }

    /// All-reduce via the framework actor service.
    async fn all_reduce_shard_group(
        &self,
        ctx: &RequestContext,
        req: AllReduceShardGroupRequest,
    ) -> Result<AllReduceShardGroupResponse, String> {
        let _ = (ctx, req);
        Err("all_reduce_shard_group not implemented".to_string())
    }

    /// Barrier via the framework actor service.
    async fn barrier_shard_group(
        &self,
        ctx: &RequestContext,
        req: BarrierShardGroupRequest,
    ) -> Result<BarrierShardGroupResponse, String> {
        let _ = (ctx, req);
        Err("barrier_shard_group not implemented".to_string())
    }

    /// Batch spawn actors via the framework actor service.
    async fn spawn_actors(
        &self,
        ctx: &RequestContext,
        req: SpawnActorsRequest,
    ) -> Result<SpawnActorsResponse, String> {
        let _ = (ctx, req);
        Err("spawn_actors not implemented".to_string())
    }

    /// Merge a node-local metrics delta into an application.
    async fn merge_application_metrics(
        &self,
        ctx: &RequestContext,
        application_id: &str,
        metrics: ApplicationMetrics,
    ) -> Result<ApplicationMetrics, String> {
        let _ = (ctx, application_id, metrics);
        Err("merge_application_metrics not implemented".to_string())
    }

    /// Get unified application metrics for a local or remote node.
    async fn get_application_metrics(
        &self,
        ctx: &RequestContext,
        application_id: &str,
        node_id: &str,
    ) -> Result<ApplicationMetrics, String> {
        let _ = (ctx, application_id, node_id);
        Err("get_application_metrics not implemented".to_string())
    }

    /// Get application status for a local or remote node.
    async fn get_application_status(
        &self,
        ctx: &RequestContext,
        application_id: &str,
        node_id: &str,
    ) -> Result<(ApplicationInfo, String), String> {
        let _ = (ctx, application_id, node_id);
        Err("get_application_status not implemented".to_string())
    }
}

/// Name of the one durable alarm per actor, and the message type guests receive when it fires.
///
/// The alarm is stored as a reminder with this name. Whichever delivers it first, the in-process
/// timer or the node's reminder dispatcher (after a restart or deactivation), the guest sees a
/// message of this type.
pub const ALARM: &str = "__alarm__";

/// Most `send_after` timers one actor may have pending at once. Each pending timer is a tokio
/// task, so an unbounded count would let one guest exhaust the node.
pub const MAX_PENDING_TIMERS_PER_ACTOR: usize = 1024;

/// Longest delay a guest may request for `send_after`. The timer lives in process memory and
/// is lost on restart; waits longer than this belong in the durable alarm.
pub const MAX_TIMER_DELAY_MS: u64 = 24 * 60 * 60 * 1000;

/// Longest a guest `sleep` host call blocks. The actor's message is held for the whole sleep, so
/// an unbounded value (`u64::MAX`) would wedge the actor; the host clamps instead of failing
/// because `sleep` has no error channel.
pub const MAX_GUEST_SLEEP_MS: u64 = 60 * 1000;

/// A guest `send_after` request the host refuses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimerError {
    /// The actor already has [`MAX_PENDING_TIMERS_PER_ACTOR`] timers pending.
    #[error("too many pending timers: at most {limit} per actor")]
    TooManyPending {
        /// The per-actor limit that was reached.
        limit: usize,
    },
    /// The requested delay exceeds [`MAX_TIMER_DELAY_MS`].
    #[error("timer delay {requested_ms} ms exceeds the maximum of {max_ms} ms")]
    DelayTooLong {
        /// The delay the guest asked for.
        requested_ms: u64,
        /// The longest delay the host accepts.
        max_ms: u64,
    },
}

/// A guest `http-fetch` request the host refuses before any network call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpFetchError {
    /// The application did not declare the link in `required_service_links`.
    #[error("service link '{0}' is not declared by this application")]
    LinkNotDeclared(String),
    /// The link's `allowed_tenants` does not include this application's tenant.
    #[error("service link '{0}' is not available to this tenant")]
    TenantNotAllowed(String),
    /// The node has no outbound HTTP client.
    #[error("outbound HTTP client not configured")]
    ClientNotConfigured,
    /// The outbound client failed or refused the request.
    #[error("{0}")]
    Request(String),
}

/// Clamps a guest-supplied sleep to [`MAX_GUEST_SLEEP_MS`].
pub fn clamp_guest_sleep_ms(requested_ms: u64) -> u64 {
    requested_ms.min(MAX_GUEST_SLEEP_MS)
}

/// Per-actor `send_after` bookkeeping, shared by every re-instantiation of the actor.
struct TimerState {
    /// One permit per pending timer; a timer holds its permit until it fires or is aborted.
    slots: Arc<tokio::sync::Semaphore>,
    /// Source of unique numeric timer ids (the native world's ids are `u64`).
    next_id: std::sync::atomic::AtomicU64,
}

impl Default for TimerState {
    fn default() -> Self {
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_TIMERS_PER_ACTOR)),
            next_id: std::sync::atomic::AtomicU64::new(1),
        }
    }
}

/// Host functions for WASM actors
pub struct HostFunctions {
    /// Tenant ID injected from ApplicationSpec at deploy time.
    /// Set from JWT (gRPC/REST deploy) or TOML `tenant_id` field (embedded/file deploy).
    /// Never trust tenant_id from WASM guest requests — always use this field.
    pub tenant_id: String,
    /// Namespace from ApplicationSpec. Host calls run in it and in `tenant_id`; a tenant or
    /// namespace named by the guest is ignored.
    pub default_namespace: String,
    /// Id of the node running the instance (from NodeConfig); empty outside a node.
    pub node_id: String,
    /// Address the node advertises (from NodeConfig); empty outside a node. With `node_id` it
    /// is what an application registration of the guest is pinned to.
    pub node_grpc_address: String,
    /// Message sender for routing messages (optional)
    message_sender: Option<Arc<dyn GuestMessageSender>>,
    /// Channel service for queue/topic patterns (optional)
    channel_service: Option<Arc<dyn ChannelService>>,
    /// Key-value store for state/config/registry (optional)
    keyvalue_store: Option<Arc<dyn KeyValueStore>>,
    /// Process group registry for pub/sub (optional)
    process_group_registry: Option<Arc<ProcessGroupRegistry>>,
    /// Lock manager for distributed locks (optional)
    lock_manager: Option<Arc<dyn LockManager + Send + Sync>>,
    /// Object registry for service discovery (optional)
    object_registry: Option<Arc<dyn ObjectRegistry>>,
    /// Journal storage for durability (optional)
    journal_storage: Option<Arc<dyn JournalStorage>>,
    /// Wakes the node's reminder service so a newly stored alarm is seen without waiting for
    /// its next poll tick. Alarms are delivered only by that service.
    reminder_wake: Option<Arc<tokio::sync::Notify>>,
    /// Blob service for object storage (optional)
    blob_service: Option<Arc<dyn BlobServiceTrait>>,
    /// Elastic pool service for checkout/checkin (optional)
    elastic_pool_service: Option<Arc<dyn ElasticPoolService>>,
    /// Resilient outbound HTTP client for named service links (optional).
    /// Populated from RuntimeConfig.service_links via ServiceLocator.
    outbound_http_client: Option<Arc<dyn plexspaces_actor::OutboundHttpClient>>,
    /// What the application declared: `http_fetch` rejects every service link outside
    /// `allowed_service_links` (the empty set allows none), and the request context of the guest
    /// reaches its own namespace plus `allowed_namespaces`.
    grant: AppGrant,
    /// Pending-timer limit and timer id source of this actor.
    timers: TimerState,
    /// Shared send_after timer handles for this actor across all re-instantiations.
    /// Aborted en-masse on application undeploy so stale timers don't fire after cleanup.
    pub timer_handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// When true, side-effecting host calls (send_after, send_message) are suppressed.
    /// Set during journal replay to prevent re-scheduling timers that would cause reentrance traps.
    pub is_replaying: Arc<std::sync::atomic::AtomicBool>,
    /// Node-wide registry of per-(tenant, namespace) outbox state, injected by the runtime.
    outbox_scopes: Option<Arc<crate::outbox_scopes::OutboxScopes>>,
    /// Request context and metric handles of this actor's channel calls, built on first use
    /// for the injected tenant and namespace (see [`HostFunctions::request_context`]).
    channel_state: ChannelHostState,
    /// The guest's event log and side effects; refuses every call unless the application
    /// declared the durability facet (see [`HostFunctions::with_durability`]).
    guest_journal: crate::guest_journal::GuestJournal,
}

/// Per-actor state that channel host calls would otherwise rebuild on every call.
#[derive(Default)]
struct ChannelHostState {
    context: std::sync::OnceLock<RequestContext>,
    #[cfg(feature = "component-model")]
    metrics: crate::channel_metrics::ChannelMetricHandles,
}

impl HostFunctions {
    /// Create new host functions context with no tenant. Channel calls are rejected until
    /// [`HostFunctions::with_tenant`] injects one.
    pub fn new() -> Self {
        Self {
            tenant_id: String::new(),
            default_namespace: String::new(),
            node_id: String::new(),
            node_grpc_address: String::new(),
            message_sender: None,
            channel_service: None,
            keyvalue_store: None,
            process_group_registry: None,
            lock_manager: None,
            object_registry: None,
            journal_storage: None,
            reminder_wake: None,
            blob_service: None,
            elastic_pool_service: None,
            outbound_http_client: None,
            grant: AppGrant::default(),
            timers: TimerState::default(),
            timer_handles: Arc::new(Mutex::new(Vec::new())),
            is_replaying: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            outbox_scopes: None,
            channel_state: ChannelHostState::default(),
            guest_journal: crate::guest_journal::GuestJournal::new(None),
        }
    }

    /// Set the tenant_id injected from ApplicationSpec (call after construction).
    ///
    /// Channel calls made through hosts without a tenant are rejected by the channel service.
    /// The cached channel context and metric handles are tied to the tenant, so they are reset
    /// here.
    pub fn with_tenant(mut self, tenant_id: String, default_namespace: String) -> Self {
        self.tenant_id = tenant_id;
        self.default_namespace = default_namespace;
        self.channel_state = ChannelHostState::default();
        self
    }

    /// Set what the application declared: the service links `http_fetch` may reach and the
    /// extra namespaces the guest may address. Without this call no link and no namespace
    /// besides the own one is allowed. Like the tenant, the grant fixes the cached request
    /// context, so it is reset here.
    pub fn with_grant(mut self, grant: AppGrant) -> Self {
        self.grant = grant;
        self.channel_state = ChannelHostState::default();
        self
    }

    /// Reserves one of this actor's pending-timer slots for a `send_after` of `delay_ms`.
    /// The slot is released when the returned permit is dropped, so the timer task must own it
    /// until it fires; an aborted task drops it too.
    ///
    /// # Errors
    /// [`TimerError::DelayTooLong`] above [`MAX_TIMER_DELAY_MS`], and
    /// [`TimerError::TooManyPending`] when all [`MAX_PENDING_TIMERS_PER_ACTOR`] slots are taken.
    pub fn reserve_timer(
        &self,
        delay_ms: u64,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, TimerError> {
        if delay_ms > MAX_TIMER_DELAY_MS {
            return Err(TimerError::DelayTooLong {
                requested_ms: delay_ms,
                max_ms: MAX_TIMER_DELAY_MS,
            });
        }
        self.timers
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| TimerError::TooManyPending {
                limit: MAX_PENDING_TIMERS_PER_ACTOR,
            })
    }

    /// Next unique timer id of this actor (unique across its re-instantiations).
    pub fn next_timer_id(&self) -> u64 {
        self.timers
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Enables the guest journal over the journal storage when the application declared the
    /// durability facet; otherwise every `host-durability` call is `not-configured`.
    pub fn with_durability(mut self, enabled: bool) -> Self {
        let storage = self.journal_storage.clone().filter(|_| enabled);
        self.guest_journal = crate::guest_journal::GuestJournal::new(storage);
        self
    }

    /// The guest's event log and side effects.
    pub fn guest_journal(&self) -> &crate::guest_journal::GuestJournal {
        &self.guest_journal
    }

    /// Inject the wake handle of the node's reminder service (`alarm_set` raises it).
    pub fn with_reminder_wake(mut self, wake: Option<Arc<tokio::sync::Notify>>) -> Self {
        self.reminder_wake = wake;
        self
    }

    /// Set the node's own gRPC address (from NodeConfig); application registrations of the
    /// guest are pinned to it.
    pub fn with_node_grpc_address(mut self, addr: String) -> Self {
        self.node_grpc_address = addr;
        self
    }

    /// Set the id of the node running the instance (from NodeConfig); application
    /// registrations of the guest are pinned to it.
    pub fn with_node_id(mut self, node_id: String) -> Self {
        self.node_id = node_id;
        self
    }

    /// Abort all pending send_after timers registered by this actor.
    /// Called during application undeploy so timers don't fire after cleanup.
    pub fn cancel_all_timers(&self) {
        if let Ok(mut handles) = self.timer_handles.lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
    }

    /// Create with message sender for multi-node coordination
    pub fn with_message_sender(sender: Arc<dyn GuestMessageSender>) -> Self {
        Self {
            message_sender: Some(sender),
            ..Self::new()
        }
    }

    /// Create with channel service for queue/topic patterns
    pub fn with_channel_service(channel_service: Arc<dyn ChannelService>) -> Self {
        Self {
            channel_service: Some(channel_service),
            ..Self::new()
        }
    }

    /// Create with both message sender and channel service
    pub fn with_services(
        sender: Option<Arc<dyn GuestMessageSender>>,
        channel_service: Option<Arc<dyn ChannelService>>,
    ) -> Self {
        Self {
            message_sender: sender,
            channel_service,
            ..Self::new()
        }
    }

    /// Create with all services
    // Why: one optional service per argument, and tests pass `None` for the ones they skip.
    #[allow(clippy::too_many_arguments)]
    pub fn with_all_services(
        sender: Option<Arc<dyn GuestMessageSender>>,
        channel_service: Option<Arc<dyn ChannelService>>,
        keyvalue_store: Option<Arc<dyn KeyValueStore>>,
        process_group_registry: Option<Arc<ProcessGroupRegistry>>,
        lock_manager: Option<Arc<dyn LockManager + Send + Sync>>,
        object_registry: Option<Arc<dyn ObjectRegistry>>,
        journal_storage: Option<Arc<dyn JournalStorage>>,
        blob_service: Option<Arc<dyn BlobServiceTrait>>,
        elastic_pool_service: Option<Arc<dyn ElasticPoolService>>,
        outbound_http_client: Option<Arc<dyn plexspaces_actor::OutboundHttpClient>>,
        shared_timer_pool: Option<Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>>,
    ) -> Self {
        let timer_handles = shared_timer_pool.unwrap_or_else(|| Arc::new(Mutex::new(Vec::new())));
        Self {
            tenant_id: String::new(),
            default_namespace: String::new(),
            node_id: String::new(),
            node_grpc_address: String::new(),
            message_sender: sender,
            channel_service,
            keyvalue_store,
            process_group_registry,
            lock_manager,
            object_registry,
            journal_storage,
            reminder_wake: None,
            blob_service,
            elastic_pool_service,
            outbound_http_client,
            grant: AppGrant::default(),
            timers: TimerState::default(),
            timer_handles,
            is_replaying: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            outbox_scopes: None,
            channel_state: ChannelHostState::default(),
            guest_journal: crate::guest_journal::GuestJournal::new(None),
        }
    }

    /// Get blob service if available
    pub fn blob_service(&self) -> Option<&Arc<dyn BlobServiceTrait>> {
        self.blob_service.as_ref()
    }

    /// Get message sender if available
    pub fn message_sender(&self) -> Option<&Arc<dyn GuestMessageSender>> {
        self.message_sender.as_ref()
    }

    /// Get channel service if available
    pub fn channel_service(&self) -> Option<&Arc<dyn ChannelService>> {
        self.channel_service.as_ref()
    }

    /// Get key-value store if available
    pub fn keyvalue_store(&self) -> Option<&Arc<dyn KeyValueStore>> {
        self.keyvalue_store.as_ref()
    }

    /// Get process group registry if available
    pub fn process_group_registry(&self) -> Option<&Arc<ProcessGroupRegistry>> {
        self.process_group_registry.as_ref()
    }

    /// Get elastic pool service if available
    pub fn elastic_pool_service(&self) -> Option<&Arc<dyn ElasticPoolService>> {
        self.elastic_pool_service.as_ref()
    }

    /// Get lock manager if available
    pub fn lock_manager(&self) -> Option<&Arc<dyn LockManager + Send + Sync>> {
        self.lock_manager.as_ref()
    }

    /// Get object registry if available
    pub fn object_registry(&self) -> Option<&Arc<dyn ObjectRegistry>> {
        self.object_registry.as_ref()
    }

    /// Get journal storage if available
    pub fn journal_storage(&self) -> Option<&Arc<dyn JournalStorage>> {
        self.journal_storage.as_ref()
    }

    /// Get outbound HTTP client if available
    pub fn outbound_http_client(&self) -> Option<&Arc<dyn plexspaces_actor::OutboundHttpClient>> {
        self.outbound_http_client.as_ref()
    }

    /// Execute an outbound HTTP request via a named service link and return the core response.
    ///
    /// # Errors
    /// [`HttpFetchError::LinkNotDeclared`] when the application did not declare `link_name`:
    /// links are node-wide and carry credentials, so a guest may only use its own application's.
    /// [`HttpFetchError::TenantNotAllowed`] when the link restricts `allowed_tenants` and the
    /// host's tenant (never one named by the guest) is not among them; this is re-checked on
    /// every call, so it holds even for an application deployed before the restriction.
    pub async fn http_fetch(
        &self,
        link_name: &str,
        method: &str,
        path_and_query: &str,
        request: HttpFetchRequest,
    ) -> Result<plexspaces_actor::OutboundHttpResponse, HttpFetchError> {
        use plexspaces_actor::OutboundHttpRequest;
        if !self.grant.allowed_service_links.contains(link_name) {
            return Err(HttpFetchError::LinkNotDeclared(link_name.to_string()));
        }
        let client = self
            .outbound_http_client
            .as_ref()
            .ok_or(HttpFetchError::ClientNotConfigured)?;
        if !client.link_allows_tenant(link_name, &self.tenant_id).await {
            return Err(HttpFetchError::TenantNotAllowed(link_name.to_string()));
        }

        use plexspaces_actor::HttpHeader;
        let outbound_request = OutboundHttpRequest {
            request_id: ulid::Ulid::new().to_string(),
            method: method.to_string(),
            path_and_query: path_and_query.to_string(),
            headers: request
                .headers
                .into_iter()
                .map(|(k, v)| HttpHeader { key: k, value: v })
                .collect(),
            body: request.body,
        };

        client
            .execute(link_name, outbound_request)
            .await
            .map_err(|err| HttpFetchError::Request(err.to_string()))
    }

    /// Send message via message sender if available
    pub async fn send_message(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
    ) -> Result<(), GuestSendError> {
        if let Some(sender) = &self.message_sender {
            sender.send_message(from, to, message_type, message).await
        } else {
            // Fallback: log message (for development/testing)
            tracing::warn!(
                from = from,
                to = to,
                message_type = message_type,
                message_len = message.len(),
                "Message sender not configured, message not delivered"
            );
            Ok(())
        }
    }

    /// Extended send that propagates idempotency_key and conflict_resolution to the Message.
    pub async fn send_message_ex(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
        idempotency_key: &str,
        conflict_resolution: i32,
    ) -> Result<(), GuestSendError> {
        if let Some(sender) = &self.message_sender {
            sender
                .send_message_ex(from, to, message_type, message, idempotency_key, conflict_resolution)
                .await
        } else {
            tracing::warn!(
                from = from,
                to = to,
                message_type = message_type,
                message_len = message.len(),
                "Message sender not configured, message not delivered"
            );
            Ok(())
        }
    }

    /// Store a message in the node outbox for relayed delivery. Fails with [`OUTBOX_UNAVAILABLE`]
    /// when no sender is configured or the node runs no outbox.
    pub async fn send_message_durable(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        message: &[u8],
        idempotency_key: &str,
        conflict_resolution: i32,
    ) -> Result<(), String> {
        match &self.message_sender {
            Some(sender) => {
                sender
                    .send_message_durable(
                        from,
                        to,
                        message_type,
                        message,
                        idempotency_key,
                        conflict_resolution,
                    )
                    .await
            }
            None => Err(OUTBOX_UNAVAILABLE.to_string()),
        }
    }

    /// Submit a background task as this actor. Fails with [`TASKS_UNAVAILABLE`] when no sender
    /// is configured or the node runs no task service.
    pub async fn task_submit(
        &self,
        from: &str,
        queue: &str,
        method: &str,
        payload: &[u8],
        idempotency_key: &str,
        delay_ms: u64,
    ) -> Result<String, String> {
        match &self.message_sender {
            Some(sender) => {
                sender.task_submit(from, queue, method, payload, idempotency_key, delay_ms).await
            }
            None => Err(TASKS_UNAVAILABLE.to_string()),
        }
    }

    /// The encoded `TaskRecord` of a task of this actor's scope.
    pub async fn task_get(&self, from: &str, task_id: &str) -> Result<Vec<u8>, String> {
        match &self.message_sender {
            Some(sender) => sender.task_get(from, task_id).await,
            None => Err(TASKS_UNAVAILABLE.to_string()),
        }
    }

    /// Cancel a task of this actor's scope that has not started.
    pub async fn task_cancel(&self, from: &str, task_id: &str) -> Result<(), String> {
        match &self.message_sender {
            Some(sender) => sender.task_cancel(from, task_id).await,
            None => Err(TASKS_UNAVAILABLE.to_string()),
        }
    }

    /// Get key-value store operation helper
    ///
    /// actor-world and native `plexspaces-actor` both resolve through this helper with
    /// request-scoped key-value semantics from the core store implementation.
    pub async fn get_keyvalue(
        &self,
        ctx: &RequestContext,
        key: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.get(ctx, key)
                .await
                .map_err(|e| format!("KeyValue get failed: {}", e))
        } else {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    "KeyValue store not configured; kv_get will return error (check node passes keyvalue_store when instantiating WASM)"
                );
            }
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Put key-value store operation helper
    pub async fn put_keyvalue(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
    ) -> Result<(), String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.put(ctx, key, value)
                .await
                .map_err(|e| format!("KeyValue put failed: {}", e))
        } else {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    key = %key,
                    value_len = value.len(),
                    "KeyValue store not configured; kv_put will return error"
                );
            }
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Delete key-value store operation helper
    pub async fn delete_keyvalue(&self, ctx: &RequestContext, key: &str) -> Result<(), String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.delete(ctx, key)
                .await
                .map_err(|e| format!("KeyValue delete failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// List keys by prefix operation helper
    pub async fn list_keyvalue(
        &self,
        ctx: &RequestContext,
        prefix: &str,
    ) -> Result<Vec<String>, String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.list_keys(ctx, prefix)
                .await
                .map_err(|e| format!("KeyValue list failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Put with TTL operation helper
    pub async fn put_keyvalue_with_ttl(
        &self,
        ctx: &RequestContext,
        key: &str,
        value: Vec<u8>,
        ttl_secs: u64,
    ) -> Result<(), String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.put_with_ttl(ctx, key, value, std::time::Duration::from_secs(ttl_secs))
                .await
                .map_err(|e| format!("KeyValue put_with_ttl failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Get TTL for a key (returns remaining seconds, or 0 if no TTL / key not found)
    pub async fn get_keyvalue_ttl(&self, ctx: &RequestContext, key: &str) -> Result<u64, String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.get_ttl(ctx, key)
                .await
                .map(|opt| opt.map(|d| d.as_secs()).unwrap_or(0))
                .map_err(|e| format!("KeyValue get_ttl failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Compare-and-swap operation helper (returns true if swap was applied)
    pub async fn cas_keyvalue(
        &self,
        ctx: &RequestContext,
        key: &str,
        expected: Option<Vec<u8>>,
        new_value: Vec<u8>,
    ) -> Result<bool, String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.cas(ctx, key, expected, new_value)
                .await
                .map_err(|e| format!("KeyValue CAS failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Atomic increment operation helper (returns new value)
    pub async fn increment_keyvalue(
        &self,
        ctx: &RequestContext,
        key: &str,
        delta: i64,
    ) -> Result<i64, String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.increment(ctx, key, delta)
                .await
                .map_err(|e| format!("KeyValue increment failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Multi-get: fetch multiple keys in one call (returns values in same order as keys)
    pub async fn multi_get_keyvalue(
        &self,
        ctx: &RequestContext,
        keys: &[&str],
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.multi_get(ctx, keys)
                .await
                .map_err(|e| format!("KeyValue multi_get failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Multi-put: store multiple key-value pairs atomically
    pub async fn multi_put_keyvalue(
        &self,
        ctx: &RequestContext,
        pairs: &[(&str, Vec<u8>)],
    ) -> Result<(), String> {
        if let Some(kv) = &self.keyvalue_store {
            kv.multi_put(ctx, pairs)
                .await
                .map_err(|e| format!("KeyValue multi_put failed: {}", e))
        } else {
            Err("KeyValue store not configured".to_string())
        }
    }

    /// Set a durable alarm for this actor at an absolute timestamp.
    ///
    /// The alarm is stored as a reminder and delivered as an `__alarm__` message only by the
    /// node's reminder service, which this wakes so the alarm is not left waiting for its next
    /// poll tick.
    ///
    /// # Errors
    /// A guest-facing message when no journal storage is configured, the time is before the
    /// epoch or beyond year 9999 (or overflows), or storing the reminder fails.
    pub async fn alarm_set(&self, actor_id: &str, timestamp_ms: u64) -> Result<(), String> {
        use plexspaces_proto::prost_types::Timestamp;
        let storage = match &self.journal_storage {
            Some(s) => s,
            None => return Err("Journal storage not configured for alarm".to_string()),
        };
        let seconds = i64::try_from(timestamp_ms / 1000)
            .map_err(|_| format!("alarm_set rejected: time {timestamp_ms}ms overflows"))?;
        let ts = Timestamp {
            seconds,
            nanos: ((timestamp_ms % 1000) * 1_000_000) as i32,
        };
        plexspaces_journaling::validate_fire_time(&ts)
            .map_err(|e| format!("alarm_set rejected: {e}"))?;
        let registration = plexspaces_proto::timer::v1::ReminderRegistration {
            actor_id: actor_id.to_string(),
            reminder_name: ALARM.to_string(),
            interval: None,
            first_fire_time: Some(ts),
            callback_data: Vec::new(),
            max_occurrences: 1,
            tenant_id: self.tenant_id.clone(),
            namespace: self.default_namespace.clone(),
        };
        let state = plexspaces_proto::timer::v1::ReminderState {
            registration: Some(registration),
            last_fired: None,
            next_fire_time: Some(ts),
            fire_count: 0,
            delivery_attempts: 0,
            is_active: true,
        };
        storage
            .register_reminder(self.request_context(), &state)
            .await
            .map_err(|e| format!("alarm_set failed: {}", e))?;
        if let Some(wake) = &self.reminder_wake {
            wake.notify_one();
        }
        Ok(())
    }

    /// Get the scheduled alarm timestamp in milliseconds (0 if none).
    ///
    /// While the reminder service is delivering the alarm it leases it by moving the stored
    /// fire time forward, so a read during that window reports the lease expiry, not the
    /// alarm time; the store keeps no separate field to tell them apart.
    pub async fn alarm_get(&self, actor_id: &str) -> Result<u64, String> {
        let storage = match &self.journal_storage {
            Some(s) => s,
            None => return Ok(0),
        };
        let reminders = storage
            .load_reminders(self.request_context(), actor_id)
            .await
            .map_err(|e| format!("alarm_get failed: {}", e))?;
        let alarm = reminders.iter().find(|r| {
            r.registration
                .as_ref()
                .map(|reg| reg.reminder_name == ALARM)
                .unwrap_or(false)
        });
        match alarm.and_then(|r| r.next_fire_time.as_ref()) {
            Some(ts) => plexspaces_journaling::validate_fire_time(ts)
                .map_err(|e| format!("alarm_get failed: {e}")),
            None => Ok(0),
        }
    }

    /// Delete the durable alarm for this actor
    pub async fn alarm_delete(&self, actor_id: &str) -> Result<(), String> {
        let storage = match &self.journal_storage {
            Some(s) => s,
            None => return Ok(()),
        };
        storage
            .unregister_reminder(self.request_context(), actor_id, ALARM)
            .await
            .map_err(|e| format!("alarm_delete failed: {}", e))
    }

    /// Send message and wait for reply via message sender if available
    pub async fn ask(
        &self,
        from: &str,
        to: &str,
        message_type: &str,
        payload: Vec<u8>,
        timeout_ms: u64,
    ) -> Result<Vec<u8>, GuestSendError> {
        if let Some(sender) = &self.message_sender {
            sender
                .ask(from, to, message_type, payload, timeout_ms)
                .await
        } else {
            Err("Message sender not configured for ask".into())
        }
    }

    /// Spawn a new actor via message sender if available
    pub async fn spawn_actor(
        &self,
        from: &str,
        module_ref: &str,
        role: String,
        args: Vec<(String, String)>,
        actor_name: Option<String>,
    ) -> Result<String, String> {
        if let Some(sender) = &self.message_sender {
            sender
                .spawn_actor(from, module_ref, role, args, actor_name)
                .await
        } else {
            Err("Message sender not configured for spawn_actor".to_string())
        }
    }

    /// Create a shard group through the framework actor service.
    pub async fn create_shard_group(
        &self,
        ctx: &RequestContext,
        req: CreateShardGroupRequest,
    ) -> Result<CreateShardGroupResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.create_shard_group(ctx, req).await
        } else {
            Err("Actor service not configured for create_shard_group".to_string())
        }
    }

    /// Bulk update a shard group through the framework actor service.
    pub async fn bulk_update_shard_group(
        &self,
        ctx: &RequestContext,
        req: BulkUpdateShardGroupRequest,
    ) -> Result<BulkUpdateShardGroupResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.bulk_update_shard_group(ctx, req).await
        } else {
            Err("Actor service not configured for bulk_update_shard_group".to_string())
        }
    }

    /// Map across a shard group through the framework actor service.
    pub async fn map_shard_group(
        &self,
        ctx: &RequestContext,
        req: MapShardGroupRequest,
    ) -> Result<MapShardGroupResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.map_shard_group(ctx, req).await
        } else {
            Err("Actor service not configured for map_shard_group".to_string())
        }
    }

    /// Scatter-gather through the framework actor service.
    pub async fn scatter_gather(
        &self,
        ctx: &RequestContext,
        req: ScatterGatherRequest,
    ) -> Result<ScatterGatherResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.scatter_gather(ctx, req).await
        } else {
            Err("Actor service not configured for scatter_gather".to_string())
        }
    }

    /// Broadcast a message to all shards in a shard group.
    pub async fn broadcast_shard_group(
        &self,
        ctx: &RequestContext,
        req: BroadcastShardGroupRequest,
    ) -> Result<BroadcastShardGroupResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.broadcast_shard_group(ctx, req).await
        } else {
            Err("Actor service not configured for broadcast_shard_group".to_string())
        }
    }

    /// Reduce shard responses using a built-in framework reduction.
    pub async fn reduce_shard_group(
        &self,
        ctx: &RequestContext,
        req: ReduceShardGroupRequest,
    ) -> Result<ReduceShardGroupResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.reduce_shard_group(ctx, req).await
        } else {
            Err("Actor service not configured for reduce_shard_group".to_string())
        }
    }

    /// Reduce shard responses and broadcast the reduced result back to the group.
    pub async fn all_reduce_shard_group(
        &self,
        ctx: &RequestContext,
        req: AllReduceShardGroupRequest,
    ) -> Result<AllReduceShardGroupResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.all_reduce_shard_group(ctx, req).await
        } else {
            Err("Actor service not configured for all_reduce_shard_group".to_string())
        }
    }

    /// Synchronize all shards in a group at a barrier round.
    pub async fn barrier_shard_group(
        &self,
        ctx: &RequestContext,
        req: BarrierShardGroupRequest,
    ) -> Result<BarrierShardGroupResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.barrier_shard_group(ctx, req).await
        } else {
            Err("Actor service not configured for barrier_shard_group".to_string())
        }
    }

    /// Spawn multiple actors through the framework actor service.
    pub async fn spawn_actors(
        &self,
        ctx: &RequestContext,
        req: SpawnActorsRequest,
    ) -> Result<SpawnActorsResponse, String> {
        if let Some(sender) = &self.message_sender {
            sender.spawn_actors(ctx, req).await
        } else {
            Err("Actor service not configured for spawn_actors".to_string())
        }
    }

    /// Merge a node-local application metrics delta.
    pub async fn merge_application_metrics(
        &self,
        ctx: &RequestContext,
        application_id: &str,
        metrics: ApplicationMetrics,
    ) -> Result<ApplicationMetrics, String> {
        if let Some(sender) = &self.message_sender {
            sender
                .merge_application_metrics(ctx, application_id, metrics)
                .await
        } else {
            Err("Application metrics service not configured".to_string())
        }
    }

    /// Get unified application metrics for a local or remote node.
    pub async fn get_application_metrics(
        &self,
        ctx: &RequestContext,
        application_id: &str,
        node_id: &str,
    ) -> Result<ApplicationMetrics, String> {
        if let Some(sender) = &self.message_sender {
            sender
                .get_application_metrics(ctx, application_id, node_id)
                .await
        } else {
            Err("Application service not configured".to_string())
        }
    }

    /// Get application status from a local or remote node.
    pub async fn get_application_status(
        &self,
        ctx: &RequestContext,
        application_id: &str,
        node_id: &str,
    ) -> Result<(ApplicationInfo, String), String> {
        if let Some(sender) = &self.message_sender {
            sender
                .get_application_status(ctx, application_id, node_id)
                .await
        } else {
            Err("Application service not configured".to_string())
        }
    }

    /// Stop an actor via message sender if available
    pub async fn stop_actor(
        &self,
        from: &str,
        actor_id: &str,
        timeout_ms: u64,
    ) -> Result<(), String> {
        if let Some(sender) = &self.message_sender {
            sender.stop_actor(from, actor_id, timeout_ms).await
        } else {
            Err("Message sender not configured for stop_actor".to_string())
        }
    }

    /// Link two actors via message sender if available
    pub async fn link_actor(
        &self,
        from: &str,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), String> {
        if let Some(sender) = &self.message_sender {
            sender.link_actor(from, actor_id, linked_actor_id).await
        } else {
            Err("Message sender not configured for link_actor".to_string())
        }
    }

    /// Unlink two actors via message sender if available
    pub async fn unlink_actor(
        &self,
        from: &str,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), String> {
        if let Some(sender) = &self.message_sender {
            sender.unlink_actor(from, actor_id, linked_actor_id).await
        } else {
            Err("Message sender not configured for unlink_actor".to_string())
        }
    }

    /// Monitor an actor via message sender if available
    pub async fn monitor_actor(&self, from: &str, actor_id: &str) -> Result<u64, String> {
        if let Some(sender) = &self.message_sender {
            sender.monitor_actor(from, actor_id).await
        } else {
            Err("Message sender not configured for monitor_actor".to_string())
        }
    }

    /// Demonitor an actor via message sender if available
    pub async fn demonitor_actor(&self, from: &str, monitor_ref: u64) -> Result<(), String> {
        if let Some(sender) = &self.message_sender {
            sender.demonitor_actor(from, monitor_ref).await
        } else {
            Err("Message sender not configured for demonitor_actor".to_string())
        }
    }

    /// Drops the monitor references of `from` when it stops (no-op without a message sender).
    pub async fn forget_actor_monitors(&self, from: &str) {
        if let Some(sender) = &self.message_sender {
            sender.forget_actor_monitors(from).await;
        }
    }

    /// Request context of the actor these host functions serve.
    ///
    /// Carries the tenant and default namespace injected at deploy time (never values supplied
    /// by the guest), so every channel operation is isolated to the actor's own scope. It is
    /// the deployed-code context: restricted to the own namespace plus the declared extras.
    ///
    /// Built once per actor: the tenant, namespace and grant are fixed at deploy time, so the
    /// context need not be rebuilt on every channel call.
    pub fn request_context(&self) -> &RequestContext {
        self.channel_state.context.get_or_init(|| {
            RequestContext::deployed_code(
                self.tenant_id.clone(),
                self.default_namespace.clone(),
                &self.grant.allowed_namespaces,
            )
        })
    }

    /// The extra namespaces the application declared (`allowed_namespaces`), besides its own.
    pub(crate) fn allowed_namespaces(&self) -> &[String] {
        &self.grant.allowed_namespaces
    }

    /// Cached counter handles of this actor's channel series.
    #[cfg(feature = "component-model")]
    pub(crate) fn channel_metric_handles(&self) -> &crate::channel_metrics::ChannelMetricHandles {
        &self.channel_state.metrics
    }

    /// Injects the runtime's outbox registry, which shares outbox state between all actors of a
    /// (tenant, namespace) scope.
    pub fn with_outbox_scopes(mut self, scopes: Arc<crate::outbox_scopes::OutboxScopes>) -> Self {
        self.outbox_scopes = Some(scopes);
        self
    }

    /// The outbox state (AIMD limiter, stats, metrics) of this actor's
    /// `(tenant_id, default_namespace)` scope, shared with every other actor of the scope and
    /// kept across re-instantiations, so one tenant's rejections never throttle another tenant.
    ///
    /// # Errors
    /// A message for the guest when no tenant has been injected, no registry is available, or
    /// the registry is full of scopes in use.
    pub fn outbox_scope(&self) -> Result<Arc<crate::outbox_scopes::ScopeOutbox>, String> {
        let scopes = self
            .outbox_scopes
            .as_ref()
            .ok_or_else(|| "outbox unavailable: runtime provides no outbox registry".to_string())?;
        scopes
            .outbox_for(self.request_context())
            .map_err(|e| format!("outbox unavailable: {e}"))
    }

    /// Send message to queue via channel service if available
    pub async fn send_to_queue(
        &self,
        queue_name: &str,
        message_type: &str,
        payload: Vec<u8>,
    ) -> Result<String, ChannelServiceError> {
        if let Some(channel_service) = &self.channel_service {
            let message = Message {
                id: ulid::Ulid::new().to_string(),
                payload,
                message_type: message_type.to_string(),
                ..Default::default()
            };
            channel_service
                .send_to_queue(self.request_context(), queue_name, message)
                .await
        } else {
            Err(channel_not_configured())
        }
    }

    /// Publish message to topic via channel service if available
    pub async fn publish_to_topic(
        &self,
        topic_name: &str,
        message_type: &str,
        payload: Vec<u8>,
    ) -> Result<String, ChannelServiceError> {
        if let Some(channel_service) = &self.channel_service {
            let message = Message {
                id: ulid::Ulid::new().to_string(),
                payload,
                message_type: message_type.to_string(),
                ..Default::default()
            };
            channel_service
                .publish_to_topic(self.request_context(), topic_name, message)
                .await
        } else {
            Err(channel_not_configured())
        }
    }

    /// Receive message from queue via channel service if available.
    ///
    /// `timeout_ms = 0` is a non-blocking poll (`Ok(None)` when the queue is empty), as the WIT
    /// `channel-receive` documents; any other value waits at most that long.
    pub async fn receive_from_queue(
        &self,
        queue_name: &str,
        timeout_ms: u64,
    ) -> Result<Option<(String, Vec<u8>)>, ChannelServiceError> {
        if let Some(channel_service) = &self.channel_service {
            let timeout = std::time::Duration::from_millis(timeout_ms);
            match channel_service
                .receive_from_queue(self.request_context(), queue_name, Some(timeout))
                .await
            {
                Ok(Some(message)) => {
                    let message_type = message.message_type.clone();
                    Ok(Some((message_type, message.payload.clone())))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        } else {
            Err(channel_not_configured())
        }
    }

    /// Subscribe to a topic via channel service if available
    pub async fn subscribe_to_topic(
        &self,
        topic_name: &str,
    ) -> Result<plexspaces_actor::actor_context::MessageStream, ChannelServiceError> {
        let channel_service = self.channel_service.as_ref().ok_or_else(channel_not_configured)?;
        channel_service
            .subscribe_to_topic(self.request_context(), topic_name)
            .await
    }
}

/// The error of a channel call on a node without a channel service.
fn channel_not_configured() -> ChannelServiceError {
    ChannelServiceError::new(ChannelErrorCode::ChannelErrorNotSupported, "Channel service not configured")
}

impl Default for HostFunctions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use plexspaces_channel::ChannelServiceImpl;
    use std::sync::Arc;
    use std::time::Duration;

    const TENANT: &str = "tenant-a";
    const NAMESPACE: &str = "ns-1";

    /// Host functions of an actor deployed for `tenant`/`NAMESPACE`, on a real channel service.
    fn host_on(service: &Arc<ChannelServiceImpl>, tenant: &str) -> HostFunctions {
        HostFunctions::with_channel_service(service.clone())
            .with_tenant(tenant.to_string(), NAMESPACE.to_string())
    }

    fn scope_ctx(tenant: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), NAMESPACE.to_string())
    }

    #[tokio::test]
    async fn task_calls_fail_with_one_text_without_a_sender() {
        let host = HostFunctions::new();
        assert_eq!(host.task_submit("a", "q", "m", b"", "", 0).await, Err(TASKS_UNAVAILABLE.into()));
        assert_eq!(host.task_get("a", "id").await, Err(TASKS_UNAVAILABLE.into()));
        assert_eq!(host.task_cancel("a", "id").await, Err(TASKS_UNAVAILABLE.into()));
    }

    #[test]
    fn test_new() {
        let _host_functions = HostFunctions::new();
        // Successfully creates instance
    }

    #[test]
    fn test_default() {
        let _host_functions = HostFunctions::default();
        // Successfully creates instance via Default
    }

    #[test]
    fn test_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<HostFunctions>();
        assert_sync::<HostFunctions>();
    }

    #[tokio::test]
    async fn test_send_to_queue_with_channel_service() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host_functions = host_on(&service, TENANT);

        let id = host_functions
            .send_to_queue("test-queue", "test-type", b"test payload".to_vec())
            .await
            .unwrap();
        assert!(!id.is_empty());

        let message = service
            .receive_from_queue(&scope_ctx(TENANT), "test-queue", Some(Duration::ZERO))
            .await
            .unwrap()
            .expect("message in the actor's scope");
        assert_eq!(message.message_type.as_str(), "test-type");
        assert_eq!(message.payload.as_slice(), b"test payload");
    }

    #[tokio::test]
    async fn test_send_to_queue_without_channel_service() {
        let host_functions = HostFunctions::new();

        let result = host_functions
            .send_to_queue("test-queue", "test-type", b"test payload".to_vec())
            .await;

        assert_eq!(result.unwrap_err().message, "Channel service not configured");
    }

    #[tokio::test]
    async fn test_publish_to_topic_with_channel_service() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host_functions = host_on(&service, TENANT);
        let mut events = service
            .subscribe_to_topic(&scope_ctx(TENANT), "test-topic")
            .await
            .unwrap();

        let subscribers = host_functions
            .publish_to_topic("test-topic", "event-type", b"event data".to_vec())
            .await
            .unwrap();
        assert_eq!(subscribers, "1");

        let message = events.next().await.expect("event");
        assert_eq!(message.message_type.as_str(), "event-type");
        assert_eq!(message.payload.as_slice(), b"event data");
    }

    #[tokio::test]
    async fn test_publish_to_topic_without_channel_service() {
        let host_functions = HostFunctions::new();

        let result = host_functions
            .publish_to_topic("test-topic", "event-type", b"event data".to_vec())
            .await;

        assert_eq!(result.unwrap_err().message, "Channel service not configured");
    }

    #[tokio::test]
    async fn test_receive_from_queue_with_message() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host_functions = host_on(&service, TENANT);

        host_functions
            .send_to_queue("test-queue", "test-type", b"test payload".to_vec())
            .await
            .unwrap();

        let (msg_type, payload) = host_functions
            .receive_from_queue("test-queue", 1000)
            .await
            .unwrap()
            .expect("message");
        assert_eq!(msg_type, "test-type");
        assert_eq!(payload, b"test payload");
    }

    #[tokio::test(start_paused = true)]
    async fn test_receive_from_queue_times_out_when_empty() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host_functions = host_on(&service, TENANT);
        // Paused time auto-advances to the 100 ms deadline instead of really waiting.
        assert!(host_functions.receive_from_queue("empty-queue", 100).await.unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_receive_with_zero_timeout_polls_without_blocking() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host_functions = host_on(&service, TENANT);
        // A blocking receive would let the outer timeout elapse first (time is paused).
        let polled = tokio::time::timeout(
            Duration::from_secs(3600),
            host_functions.receive_from_queue("empty-queue", 0),
        )
        .await
        .expect("timeout-ms = 0 must not block");
        assert!(polled.unwrap().is_none());

        host_functions.send_to_queue("empty-queue", "t", b"p".to_vec()).await.unwrap();
        assert!(host_functions.receive_from_queue("empty-queue", 0).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_receive_from_queue_without_channel_service() {
        let host_functions = HostFunctions::new();

        let result = host_functions.receive_from_queue("test-queue", 1000).await;

        assert_eq!(result.unwrap_err().message, "Channel service not configured");
    }

    #[tokio::test]
    async fn test_with_services() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host_functions = HostFunctions::with_services(None, Some(service.clone()))
            .with_tenant(TENANT.to_string(), NAMESPACE.to_string());

        host_functions
            .send_to_queue("test-queue", "test-type", b"test".to_vec())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_channel_calls_use_the_actors_tenant_and_namespace() {
        let service = Arc::new(ChannelServiceImpl::new());
        let actor_a = host_on(&service, "tenant-a");
        let actor_b = host_on(&service, "tenant-b");
        let mut events_b = service
            .subscribe_to_topic(&scope_ctx("tenant-b"), "events")
            .await
            .unwrap();

        actor_a.send_to_queue("jobs", "job", b"for-a".to_vec()).await.unwrap();
        actor_a.publish_to_topic("events", "event", b"for-a".to_vec()).await.unwrap();

        // Tenant B addresses the same names but a different scope: nothing is visible to it.
        assert!(actor_b.receive_from_queue("jobs", 0).await.unwrap().is_none());
        assert!(futures::poll!(events_b.next()).is_pending());
        // Tenant A's message sits under tenant A's scope only.
        let (message_type, payload) = actor_a.receive_from_queue("jobs", 0).await.unwrap().unwrap();
        assert_eq!((message_type.as_str(), payload.as_slice()), ("job", &b"for-a"[..]));
    }

    #[tokio::test]
    async fn test_channel_calls_without_a_tenant_are_rejected() {
        let service = Arc::new(ChannelServiceImpl::new());
        let tenantless = HostFunctions::with_channel_service(service.clone());

        let errors = [
            error_of(tenantless.send_to_queue("jobs", "job", b"x".to_vec()).await),
            error_of(tenantless.publish_to_topic("events", "event", b"x".to_vec()).await),
            error_of(tenantless.receive_from_queue("jobs", 0).await),
            error_of(tenantless.subscribe_to_topic("events").await),
        ];
        for error in &errors {
            // `ChannelError::InvalidConfiguration` naming the missing tenant.
            assert!(
                error.starts_with("Invalid configuration:") && error.contains("tenant"),
                "{error}"
            );
        }
        // Nothing was opened under the empty tenant.
        assert_eq!(service.channel_count(), 0);
    }

    /// The error text of a failed host call; panics when the call succeeded.
    fn error_of<T>(result: Result<T, ChannelServiceError>) -> String {
        match result {
            Ok(_) => panic!("expected the host call to fail"),
            Err(error) => error.message,
        }
    }

    #[tokio::test]
    async fn test_calls_after_service_shutdown_fail() {
        let service = Arc::new(ChannelServiceImpl::new());
        let host_functions = host_on(&service, TENANT);
        service.shutdown().await;
        // `ChannelError::ChannelClosed`: shutdown does not silently reopen channels.
        let error = error_of(host_functions.send_to_queue("jobs", "job", b"x".to_vec()).await);
        assert_eq!(error, "Channel closed: channel service is shut down");
        assert_eq!(service.channel_count(), 0);
    }

    #[test]
    fn test_request_context_is_the_injected_scope_not_a_guest_value() {
        let host_functions =
            HostFunctions::new().with_tenant(TENANT.to_string(), NAMESPACE.to_string());
        let ctx = host_functions.request_context();
        assert_eq!((ctx.tenant_id(), ctx.namespace()), (TENANT, NAMESPACE));
        // Built once and reused by every channel call.
        assert!(std::ptr::eq(ctx, host_functions.request_context()));
    }

    #[test]
    fn test_request_context_is_restricted_to_the_own_namespace_and_the_declared_extras() {
        let host_functions = HostFunctions::new()
            .with_tenant(TENANT.to_string(), NAMESPACE.to_string())
            .with_grant(AppGrant {
                allowed_namespaces: vec!["extra".to_string()],
                ..Default::default()
            });
        let ctx = host_functions.request_context();
        assert!(ctx.is_restricted());
        assert!(ctx.authorize_namespace(NAMESPACE).is_ok());
        assert!(ctx.authorize_namespace("extra").is_ok());
        assert!(matches!(
            ctx.authorize_namespace("other"),
            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
        ));

        // Without a declaration only the own namespace is reachable.
        let bare = HostFunctions::new().with_tenant(TENANT.to_string(), NAMESPACE.to_string());
        assert!(matches!(
            bare.request_context().authorize_namespace("extra"),
            Err(plexspaces_common::RequestContextError::NamespaceNotAllowed)
        ));
    }

    async fn alarm_host(wake: Option<Arc<tokio::sync::Notify>>) -> HostFunctions {
        let storage: Arc<dyn JournalStorage> = Arc::new(
            plexspaces_journaling::SqliteJournalStorage::new(":memory:")
                .await
                .unwrap(),
        );
        HostFunctions::with_all_services(
            None, None, None, None, None, None, Some(storage), None, None, None, None,
        )
        .with_tenant(TENANT.to_string(), NAMESPACE.to_string())
        .with_reminder_wake(wake)
    }

    #[tokio::test]
    async fn alarm_set_stores_the_alarm_and_wakes_the_reminder_service() {
        let wake = Arc::new(tokio::sync::Notify::new());
        let host_functions = alarm_host(Some(wake.clone())).await;

        host_functions.alarm_set("actor-1", 4_102_444_800_123).await.unwrap();

        // A wake raised before anyone waits is kept as a permit, so one poll sees it.
        assert!(
            futures::FutureExt::now_or_never(wake.notified()).is_some(),
            "alarm_set must wake the reminder service"
        );
        assert_eq!(host_functions.alarm_get("actor-1").await.unwrap(), 4_102_444_800_123);
        host_functions.alarm_delete("actor-1").await.unwrap();
        assert_eq!(host_functions.alarm_get("actor-1").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn alarm_set_rejects_times_the_reminder_store_cannot_hold() {
        let wake = Arc::new(tokio::sync::Notify::new());
        let host_functions = alarm_host(Some(wake.clone())).await;
        let year_10000_ms = (plexspaces_journaling::MAX_FIRE_TIME_SECONDS as u64 + 1) * 1000;

        for timestamp_ms in [year_10000_ms, u64::MAX] {
            let error = host_functions.alarm_set("actor-1", timestamp_ms).await.unwrap_err();
            assert!(error.contains("alarm_set rejected"), "{error}");
        }
        assert_eq!(host_functions.alarm_get("actor-1").await.unwrap(), 0);
        // Nothing was stored, so nothing woke the service. A wake raised earlier would be kept
        // as a permit, so one poll of `notified()` is a deterministic check (no timeout):
        // `Ready` means a wake was stored, `Pending` means none was.
        assert!(
            futures::FutureExt::now_or_never(wake.notified()).is_none(),
            "a rejected alarm must not wake the reminder service"
        );
    }

    #[test]
    fn reserve_timer_enforces_the_delay_and_the_pending_limit() {
        let host_functions = HostFunctions::new();

        assert_eq!(
            host_functions.reserve_timer(MAX_TIMER_DELAY_MS + 1).unwrap_err(),
            TimerError::DelayTooLong {
                requested_ms: MAX_TIMER_DELAY_MS + 1,
                max_ms: MAX_TIMER_DELAY_MS
            }
        );

        let held: Vec<_> = (0..MAX_PENDING_TIMERS_PER_ACTOR)
            .map(|_| host_functions.reserve_timer(MAX_TIMER_DELAY_MS).unwrap())
            .collect();
        assert_eq!(
            host_functions.reserve_timer(0).unwrap_err(),
            TimerError::TooManyPending {
                limit: MAX_PENDING_TIMERS_PER_ACTOR
            }
        );

        drop(held);
        assert!(host_functions.reserve_timer(0).is_ok(), "dropping the permits frees the slots");
    }

    #[test]
    fn timer_limits_are_per_actor() {
        let a = HostFunctions::new();
        let b = HostFunctions::new();
        let _held: Vec<_> = (0..MAX_PENDING_TIMERS_PER_ACTOR)
            .map(|_| a.reserve_timer(0).unwrap())
            .collect();

        assert_eq!(
            a.reserve_timer(0).unwrap_err(),
            TimerError::TooManyPending { limit: MAX_PENDING_TIMERS_PER_ACTOR }
        );
        assert!(b.reserve_timer(0).is_ok(), "another actor's timers are not affected");
    }

    #[test]
    fn timer_ids_are_unique_and_increasing() {
        let host_functions = HostFunctions::new();
        let ids: Vec<u64> = (0..100).map(|_| host_functions.next_timer_id()).collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn guest_sleep_is_clamped_to_the_maximum() {
        assert_eq!(clamp_guest_sleep_ms(0), 0);
        assert_eq!(clamp_guest_sleep_ms(250), 250);
        assert_eq!(clamp_guest_sleep_ms(MAX_GUEST_SLEEP_MS), MAX_GUEST_SLEEP_MS);
        assert_eq!(clamp_guest_sleep_ms(u64::MAX), MAX_GUEST_SLEEP_MS);
    }

    #[tokio::test]
    async fn http_fetch_checks_the_declared_links_before_anything_else() {
        let undeclared = HostFunctions::new().with_grant(AppGrant {
            allowed_service_links: ["declared".to_string()].into_iter().collect(),
            ..Default::default()
        });
        // No outbound client is configured, yet the undeclared link is what is reported.
        let error = undeclared
            .http_fetch("other", "GET", "/", HttpFetchRequest::default())
            .await
            .unwrap_err();
        assert_eq!(error, HttpFetchError::LinkNotDeclared("other".to_string()));

        let error = undeclared
            .http_fetch("declared", "GET", "/", HttpFetchRequest::default())
            .await
            .unwrap_err();
        assert_eq!(error, HttpFetchError::ClientNotConfigured);

        let none_declared = HostFunctions::new();
        let error = none_declared
            .http_fetch("declared", "GET", "/", HttpFetchRequest::default())
            .await
            .unwrap_err();
        assert_eq!(error, HttpFetchError::LinkNotDeclared("declared".to_string()));
    }

    /// A client whose link `restricted` is open to tenant `acme` only.
    struct AclClient;

    #[async_trait::async_trait]
    impl plexspaces_actor::OutboundHttpClient for AclClient {
        async fn execute(
            &self,
            _link_name: &str,
            request: plexspaces_actor::OutboundHttpRequest,
        ) -> Result<
            plexspaces_actor::OutboundHttpResponse,
            plexspaces_actor::OutboundHttpClientError,
        > {
            Ok(plexspaces_actor::OutboundHttpResponse {
                request_id: request.request_id,
                status: 200,
                headers: vec![],
                body: vec![],
            })
        }

        async fn link_allows_tenant(&self, link_name: &str, tenant_id: &str) -> bool {
            link_name != "restricted" || tenant_id == "acme"
        }
    }

    fn host_of(tenant: &str) -> HostFunctions {
        let mut host = HostFunctions::new()
            .with_tenant(tenant.to_string(), "ns".to_string())
            .with_grant(AppGrant {
                allowed_service_links: ["restricted".to_string(), "open".to_string()]
                    .into_iter()
                    .collect(),
                ..Default::default()
            });
        host.outbound_http_client = Some(Arc::new(AclClient));
        host
    }

    #[tokio::test]
    async fn http_fetch_enforces_the_links_tenant_allow_list_with_the_hosts_own_tenant() {
        let acme = host_of("acme");
        assert!(acme
            .http_fetch("restricted", "GET", "/", HttpFetchRequest::default())
            .await
            .is_ok());

        let globex = host_of("globex");
        let error = globex
            .http_fetch("restricted", "GET", "/", HttpFetchRequest::default())
            .await
            .unwrap_err();
        assert_eq!(error, HttpFetchError::TenantNotAllowed("restricted".to_string()));
        assert!(globex
            .http_fetch("open", "GET", "/", HttpFetchRequest::default())
            .await
            .is_ok());
    }
}
