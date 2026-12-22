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

//! The actor runtime of PlexSpaces: actors, references to them, the registry that finds them,
//! supervision, and the service traits other crates plug into.
//!
//! # Main modules
//!
//! - `actor_instance`: runs one actor (mailbox loop, lifecycle, facets, journaling).
//! - `actor_ref`: `ActorRef`, the handle used to `tell` / `ask`; local, routed or remote.
//! - `actor_registry`: finds actors by id and routes messages to local or remote nodes.
//! - `actor_context`: what a running actor can do (send, spawn, use services).
//! - `behavior`: GenServer, GenEvent, GenStateMachine and Workflow behaviors.
//! - `supervisor`: restarts failed children by strategy.
//! - `service_locator_trait`: the `ServiceLocator` trait that gives access to node services.
//! - `grpc_connection_manager`: shared, authenticated gRPC channels to other nodes.
//! - `facet_config` / `facet_factories`: build facets (optional actor features) from proto config.
//! - `health` and `prometheus_text`: health checks and metrics helpers.
//!
//! # How `ActorRef::tell` reaches a mailbox
//!
//! 1. `tell` fills in a request id and dispatches on the kind of reference.
//! 2. Local: check namespace and visibility, then put the message in the actor's mailbox.
//! 3. Routed: ask the `ActorRegistry` where the actor is, then deliver locally or remotely.
//! 4. Remote: forward through the registry to the target node over gRPC.
//! 5. The actor's message loop in `actor_instance` takes the message from the mailbox and runs
//!    the behavior.
//!
//! Tenant and namespace checks happen on every path, so callers always pass a `RequestContext`.

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod actor_types;
pub use actor_types::{Actor, ActorError, BehaviorContext, BehaviorError, BehaviorType};

pub mod behavior_factory;
pub use behavior_factory::{BehaviorFactory, BehaviorFactoryError, BehaviorRegistry};

pub use plexspaces_service_traits::{DiscoverCursor, ObjectKey, MAX_KEY_FIELD_LEN, MAX_TOKEN_LEN};

pub mod actor_context;
pub use actor_context::{
    ActorContext, ActorService, ChannelService, DiscoverOptions, HeartbeatFailureOutcome,
    ObjectRegistration, ObjectRegistry, ObjectRegistryHealthStatus, ProcessGroupService,
    RegisterResult, StaleObservation, TupleSpaceProvider,
};

pub mod actor_monitor;
pub use actor_monitor::{
    create_down_message, create_exit_message, create_ping_message, create_pong_message,
    exit_reason_to_string, group_state_queries, inactive_actors, is_ctrl_message,
    start_monitor_gc_task, ActorMonitor, ActorStateQuery, GrpcRemoteActorStates,
    LocalOnlyActorService, MonitorLink, RemoteActorStates, ACTOR_STATES_REQUEST_TIMEOUT,
    CTRL_MSG_PREFIX, MAX_ACTOR_STATES_PER_REQUEST,
};

pub mod actor_visibility;
pub use actor_visibility::{
    check_actor_visibility_for_messaging, claimed_sender_reachable_for_messaging,
    enforce_visibility_for_actor_ref_messaging, namespace_reachable_for_messaging,
};

pub mod actor_registry;
pub use actor_registry::{
    ActorQuotaLimits, ActorRegistrationParams, ActorRegistry, ActorRegistryError,
    LifecycleSubscription, LifecycleSubscriptionId, TooManyLifecycleSubscribers,
    DEFAULT_MAX_ACTORS_PER_TENANT, LIFECYCLE_SUBSCRIBER_CAPACITY, MAX_LIFECYCLE_SUBSCRIBERS,
};

pub mod service_trait;
pub use service_trait::{Service, ServiceName};

pub mod service_init_error;
pub use service_init_error::ServiceInitError;

pub mod service_locator_trait;
pub use service_locator_trait::{
    list_all_nodes, list_all_nodes_paged, looks_like_node_address, matching_node_registration,
    ApplicationManager, BlobServiceTrait, NodeRegistryTrait, ServiceLocator, WasmRuntimeTrait,
    WsRegistryTrait,
};

pub mod outbound_http_client;
pub use outbound_http_client::{
    HttpHeader, OutboundHttpClient, OutboundHttpClientError, OutboundHttpRequest,
    OutboundHttpResponse,
};

