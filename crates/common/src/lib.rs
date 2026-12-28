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

//! Common types shared across PlexSpaces crates
//!
//! This crate contains fundamental types that are used by multiple crates
//! to avoid circular dependencies.

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod activation_strategy;
pub mod app_grant;
pub mod app_storage;
pub mod auth_layer;
pub mod blob;
pub mod channel_service;
pub mod circuit_breaker;
pub mod clock;
pub mod config_manager;
pub mod content_disposition;
pub mod elastic_pool;
pub mod event_bus;
pub mod grpc_content_type;
pub mod http_route;
pub mod keyvalue_store;
pub mod metrics_config;
pub mod node_address;
pub mod object_type;
pub mod outbound_http;
pub mod outbox_service;
pub mod paging;
pub mod reachability;
pub mod release_config;
pub mod request_context;
pub mod request_context_ext;
pub mod response_headers;
pub mod retry;
pub mod scope_names;
pub mod secrets;
pub mod security_validator;
mod service_link_url;
pub mod service_name_ext;
pub mod stable_hash;
pub mod storage_config;
pub mod storage_encoding;
pub mod task_service;
pub mod trusted_proxies;
pub mod virtual_actor_config;

pub use activation_strategy::{from_config_str, to_config_str, ActivationStrategy};
pub use app_grant::AppGrant;
pub use app_storage::{app_storage_dir, remove_app_storage_dir, AppStorageError};
pub use auth_layer::{AuthDecision, AuthDecisionSink, AuthLayerApplied, CountedAuthFailure};
pub use clock::{Clock, ManualClock, SystemClock};
pub use config_manager::{config_then_env, get_env, initialize, initialize_with_node_id};
pub use content_disposition::attachment_content_disposition;
pub use grpc_content_type::GrpcKind;
pub use http_route::{assert_unique, RouteAccess, RouteDecl};
pub use keyvalue_store::{KeyValueStore, KeyValueStoreError, KeyValueStoreResult};
pub use node_address::{
    advertised_grpc_address, canonical_node_address_key, dial_endpoint, dialable_node_address,
    is_thin_node_id, node_addresses_equivalent, thin_node_address, thin_node_id,
    THIN_NODE_ID_PREFIX,
};
pub use object_type::parse_object_type;
pub use paging::{
    clamp_page_size, page_window, requested_page_size, validate_storage_limit, Page, PageSizeError,
    PageTokenError, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE,
};
pub use plexspaces_proto::services::prv::ServiceName;
pub use release_config::create_default_release_config;
pub use request_context::{
    RequestContext, RequestContextError, AUTH_REQUIRED_HINT, NAMESPACE_NOT_ALLOWED_MESSAGE,
};
pub use request_context_ext::{
    unauthenticated_deploy_tenant, RequestContextExt, NO_AUTH_TENANT_ID,
};
pub use retry::{compute_backoff, default_retry_policy, should_retry};
pub use scope_names::{
    allowed_namespaces_header_value, holds_any_role, is_valid_role, parse_roles_header, roles_header_value, MAX_ROLE_BYTES, namespace_grant_covers, namespaces_grant_lists,
    normalize_namespace_entries, parse_allowed_namespaces_header, validate_application_id,
    validate_explicit_namespaces, validate_namespace_entries, validate_namespace_name,
    validate_node_client_id, validate_tenant_name, NamespaceListError, ScopeNameError,
    ADMIN_HEADER, ALLOWED_NAMESPACES_HEADER, GROUPS_HEADER, INTERNAL_PUBLICATION_TENANT,
    MAX_NAMESPACE_ENTRIES, MAX_SCOPE_NAME_BYTES, NAMESPACE_HEADER, NAMESPACE_WILDCARD,
    RESERVED_TENANT_NAMES, ROLES_HEADER, TENANT_HEADER, USER_ID_HEADER,
};
pub use security_validator::{
    resolve_jwt_key_source, resolve_jwt_key_source_warning_on_conflict, validate_security_config,
};
pub use service_link_url::{
    canonical_service_link_base_url, validate_service_link_base_url, without_userinfo_and_query,
    ServiceLinkUrlError,
};
pub use service_name_ext::ServiceNameExt;
pub use stable_hash::stable_bucket;
pub use storage_config::{
    effective_storage_provider, resolve_shared_db_backend, sqlite_database_path, SharedDbBackend,
};
pub use storage_encoding::{decode_key_segment, key_segment, numbered_placeholders};
pub use trusted_proxies::{canonical_ip, InvalidTrustedProxy, TrustedProxies};
pub use virtual_actor_config::{
    format_duration, get_activation_strategy, get_max_pool_per_actor_type, parse_duration,
    DEFAULT_ACTIVATION_STRATEGY, DEFAULT_IDLE_TIMEOUT_SECONDS, DEFAULT_MAX_POOL_PER_ACTOR_TYPE,
};
