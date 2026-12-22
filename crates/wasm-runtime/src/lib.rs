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

//! WebAssembly Component Model runtime that runs actor business logic (Rust, Go, Python,
//! TypeScript) inside a wasmtime sandbox. The framework stays Rust; only the actor code is WASM.
//! See `docs/wasm-deployment.md` and `docs/wit-design.md`.
//!
//! Design notes:
//! - Code and state are separate: modules are cached by content hash (see [`ModuleCache`]), so
//!   moving an actor transfers only its state.
//! - One wasmtime `Store` per actor for its whole life; limits (memory, fuel, stack) come from
//!   [`ResourceLimits`].
//! - Sandboxing: a guest can only call the host interfaces the host links, and
//!   `host-http.http-fetch` only reaches the service links its application declares.
//! - Not here: VM management (`crates/firecracker`), application deployment (node/application
//!   layer).
//! - Contracts live in `proto/plexspaces/v1/wasm.proto` and `wit/`.
//!
//! Key types: [`WasmRuntime`] (load and instantiate modules), [`HostFunctions`] (what guests may
//! call), [`ResourceLimits`], [`ModuleCache`].
//!
//! # Examples
//!
//! Load a module, instantiate an actor, send it a message and snapshot its state:
//! ```rust,no_run
//! use plexspaces_wasm_runtime::{WasmRuntime, WasmConfig, ResourceLimits};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let runtime = WasmRuntime::new().await?;
//! let module_bytes = std::fs::read("actor.wasm")?;
//! let module = runtime.load_module("counter-actor", "1.0.0", &module_bytes).await?;
//!
//! let config = WasmConfig {
//!     limits: ResourceLimits {
//!         max_memory_bytes: 16 * 1024 * 1024,  // 16MB
//!         max_fuel: 10_000_000_000,            // 10 billion fuel units
//!         ..Default::default()
//!     },
//!     ..Default::default()
//! };
//!
//! let actor_id = plexspaces_actor::ActorId::new("actor-001", "counter", "default", "node-1")?;
//! let initial_state = vec![]; // Empty state for new actor
//! let instance = runtime
//!     .instantiate(
//!         module, actor_id, &initial_state, config,
//!         None, None, None, None, None, None, None, None, None, None, None,
//!     )
//!     .await?;
//!
//! let from = "caller-actor";
//! let message_type = "increment";
//! let payload = vec![];
//! let response = instance.handle_message(from, message_type, payload).await?;
//!
//! let state = instance.snapshot_state().await?;
//! # Ok(())
//! # }
//! ```
//!
//! Declared HTTP links:
//! ```rust
//! use plexspaces_common::AppGrant;
//! use plexspaces_wasm_runtime::WasmConfig;
//!
//! // `host-http.http-fetch(link-name, ...)` only reaches the links the application
//! // declares in `ApplicationSpec.required_service_links`; the default is none.
//! let config = WasmConfig {
//!     grant: AppGrant {
//!         allowed_service_links: ["payments-api".to_string()].into_iter().collect(),
//!         ..Default::default()
//!     },
//!     ..Default::default()
//! };
//! assert!(config.grant.allowed_service_links.contains("payments-api"));
//! ```

#![warn(missing_docs)]
#![warn(clippy::all)]

// Module declarations
#[cfg(feature = "component-model")]
pub(crate) mod channel_metrics;
pub(crate) mod channel_subscriptions;
#[cfg(feature = "component-model")]
pub mod component_host;
pub mod deployment_service;
pub mod error;
pub mod grpc_service;
pub mod guest_journal;
pub mod host_functions;
pub mod instance;
pub mod memory;
pub mod module_cache;
pub mod outbox_host;
pub mod outbox_scopes;
pub mod resource_limits;
pub mod runtime;
pub mod simple_component_host;

// Re-export ModuleCache for external use
pub use module_cache::ModuleCache;

// Re-exports
pub use deployment_service::WasmDeploymentService;
pub use error::{WasmError, WasmResult};
pub use grpc_service::WasmRuntimeServiceImpl;
pub use host_functions::{GuestMessageSender, GuestSendError, HostFunctions, SendErrorKind, ALARM};
pub use instance::{ExecutionBudget, HostLinkers, InstanceContext, WasmInstance};
pub use resource_limits::ResourceLimits;
pub use runtime::{WasmModule, WasmRuntime};

/// Canonical log message when a actor-world handle() fails.
/// Used so tests and logs can assert/check for this message; full backtrace is only at DEBUG.
pub const SIMPLE_ACTOR_HANDLE_FAILED_LOG_MESSAGE: &str = "Simple actor handle() call failed";

/// Default cap on simultaneous Wasmtime instantiations per runtime: enough parallelism for a
/// spawn burst without letting hundreds of compiles and linkers contend for CPU and memory.
pub const DEFAULT_MAX_CONCURRENT_INSTANTIATIONS: u32 = 7;