pub mod node_connectivity;
pub use node_connectivity::{ConnectNodesResult, NodeConnectivity};

pub mod grpc_request_context;
mod namespace_authorization;
pub use grpc_request_context::{
    apply_request_context_to_grpc_metadata, request_context_from_grpc_call,
    request_context_from_grpc_metadata, request_context_from_grpc_request, request_context_status,
    AuthLayerApplied, AuthenticatedNodeCall, FallbackStatus, NodeCallKind,
    ALLOWED_NAMESPACES_HEADER, NODE_CALLER_HEADER, NODE_CALL_KIND_HEADER,
};

pub mod application_node_trait;
pub use application_node_trait::ApplicationNode;

pub mod grpc_compression;
pub use grpc_compression::GrpcCompression;

pub mod clients_manager;
pub use clients_manager::ClientsManager;
pub mod grpc_connection_manager;
pub use grpc_connection_manager::{
    GrpcConnectionManager, NodeChannel, NodeTokenError, NodeTokenInterceptor, NodeTokenSource,
    ServiceType, GRPC_CONNECT_TIMEOUT,
};

pub mod grpc_transport_client;
pub use grpc_transport_client::{
    actor_service_channel, internal_request, scoped_request, GrpcActorTransportClient,
    GrpcNodeTransportClient,
};

pub mod object_registrations;

pub mod object_registry;

pub use plexspaces_service_traits::MessageSender;

pub use plexspaces_facet::ExitReason;
pub use plexspaces_proto::v1::actor::ExitAction;

pub mod virtual_actor_lifecycle_facet;
pub use virtual_actor_lifecycle_facet::{VirtualActorLifecycleFacet, VirtualActorLifecycleState};

pub mod virtual_actor_manager;
pub use virtual_actor_manager::{
    wasm_init_payload, VirtualActorError, VirtualActorManager, VirtualActorMetadata,
};

pub mod virtual_actor_registration;
pub use virtual_actor_registration::{
    proto_facets_for_registration, register_virtual_actor_definition,
    register_virtual_actor_type_consistent, VirtualActorTypeSpec,
};

pub mod actor_state_checker;
pub use actor_state_checker::ActorStateHandle;

pub mod facet_service_wrapper;
pub use facet_service_wrapper::{FacetManagerServiceWrapper, FacetRegistryServiceWrapper};

pub mod message_metrics;
pub use message_metrics::ActorMetrics;

pub mod metrics_service_access;
#[cfg(any(test, feature = "test-support"))]
pub use metrics_service_access::FixedMetricsText;
pub use metrics_service_access::{MetricScopeAdmission, MetricsServiceAccess, NoMetricScopes};

pub mod metric_scopes;
pub use metric_scopes::{
    BoundedScopes, ScopeLabels, MAX_METRIC_SCOPES, MAX_SCOPES_PER_TENANT, OTHER_SCOPE_LABEL,
};

pub mod monitoring;

pub mod process_metrics;
pub use process_metrics::{ProcessResourceSampler, ProcessResourceSnapshot};

pub mod prometheus_text;
pub use prometheus_text::{
    actor_metrics_from_exposition_for_namespace, local_prometheus_recorder_chart_summary,
    max_histogram_bucket_upper_bound_for_labels, overlay_node_operational_counters_from_exposition,
    sum_counter_all_label_sets, sum_counter_for_labels, sum_sample_values_all_series,
    sum_sample_values_for_labels, LocalPrometheusRecorderChartSummary,
};

pub mod reply_waiter;

pub mod pending_asks;
pub use pending_asks::PendingAsks;

pub mod secret_masker;
pub use secret_masker::{mask_map_secrets, mask_release_spec, SecretMasker, DEFAULT_MASK};

pub use plexspaces_service_traits::{
    wasm_root_supervisor_actor_type_from_application_name,
    wasm_worker_actor_type_from_application_name, ActorId, ActorIdError, TEMP_SENDER_ACTOR_TYPE,
    TEMP_SENDER_PREFIX,
};

pub mod facet_config;
pub use facet_config::{
    create_facet_from_proto, create_facets_from_proto, validate_facet_types, FacetCreateError,
};

pub mod facet_factories;
pub use facet_factories::{
    BlobStorageFacetFactory, EventEmitterFacetFactory, HttpClientFacetFactory,
    KeyValueFacetFactory, LocatorOutboundHttpClient, LockFacetFactory, LoggingFacetFactory,
    MetricsFacetFactory, ProcessGroupFacetFactory, RegistryFacetFactory, SecretsFacetFactory,
    StatelessWorkerFacetFactory, StreamingFacetFactory, TransactionFacetFactory,
};

/// Health checking, reporting and the health service.
pub mod health;
pub use health::checker as health_checker;
pub use health::checker::{
    check_within_timeout, run_health_check, HealthCheckContext, HealthCheckError,
    HealthCheckResult, HealthChecker,
};
pub use health::reporter as health_reporter;
pub use health::reporter::HealthReporter;
pub use health::service as health_service;
pub use health::service::{
    HealthSnapshot, InFlightGuard, InFlightRequests, PlexSpacesHealthReporter, ShutdownHook,
};

// Re-exports of the types actor APIs expose
pub use plexspaces_common::{RequestContext, RequestContextError, RequestContextExt};
pub use plexspaces_facet::FacetManager;
pub use plexspaces_keyvalue::locks::{LockError, LockManager, LockResult};
pub use plexspaces_proto::actor::v1::ActorSpawnSpec;
pub use plexspaces_proto::common::v1::Message;
pub use plexspaces_proto::locks::prv::{
    AcquireLockOptions, Lock, ReleaseLockOptions, RenewLockOptions,
};
pub use plexspaces_service_traits::{ActorStateChecker, SpawnedActorRef};

/// OTP-style actor behaviors (GenServer, GenEvent, GenStateMachine, Workflow).
pub mod behavior;
pub use behavior::{
    EventHandler, GenEventBehavior, GenServer, GenStateMachineBehavior, MessageType,
    MessageTypeExt, MockBehavior, StateHandler, Workflow,
};

mod actor_instance;
// ActorInstance is the runtime actor container; Actor (above) is the behavior trait.
pub use actor_instance::{ActorInstance, ActorState};

pub mod resource;

// Actor reference (the full-featured handle; the data-only one is `SpawnedActorRef`)
pub mod actor_ref;
pub use actor_ref::{ActorRef, ActorRefError, ROUTING_FAILURE_REASONS};

pub mod typed_refs;
pub use typed_refs::{
    EventError, EventRef, FsmError, FsmRef, GenServerError, GenServerRef, WorkflowRef,
    WorkflowRefError, DEFAULT_CALL_TIMEOUT, DEFAULT_FSM_TIMEOUT, DEFAULT_OPERATION_TIMEOUT,
    DEFAULT_RUN_TIMEOUT,
};

pub mod builder;
pub use builder::ActorBuilder;

pub mod actor_factory;
pub use actor_factory::{ActorFactory, ActorFactoryError};
pub mod actor_factory_impl;
pub use actor_factory_impl::ActorFactoryImpl;

#[cfg(any(test, feature = "test-support"))]
pub mod namespace_test_callers;
#[cfg(test)]
mod recording_sender;
#[cfg(any(test, feature = "test-support"))]
pub mod test_metrics;

// Test stub for ServiceLocator; never part of a production build.
#[cfg(any(test, feature = "test-support"))]
mod test_service_locator;
#[cfg(any(test, feature = "test-support"))]
pub use test_service_locator::TestServiceLocatorStub;
#[cfg(any(test, feature = "test-support"))]
mod test_object_registry;
#[cfg(any(test, feature = "test-support"))]
pub use test_object_registry::{in_memory_object_registry, in_memory_object_registry_with_clock};
#[cfg(any(test, feature = "test-support"))]
mod hangs_on_terminate;
#[cfg(any(test, feature = "test-support"))]
pub use hangs_on_terminate::HangsOnTerminate;

pub mod supervisor;
pub use supervisor::{
    sleep_unless_shut_down, ChildCount, ChildInfo, RestartPolicy, SupervisedChild,
    SupervisionStrategy, Supervisor, SupervisorBuilder, SupervisorError, SupervisorEvent,
    SupervisorEventType,
};

pub mod child_spec;
pub use child_spec::{ChildSpec, ProtoRestartPolicy, ShutdownSpec, StartFn, StartedChild};

// Stateless helpers for parallel / collective shard-group operations
pub mod parallel;

pub use plexspaces_proto::supervision::v1::SupervisorStats;

pub mod process_groups;
pub use process_groups::{ProcessGroupError, ProcessGroupRegistry};

pub mod tracing_gate;
pub use tracing_gate::TracingGate;