/// WASM actor configuration: resource limits plus the deploy-time scope of the instance
#[derive(Clone)]
pub struct WasmConfig {
    /// Resource limits (memory, fuel, CPU time)
    pub limits: ResourceLimits,

    /// Configuration profile name (e.g., "default", "untrusted", "trusted")
    pub profile_name: String,

    /// Enable checkpoint/restore durability (load on init, save on terminate).
    /// Off by default for performance; enable when actor state must survive restarts.
    pub durability_enabled: bool,

    /// Maximum concurrent Wasmtime instantiations (initial and re-instantiation) per runtime.
    /// Back-pressure for spawn bursts: extra instantiations wait for a permit instead of
    /// exhausting CPU and memory. `None` uses [`DEFAULT_MAX_CONCURRENT_INSTANTIATIONS`].
    pub max_concurrent_instantiations: Option<u32>,

    /// Shared pool of send_after timer handles for the entire application.
    /// When set, all timers spawned by any actor in this application register here.
    /// On undeploy, the application calls cancel_all() on this pool to abort all pending timers.
    pub shared_timer_pool:
        Option<std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>>,

    /// Trusted tenant ID for this WASM application instance; required, instantiation fails
    /// without it. Comes from JWT at gRPC deploy time or from app-config.toml for file-copy
    /// deploys. Injected into HostFunctions so WIT host calls never trust guest-supplied tenant_id.
    pub tenant_id: String,

    /// Namespace for this WASM application instance. Host calls always run in it; the
    /// namespace a guest names in a WIT context is ignored.
    pub default_namespace: String,

    /// What the application declared in its `ApplicationSpec`: the service links
    /// (`required_service_links`; `host-http.http-fetch` rejects every other link, so an actor
    /// cannot use another tenant's node-wide link credentials) and the extra namespaces
    /// (`allowed_namespaces`). The default grants no link and no namespace besides the own one.
    pub grant: plexspaces_common::AppGrant,

    /// Id of the node running the application (from NodeConfig). An application registration
    /// of the guest is stored under it; empty outside a node, where such a registration fails.
    pub node_id: String,

    /// Address the node advertises (from NodeConfig). An application registration of the guest
    /// is stored with it; empty outside a node, where such a registration fails.
    pub node_grpc_address: String,

    /// Wake handle of the node's reminder service, raised when a guest stores an alarm.
    /// `None` outside a node (alarms are then only picked up at the service's next poll).
    pub reminder_wake: Option<std::sync::Arc<tokio::sync::Notify>>,
}

impl Default for WasmConfig {
    fn default() -> Self {
        Self {
            limits: ResourceLimits {
                max_memory_bytes: 64 * 1024 * 1024, // 64MB (increased for Python)
                max_stack_bytes: 8 * 1024 * 1024,   // 8MB (required for Python)
                max_fuel: 10_000_000_000,           // 10 billion units
                max_execution_time: None,           // Rely on fuel instead
                max_table_elements: 10_000,
            },
            profile_name: "default".to_string(),
            durability_enabled: false, // Off by default for performance
            max_concurrent_instantiations: Some(DEFAULT_MAX_CONCURRENT_INSTANTIATIONS),
            shared_timer_pool: None,
            tenant_id: String::new(),
            default_namespace: String::new(),
            grant: Default::default(),
            node_id: String::new(),
            node_grpc_address: String::new(),
            reminder_wake: None,
        }
    }
}

/// Convert proto WasmConfig to crate WasmConfig (keeps proto and crate in sync).
impl From<plexspaces_proto::wasm::v1::WasmConfig> for WasmConfig {
    fn from(p: plexspaces_proto::wasm::v1::WasmConfig) -> Self {
        let default = WasmConfig::default();
        Self {
            limits: p.limits.unwrap_or(default.limits),
            profile_name: if p.profile_name.is_empty() {
                default.profile_name
            } else {
                p.profile_name
            },
            durability_enabled: p.durability_enabled,
            max_concurrent_instantiations: if p.max_concurrent_instantiations > 0 {
                Some(p.max_concurrent_instantiations)
            } else {
                default.max_concurrent_instantiations
            },
            shared_timer_pool: None,
            tenant_id: String::new(),
            default_namespace: String::new(),
            grant: Default::default(),
            node_id: String::new(),
            node_grpc_address: String::new(),
            reminder_wake: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wasm_config_default() {
        let config = WasmConfig::default();
        assert_eq!(config.profile_name, "default");
        assert_eq!(config.limits.max_memory_bytes, 64 * 1024 * 1024); // 64MB (for Python)
    }

    #[test]
    fn test_default_config_grants_no_service_link_and_no_extra_namespace() {
        assert_eq!(WasmConfig::default().grant, Default::default());
        let from_proto = WasmConfig::from(plexspaces_proto::wasm::v1::WasmConfig::default());
        assert_eq!(from_proto.grant, Default::default());
    }
}
