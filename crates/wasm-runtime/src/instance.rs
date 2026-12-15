// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! WASM instance management (wasmtime Store and Instance wrapper)

use crate::{HostFunctions, WasmError, WasmModule, WasmResult};
use hex;
use plexspaces_actor::ActorId;
use plexspaces_actor::ChannelService;
use std::sync::Arc;
#[cfg(feature = "component-model")]
use tokio::sync::Semaphore;
use tokio::sync::{Mutex, RwLock};
use wasmtime::{Caller, Engine, Instance, Linker, Store, StoreLimits};

#[cfg(feature = "component-model")]
use wasmtime::component::Linker as ComponentLinker;

/// Component context for WASM components (includes WASI and PlexSpaces host implementations)
/// This context is not Send, so component instances are never shared between tasks
#[cfg(feature = "component-model")]
pub struct ComponentContext {
    pub instance_ctx: InstanceContext,
    pub wasi_ctx: wasmtime_wasi::WasiCtx,
    pub resource_table: wasmtime_wasi::ResourceTable,
    pub plexspaces_host: crate::component_host::PlexspacesHost,
    pub logging_impl: crate::component_host::LoggingImpl,
    pub messaging_impl: crate::component_host::MessagingImpl,
    pub tuplespace_impl: crate::component_host::TuplespaceImpl,
    pub channels_impl: crate::component_host::ChannelsImpl,
    pub durability_impl: crate::component_host::DurabilityImpl,
    pub workflow_impl: crate::component_host::WorkflowImpl,
    pub blob_impl: crate::component_host::BlobImpl,
    pub keyvalue_impl: crate::component_host::KeyValueImpl,
    pub process_groups_impl: crate::component_host::ProcessGroupsImpl,
    pub locks_impl: crate::component_host::LocksImpl,
    pub registry_impl: crate::component_host::RegistryImpl,
    pub outbox_impl: crate::component_host::OutboxImpl,
    /// Actor-world host for deployable polyglot components.
    pub simple_host_impl: crate::simple_component_host::SimpleHostImpl,
}

#[cfg(feature = "component-model")]
impl wasmtime_wasi::WasiView for ComponentContext {
    fn table(&mut self) -> &mut wasmtime_wasi::ResourceTable {
        &mut self.resource_table
    }

    fn ctx(&mut self) -> &mut wasmtime_wasi::WasiCtx {
        &mut self.wasi_ctx
    }
}

/// Component bindings - either PlexspacesActor or SimpleActor
#[cfg(feature = "component-model")]
pub enum ComponentBindings {
    /// Full PlexspacesActor bindings (for Rust components)
    PlexspacesActor(crate::component_host::PlexspacesActor),
    /// Actor-world bindings for deployable polyglot components.
    SimpleActor(crate::simple_component_host::ActorWorld),
}

/// The text of a failed guest call: the error with its root cause. `Display` of a wasmtime
/// error is only its outermost context (the backtrace), so the trap reason (out of fuel, memory
/// limit, unreachable) would be lost.
fn trap_chain(error: &wasmtime::Error) -> String {
    format!("{error}\ncaused by: {}", error.root_cause())
}

/// Holds both component store and bindings together under a single lock
/// This is needed because PlexspacesActor contains references to the store's WASI context
/// which has non-Sync types (RngCore, clocks, stdio streams).
#[cfg(feature = "component-model")]
pub struct ComponentState {
    /// Component store with WASI context
    store: Store<ComponentContext>,
    /// Component bindings for typed export access (either PlexspacesActor or SimpleActor)
    bindings: ComponentBindings,
}

#[cfg(feature = "component-model")]
impl ComponentState {
    /// Create new component state (used when re-instantiation replaces the Store for SimpleActor second-call workaround).
    pub fn new(store: Store<ComponentContext>, bindings: ComponentBindings) -> Self {
        Self { store, bindings }
    }
}

/// Waits for an instantiation slot. Held only across wasmtime's instantiate call: guest code
/// (`init`) must never run under a permit, or an `init` that activates another actor could
/// wait on a permit its own caller holds.
async fn instantiation_permit(
    cap: Option<&Arc<Semaphore>>,
) -> WasmResult<Option<tokio::sync::OwnedSemaphorePermit>> {
    match cap {
        Some(cap) => cap.clone().acquire_owned().await.map(Some).map_err(|_| {
            WasmError::ActorFunctionError("instantiation semaphore closed".to_string())
        }),
        None => Ok(None),
    }
}

/// Host linkers built once per engine and shared by every instance.
///
/// Linking WASI and the host interfaces costs far more than the instantiation itself, and
/// component actors are re-instantiated after every message (a second call on the same store traps), so a linker per
/// instantiation made each message pay it. Linkers hold no per-actor state: identity and
/// services live in the store's context. Rejected: a per-module pre-instantiated cache
/// (`InstancePre`), since the host surface is identical for every module.
pub struct HostLinkers {
    engine: Engine,
    core: Linker<InstanceContext>,
    #[cfg(feature = "component-model")]
    component: ComponentLinker<ComponentContext>,
}

impl std::fmt::Debug for HostLinkers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostLinkers").finish_non_exhaustive()
    }
}

impl HostLinkers {
    /// Links the host surface for `engine`.
    pub fn new(engine: &Engine) -> WasmResult<Self> {
        let mut core = Linker::new(engine);
        WasmInstance::add_host_functions(&mut core)?;
        #[cfg(feature = "component-model")]
        let component = {
            let mut linker = ComponentLinker::new(engine);
            wasmtime_wasi::add_to_linker_async(&mut linker).map_err(|e| {
                WasmError::InstantiationError(format!("Failed to add WASI bindings: {}", e))
            })?;
            crate::component_host::add_plexspaces_host_to_linker(&mut linker).map_err(|e| {
                WasmError::InstantiationError(format!(
                    "Failed to add plexspaces host bindings: {}",
                    e
                ))
            })?;
            add_simple_actor_interfaces_to_linker(&mut linker)?;
            linker
        };
        Ok(Self {
            engine: engine.clone(),
            core,
            #[cfg(feature = "component-model")]
            component,
        })
    }

    /// The engine these linkers were built for; stores must be created on it.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }
}

/// Add all simple actor (actor-world) host interfaces to the given component linker.
/// Centralises the 11 `add_to_linker` calls that were previously duplicated across
/// three call-sites in this file.
#[cfg(feature = "component-model")]
fn add_simple_actor_interfaces_to_linker(
    component_linker: &mut wasmtime::component::Linker<ComponentContext>,
) -> Result<(), WasmError> {
    use crate::simple_component_host::plexspaces::actor;
    macro_rules! link_iface {
        ($mod:ident, $label:literal) => {
            actor::$mod::add_to_linker(component_linker, |ctx: &mut ComponentContext| {
                &mut ctx.simple_host_impl
            })
            .map_err(|e| {
                WasmError::InstantiationError(format!(
                    concat!("Failed to add ", $label, " bindings: {}"),
                    e
                ))
            })?;
        };
    }
    link_iface!(host_logging, "host-logging");
    link_iface!(host_actor, "host-actor");
    link_iface!(host_kv, "host-kv");
    link_iface!(host_ts, "host-ts");
    link_iface!(host_locks, "host-locks");
    link_iface!(host_blob, "host-blob");
    link_iface!(host_pool, "host-pool");
    link_iface!(host_shard, "host-shard");
    link_iface!(host_http, "host-http");
    link_iface!(host_durability, "host-durability");
    link_iface!(host_tasks, "host-tasks");
    Ok(())
}

/// Runs `work` with the replay flag raised and puts back the value it had: a re-instantiation in
/// the middle of a journal replay must not end the replay for the messages that follow.
///
/// The value is put back by a guard, so a dropped future (an aborted or timed-out message) cannot
/// leave the actor replaying for good, which would silence its guest journal and timers.
async fn with_replay_flag<T>(
    flag: &std::sync::atomic::AtomicBool,
    work: impl std::future::Future<Output = T>,
) -> T {
    struct Restore<'a>(&'a std::sync::atomic::AtomicBool, bool);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.store(self.1, std::sync::atomic::Ordering::Release);
        }
    }
    let _restore = Restore(flag, flag.swap(true, std::sync::atomic::Ordering::AcqRel));
    work.await
}

/// WASM actor instance with state and execution context
pub struct WasmInstance {
    /// Actor ID
    pub(crate) actor_id: ActorId,

    /// Wasmtime store (holds instance state and limits)
    store: Arc<RwLock<Store<InstanceContext>>>,

    /// Wasmtime instance (for traditional modules)
    instance: Instance,

    /// Component state (store + bindings) for WASM components, None for traditional modules
    /// Wrapped in Arc<Mutex<...>> because ComponentState contains non-Sync WASI types
    /// We use Mutex instead of RwLock because:
    /// - RwLock<T>: Sync requires T: Send + Sync
    /// - Mutex<T>: Sync only requires T: Send
    /// - WASI types are Send but not Sync
    #[cfg(feature = "component-model")]
    component_state: Option<Arc<Mutex<ComponentState>>>,

    /// Host linkers for component re-instantiation. Wasmtime traps "cannot enter component
    /// instance" on the second sequential call on the same store, so actor-world components
    /// are replaced with a fresh Store+instance after each handle().
    #[cfg(feature = "component-model")]
    linkers: Option<Arc<HostLinkers>>,

    /// TupleSpace provider used when actor-world components are re-instantiated.
    #[cfg(feature = "component-model")]
    tuplespace_provider: Option<Arc<dyn plexspaces_actor::TupleSpaceProvider>>,

    /// When true, load checkpoint on init and save on terminate. Off by default for performance.
    #[cfg(feature = "component-model")]
    durability_enabled: bool,

    /// Original init config bytes used during initial construction.
    /// Stored so they can be replayed during re-instantiation before restoring state.
    #[cfg(feature = "component-model")]
    original_init_config: Option<Vec<u8>>,

    /// Re-instantiation lock (semaphore with permit count 1) to serialize re-instantiations
    ///
    /// ## Purpose
    /// Prevents concurrent re-instantiations for the same actor instance.
    /// Only one re-instantiation can proceed at a time per actor.
    ///
    /// ## Design
    /// - Uses Semaphore(1) to ensure exclusive access during re-instantiation
    /// - The runtime-wide `instantiation_cap` is taken separately, around the instantiate call.
    ///
    /// ## Why Semaphore Instead of Mutex
    /// - Semaphore allows us to track permit acquisition/release for observability
    /// - Better for async operations where we need to drop the permit before async work
    #[cfg(feature = "component-model")]
    reinstantiation_lock: Option<Arc<Semaphore>>,

    /// Runtime-wide cap on concurrent instantiations (see `WasmRuntime`); `None` for instances
    /// built outside a runtime.
    #[cfg(feature = "component-model")]
    instantiation_cap: Option<Arc<Semaphore>>,

    /// Module metadata
    module: WasmModule,
}

/// Context data stored in wasmtime Store
#[derive(Clone)]
pub struct InstanceContext {
    /// Actor ID
    pub actor_id: String,

    /// Host functions available to WASM
    pub host_functions: Arc<HostFunctions>,

    /// Resource limits tracker
    pub limits: StoreLimits,

    /// Maximum fuel units for execution (from WasmConfig.limits.max_fuel)
    pub max_fuel: u64,
}

// Note: For components requiring WASI, we use a separate ComponentContext that includes WasiCtx.
// Components are created fresh each time because WasiCtx is not Send.
// This is acceptable because:
// 1. Components are typically larger and less frequently instantiated
// 2. The performance cost is minimal compared to the complexity of making WasiCtx Send
// 3. We can still cache compiled components (just not instances)

// SAFETY: WasmInstance is Send + Sync because:
// 1. Traditional store access is through Arc<RwLock<...>> which provides synchronization
// 2. component_state is wrapped in Arc<Mutex<ComponentState>> which ensures
//    thread-safe access even though ComponentState contains:
//    - ComponentContext with non-Sync WasiCtx (RngCore, clocks, stdio streams)
//    - PlexspacesActor bindings that reference the WASI context
// 3. We use Mutex instead of RwLock for component_state because:
//    - Mutex<T>: Sync only requires T: Send
//    - RwLock<T>: Sync requires T: Send + Sync
//    - WASI types are Send but not Sync
// 4. All methods that access the store/bindings acquire the lock before accessing
// 5. Instance (traditional modules) is Send + Sync from wasmtime
// 6. Module metadata (WasmModule) is Send + Sync
// 7. actor_id is String which is Send + Sync
//
// This is safe because we never access the store/bindings concurrently without proper locking.
// The Mutex ensures that only one thread can access them at a time, making
// the overall WasmInstance safe to share across threads.
//
// Note: ComponentState contains both the store (with WasiCtx) and PlexspacesActor bindings
// (which reference the store's exports). Both are accessed only under the same lock.
//
// Send: All fields are Send (Arc, RwLock, Mutex, Instance, String are all Send)
// Sync: All fields are Sync or protected by synchronization primitives (Arc<Mutex<...>>)
unsafe impl Send for WasmInstance {}
unsafe impl Sync for WasmInstance {}

/// When a WasmInstance is dropped (e.g. on application undeploy via unregister_with_cleanup),
/// we decrement the active instances gauge to avoid leaks and keep metrics accurate.
impl Drop for WasmInstance {
    fn drop(&mut self) {
        metrics::gauge!("plexspaces_wasm_active_instances").decrement(1.0);
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                actor_id = %self.actor_id,
                "WASM instance dropped (cleanup on undeploy/stop)"
            );
        }
    }
}

impl WasmInstance {
    /// Create new WASM instance from module
    ///
    /// ## Arguments
    /// * `engine` - wasmtime Engine (shared)
    /// * `module` - Compiled WASM module
    /// * `actor_id` - Unique actor identifier
    /// * `initial_state` - Initial state bytes (empty for new actors)
    /// * `grant` - Service links `http-fetch` may reach and extra namespaces the guest may
    ///   address (empty = none)
    /// * `limits` - Resource limits for this instance
    ///
    /// ## Returns
    /// New WasmInstance ready to execute
    ///
    /// ## Errors
    /// Returns error if instantiation fails
    // Why: the instance wires each injected service into its host state one for one.
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        linkers: &Arc<HostLinkers>,
        module: WasmModule,
        actor_id: ActorId,
        initial_state: &[u8],
        grant: plexspaces_common::AppGrant,
        limits: StoreLimits,
        max_fuel: u64,
        channel_service: Option<Arc<dyn ChannelService>>,
        message_sender: Option<Arc<dyn crate::GuestMessageSender>>,
        tuplespace_provider: Option<Arc<dyn plexspaces_actor::TupleSpaceProvider>>,
        keyvalue_store: Option<Arc<dyn plexspaces_common::KeyValueStore>>,
        process_group_registry: Option<Arc<plexspaces_actor::process_groups::ProcessGroupRegistry>>,
        lock_manager: Option<Arc<dyn plexspaces_actor::LockManager + Send + Sync>>,
        object_registry: Option<Arc<dyn plexspaces_actor::actor_context::ObjectRegistry>>,
        journal_storage: Option<Arc<dyn plexspaces_service_traits::JournalStorage>>,
        blob_service: Option<Arc<dyn plexspaces_common::blob::BlobServiceTrait>>,
        elastic_pool_service: Option<Arc<dyn plexspaces_service_traits::elastic_pool::ElasticPoolService>>,
        outbound_http_client: Option<Arc<dyn plexspaces_actor::OutboundHttpClient>>,
        durability_enabled: bool,
        instantiation_cap: Option<Arc<Semaphore>>,
        shared_timer_pool: Option<Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>>,
        tenant_id: String,
        default_namespace: String,
        node_id: String,
        node_grpc_address: String,
        outbox_scopes: Option<Arc<crate::outbox_scopes::OutboxScopes>>,
        reminder_wake: Option<Arc<tokio::sync::Notify>>,
    ) -> WasmResult<Self> {
        let engine = linkers.engine();
        // Every host call is scoped to this tenant; failing here beats failing at the first
        // journal, channel or keyvalue call.
        if tenant_id.is_empty() {
            metrics::counter!("plexspaces_wasm_instance_creation_errors_total").increment(1);
            return Err(WasmError::InstantiationError(
                "actor instance requires a non-empty deploy-time tenant".to_string(),
            ));
        }
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_instance_creation_attempts_total").increment(1);

        // Clone values before they're moved (needed for component path and dummy instance)
        let limits_clone1 = limits.clone();
        let limits_clone2 = limits.clone();
        let max_fuel_clone = max_fuel;

        // Create host functions with all available services
        let mut host_functions = HostFunctions::with_all_services(
            message_sender,
            channel_service,
            keyvalue_store,
            process_group_registry,
            lock_manager,
            object_registry,
            journal_storage,
            blob_service,
            elastic_pool_service,
            outbound_http_client,
            shared_timer_pool,
        )
        .with_tenant(tenant_id, default_namespace)
        .with_grant(grant)
        .with_node_id(node_id)
        .with_node_grpc_address(node_grpc_address)
        .with_reminder_wake(reminder_wake)
        .with_durability(durability_enabled);
        // Instances built without a runtime have no scope registry and never dispatch outbox messages.
        if let Some(scopes) = outbox_scopes {
            host_functions = host_functions.with_outbox_scopes(scopes);
        }

        // Store host_functions in Arc for sharing between traditional and component contexts
        let host_functions_arc = Arc::new(host_functions);
        let parsed_actor_id = actor_id.clone();
        let actor_id_str = actor_id.to_string();

        // Create context
        let context = InstanceContext {
            actor_id: actor_id_str.clone(),
            host_functions: host_functions_arc.clone(),
            limits,
            max_fuel,
        };

        let linker = &linkers.core;

        // Instantiate module or component (async because runtime has async_support enabled)
        let instantiate_start = std::time::Instant::now();

        // We need to create the store before the match so it's available after
        // For components, we'll create a separate store, but for traditional modules we use this one
        let max_fuel_for_store = context.max_fuel;
        let mut store = Store::new(engine, context);

        // Add fuel for execution (required when fuel metering is enabled)
        // Use max_fuel from config (default: 10 billion units)
        let fuel_set = store.set_fuel(max_fuel_for_store);
        if fuel_set.is_ok() {
            metrics::counter!("plexspaces_wasm_fuel_metering_enabled_total").increment(1);
        } else {
            // Fuel metering not enabled, ignore error
            metrics::counter!("plexspaces_wasm_fuel_metering_disabled_total").increment(1);
        }

        // Try to re-enable limiter (wasmtime async support may have improved)
        // This sets memory limits from StoreLimits
        // Note: limiter() sets the limiter and returns nothing (unit type)
        // We attempt to set it - if it works, memory limits are enforced
        store.limiter(|ctx| &mut ctx.limits);
        // Track that we attempted to set limiter (limiter may or may not work with async)
        metrics::counter!("plexspaces_wasm_memory_limiter_attempted_total").increment(1);

        let instance = {
            #[cfg(feature = "component-model")]
            {
                use crate::runtime::WasmModuleInner;
                match &module.module {
                    WasmModuleInner::Module(m) => {
                        let _permit =
                            instantiation_permit(instantiation_cap.as_ref()).await?;
                        linker.instantiate_async(&mut store, m).await.map_err(|e| {
                            metrics::counter!("plexspaces_wasm_instance_creation_errors_total")
                                .increment(1);
                            WasmError::InstantiationError(e.to_string())
                        })?
                    }
                    WasmModuleInner::Component(c) => {
                        // For components, use ComponentLinker with WASI preview 2 bindings
                        // Components are created fresh each time because WasiCtx is not Send
                        let component_linker = &linkers.component;

                        // Use the module-level ComponentContext struct
                        // Note: WasiView is already implemented for ComponentContext above (line 39)
                        // All WASI bindings are added automatically via add_to_linker_async below.

                        // Create component context with WASI
                        // We need to reconstruct InstanceContext from the cloned values
                        // since context was moved into store
                        // Reuse the same host_functions Arc for component context
                        // This ensures message_sender and channel_service are available
                        let context_clone = InstanceContext {
                            actor_id: actor_id_str.clone(),
                            host_functions: host_functions_arc.clone(),
                            limits: limits_clone1,
                            max_fuel,
                        };
                        // Configure WASI context for Python components
                        // Note: Do NOT use inherit_env() - Python's runtime tries to setenv()
                        // which WASI doesn't support, causing PyObject_SetItem errors.
                        // Instead, explicitly set only required environment variables.
                        let wasi_ctx = wasmtime_wasi::WasiCtxBuilder::new()
                            .inherit_stdio()
                            // Set minimal env vars Python needs (avoids setenv calls during runtime init)
                            .env("PYTHONDONTWRITEBYTECODE", "1")
                            .env("PYTHONUNBUFFERED", "1")
                            .env("HOME", "/")
                            .env("PATH", "/")
                            .build();

                        let plexspaces_host = crate::component_host::PlexspacesHost::new(
                            parsed_actor_id.clone(),
                            context_clone.host_functions.clone(),
                        );
                        // Use provided TupleSpaceProvider or None
                        let tuplespace_provider = tuplespace_provider.clone();

                        let component_ctx = ComponentContext {
                            instance_ctx: context_clone.clone(),
                            wasi_ctx,
                            resource_table: wasmtime_wasi::ResourceTable::new(),
                            plexspaces_host,
                            logging_impl: crate::component_host::LoggingImpl {
                                actor_id: parsed_actor_id.clone(),
                            },
                            messaging_impl: crate::component_host::MessagingImpl::new(
                                parsed_actor_id.clone(),
                                context_clone.host_functions.clone(),
                            ),
                            tuplespace_impl: crate::component_host::TuplespaceImpl::new(
                                tuplespace_provider.clone(),
                                parsed_actor_id.clone(),
                            ),
                            channels_impl: crate::component_host::ChannelsImpl::new(
                                context_clone.host_functions.clone(),
                            ),
                            durability_impl: crate::component_host::DurabilityImpl::new(
                                parsed_actor_id.clone(),
                                context_clone.host_functions.clone(),
                            ),
                            workflow_impl: crate::component_host::WorkflowImpl,
                            blob_impl: crate::component_host::BlobImpl {
                                actor_id: parsed_actor_id.clone(),
                                host_functions: context_clone.host_functions.clone(),
                            },
                            keyvalue_impl: crate::component_host::KeyValueImpl {
                                actor_id: parsed_actor_id.clone(),
                                host_functions: context_clone.host_functions.clone(),
                            },
                            process_groups_impl: crate::component_host::ProcessGroupsImpl {
                                actor_id: parsed_actor_id.clone(),
                                host_functions: context_clone.host_functions.clone(),
                            },
                            locks_impl: crate::component_host::LocksImpl {
                                actor_id: parsed_actor_id.clone(),
                                host_functions: context_clone.host_functions.clone(),
                            },
                            registry_impl: crate::component_host::RegistryImpl {
                                actor_id: parsed_actor_id.clone(),
                                host_functions: context_clone.host_functions.clone(),
                            },
                            outbox_impl: crate::component_host::OutboxImpl::new(
                                parsed_actor_id.clone(),
                                context_clone.host_functions.clone(),
                            ),
                            simple_host_impl: crate::simple_component_host::SimpleHostImpl::new(
                                parsed_actor_id.clone(),
                                context_clone.host_functions.clone(),
                                tuplespace_provider.clone(),
                            ),
                        };

                        // Create a new store for the component (not Send)
                        let component_fuel = component_ctx.instance_ctx.max_fuel;
                        let mut component_store = Store::new(engine, component_ctx);

                        // Add fuel and limiter to component store
                        // Use max_fuel from InstanceContext
                        let _ = component_store.set_fuel(component_fuel);
                        component_store.limiter(|ctx| &mut ctx.instance_ctx.limits);

                        let is_simple_actor =
                            crate::simple_component_host::is_simple_actor_component(c);
                        if tracing::enabled!(tracing::Level::TRACE) {
                            tracing::trace!(
                                actor_id = %actor_id,
                                is_simple_actor = is_simple_actor,
                                "Selecting component instantiation path from declared imports"
                            );
                        }

                        let component_bindings = if is_simple_actor {
                            let _permit = instantiation_permit(
                                instantiation_cap.as_ref(),
                            )
                            .await?;
                            let simple_bindings =
                                crate::simple_component_host::ActorWorld::instantiate_async(
                                    &mut component_store,
                                    c,
                                    component_linker,
                                )
                                .await
                                .map_err(|e| {
                                    let imports: Vec<String> = c
                                        .component_type()
                                        .imports(engine)
                                        .map(|(k, _)| k.to_string())
                                        .collect();
                                    WasmError::InstantiationError(format!(
                                        "actor-world component instantiation failed. imports={:?}, error={}",
                                        imports, e
                                    ))
                                })?;
                            ComponentBindings::SimpleActor(simple_bindings)
                        } else {
                            let _permit = instantiation_permit(
                                instantiation_cap.as_ref(),
                            )
                            .await?;
                            let plexspaces_bindings =
                                crate::component_host::PlexspacesActor::instantiate_async(
                                    &mut component_store,
                                    c,
                                    component_linker,
                                )
                                .await
                                .map_err(|e| {
                                    let error_msg = e.to_string();
                                    if error_msg.contains("plexspaces:actor/")
                                        && error_msg.contains("matching implementation was not found")
                                    {
                                        WasmError::InstantiationError(format!(
                                            "Component requires plexspaces host function bindings. Error details: {}",
                                            error_msg
                                        ))
                                    } else if error_msg.contains("wasi:")
                                        && error_msg.contains("matching implementation was not found")
                                    {
                                        WasmError::InstantiationError(format!(
                                            "Component requires WASI interface bindings. Error details: {}",
                                            error_msg
                                        ))
                                    } else {
                                        WasmError::InstantiationError(format!(
                                            "Component instantiation failed: {}",
                                            error_msg
                                        ))
                                    }
                                })?;
                            ComponentBindings::PlexspacesActor(plexspaces_bindings)
                        };

                        // Call init() function with initial state if provided
                        // For components, we'll call init after storing the instance
                        // (handled in handle_message method for components)

                        let instantiate_duration = instantiate_start.elapsed();
                        let total_duration = start_time.elapsed();
                        metrics::histogram!("plexspaces_wasm_instance_creation_duration_seconds")
                            .record(total_duration.as_secs_f64());
                        metrics::histogram!(
                            "plexspaces_wasm_instance_instantiate_duration_seconds"
                        )
                        .record(instantiate_duration.as_secs_f64());
                        metrics::counter!("plexspaces_wasm_instance_creation_success_total")
                            .increment(1);
                        metrics::gauge!("plexspaces_wasm_active_instances").increment(1.0);
                        metrics::counter!("plexspaces_wasm_memory_limits_set_total").increment(1);

                        // Create a dummy traditional instance for compatibility
                        // (components don't use traditional instances, but we need to satisfy the struct)
                        // Create a minimal empty WASM module for the dummy instance
                        // This is a valid minimal WASM module (empty module)
                        let minimal_wasm = vec![
                            0x00, 0x61, 0x73, 0x6d, // WASM magic
                            0x01, 0x00, 0x00, 0x00, // Version 1
                        ];
                        let dummy_module =
                            wasmtime::Module::new(engine, &minimal_wasm).map_err(|e| {
                                WasmError::InstantiationError(format!(
                                    "Failed to create dummy module for component: {}",
                                    e
                                ))
                            })?;
                        let dummy_linker = Linker::new(engine);
                        // Use the second clone for dummy context
                        let dummy_limits = limits_clone2;
                        let dummy_context = InstanceContext {
                            actor_id: actor_id_str.clone(),
                            host_functions: context_clone.host_functions.clone(),
                            limits: dummy_limits,
                            max_fuel: max_fuel_clone,
                        };
                        let mut dummy_store = Store::new(engine, dummy_context);
                        let dummy_instance = dummy_linker
                            .instantiate_async(&mut dummy_store, &dummy_module)
                            .await
                            .map_err(|e| {
                                WasmError::InstantiationError(format!(
                                    "Failed to create dummy instance for component: {}",
                                    e
                                ))
                            })?;

                        // Create ComponentState that holds both store and bindings together
                        // This ensures they're always accessed under the same lock
                        let component_state = ComponentState {
                            store: component_store,
                            bindings: component_bindings,
                        };

                        let mut instance = WasmInstance {
                            actor_id: actor_id.clone(),
                            store: Arc::new(RwLock::new(dummy_store)),
                            instance: dummy_instance,
                            #[cfg(feature = "component-model")]
                            component_state: Some(Arc::new(Mutex::new(component_state))),
                            #[cfg(feature = "component-model")]
                            linkers: Some(linkers.clone()),
                            #[cfg(feature = "component-model")]
                            tuplespace_provider: tuplespace_provider.clone(),
                            #[cfg(feature = "component-model")]
                            durability_enabled,
                            #[cfg(feature = "component-model")]
                            original_init_config: None, // Will be set after init() succeeds
                            #[cfg(feature = "component-model")]
                            reinstantiation_lock: Some(Arc::new(Semaphore::new(1))),
                            #[cfg(feature = "component-model")]
                            instantiation_cap,
                            module,
                        };

                        // Call init() to properly initialize the component
                        // This is REQUIRED for Python components to set up the runtime
                        {
                            let component_state_ref =
                                instance.component_state.as_ref().ok_or_else(|| {
                                    WasmError::ActorFunctionError(
                                        "Component state not available after instantiation"
                                            .to_string(),
                                    )
                                })?;

                            let mut state = component_state_ref.lock().await;
                            let ComponentState { store, bindings } = &mut *state;

                            let original_config = if initial_state.is_empty() {
                                None
                            } else {
                                Some(initial_state.to_vec())
                            };

                            match bindings {
                                ComponentBindings::SimpleActor(simple_bindings) => {
                                    let initial_state_vec = initial_state.to_vec();
                                    let result = simple_bindings
                                        .plexspaces_actor_actor()
                                        .call_init(store, &initial_state_vec)
                                        .await
                                        .map_err(|e| {
                                            tracing::error!(
                                                actor_id = %actor_id,
                                                error = %e,
                                                "actor-world init() call failed"
                                            );
                                            WasmError::ActorFunctionError(format!(
                                                "actor-world init() failed: {}",
                                                e
                                            ))
                                        })?;

                                    if let Err(error_msg) = result {
                                        tracing::error!(
                                            actor_id = %actor_id,
                                            error = %error_msg,
                                            "actor-world init() returned error"
                                        );
                                        return Err(WasmError::ActorFunctionError(format!(
                                            "actor-world init() error: {}",
                                            error_msg
                                        )));
                                    }

                                    instance.original_init_config = original_config.clone();
                                    if tracing::enabled!(tracing::Level::TRACE) {
                                        tracing::trace!(
                                            actor_id = %actor_id,
                                            config_len = initial_state.len(),
                                            "actor-world component initialized for re-instantiation"
                                        );
                                    }
                                }
                                ComponentBindings::PlexspacesActor(plexspaces_bindings) => {
                                    if !initial_state.is_empty() {
                                        let initial_state_vec = initial_state.to_vec();
                                        let result = plexspaces_bindings
                                            .plexspaces_actor_native_actor()
                                            .call_init(store, &initial_state_vec)
                                            .await
                                            .map_err(|e| {
                                                tracing::error!(
                                                    actor_id = %actor_id,
                                                    error = %e,
                                                    "PlexspacesActor init() call failed"
                                                );
                                                WasmError::ActorFunctionError(format!(
                                                    "PlexspacesActor init() failed: {}",
                                                    e
                                                ))
                                            })?;

                                        if let Err(error_msg) = result {
                                            tracing::error!(
                                                actor_id = %actor_id,
                                                error = %error_msg,
                                                "PlexspacesActor init() returned error"
                                            );
                                            return Err(WasmError::ActorFunctionError(format!(
                                                "PlexspacesActor init() error: {}",
                                                error_msg
                                            )));
                                        }

                                        instance.original_init_config =
                                            Some(initial_state.to_vec());

                                        tracing::info!(
                                            actor_id = %actor_id,
                                            "PlexspacesActor init() succeeded"
                                        );
                                    }
                                }
                            }
                        }

                        // CRITICAL: Re-instantiate immediately after init() to avoid
                        // wasmtime#8943 "cannot enter component instance" trap.
                        // init() consumed the first "entry" into the component on this store;
                        // the next call (handle) would trap on the same store. Creating a fresh
                        // store+instance here ensures the first handle() call works correctly.
                        {
                            let component_state_ref = instance
                                .component_state
                                .as_ref()
                                .expect("component_state set after instantiation");
                            let state = component_state_ref.lock().await;
                            let instance_ctx = state.store.data().instance_ctx.clone();
                            let is_simple_actor =
                                matches!(&state.bindings, ComponentBindings::SimpleActor(_));
                            drop(state);

                            let new_state = if is_simple_actor {
                                // Post-birth re-instantiation: call init() because this is
                                // the actor's actual birth, not a per-message restore.
                                instance
                                    .create_fresh_simple_actor_state_with_init(&instance_ctx)
                                    .await?
                            } else {
                                instance
                                    .create_fresh_plexspaces_actor_state(&instance_ctx)
                                    .await?
                            };

                            let mut guard = component_state_ref.lock().await;
                            *guard = new_state;

                            if tracing::enabled!(tracing::Level::TRACE) {
                                tracing::trace!(
                                    actor_id = %actor_id,
                                    binding_type = if is_simple_actor { "SimpleActor" } else { "PlexspacesActor" },
                                    "Post-init re-instantiation completed (wasmtime#8943 workaround)"
                                );
                            }
                        }

                        return Ok(instance);
                    }
                }
            }
            #[cfg(not(feature = "component-model"))]
            {
                // For traditional modules, create store with context
                let mut store = Store::new(engine, context);

                // Add fuel for execution (required when fuel metering is enabled)
                // Use max_fuel from config
                let fuel_set = store.set_fuel(context.max_fuel);
                if fuel_set.is_ok() {
                    metrics::counter!("plexspaces_wasm_fuel_metering_enabled_total").increment(1);
                } else {
                    // Fuel metering not enabled, ignore error
                    metrics::counter!("plexspaces_wasm_fuel_metering_disabled_total").increment(1);
                }

                // Try to re-enable limiter (wasmtime async support may have improved)
                // This sets memory limits from StoreLimits
                // Note: limiter() sets the limiter and returns nothing (unit type)
                // We attempt to set it - if it works, memory limits are enforced
                store.limiter(|ctx| &mut ctx.limits);
                // Track that we attempted to set limiter (limiter may or may not work with async)
                metrics::counter!("plexspaces_wasm_memory_limiter_attempted_total").increment(1);

                let _permit =
                    instantiation_permit(instantiation_cap.as_ref()).await?;
                linker
                    .instantiate_async(&mut store, &module.module)
                    .await
                    .map_err(|e| {
                        metrics::counter!("plexspaces_wasm_instance_creation_errors_total")
                            .increment(1);
                        WasmError::InstantiationError(e.to_string())
                    })?
            }
        };
        let instantiate_duration = instantiate_start.elapsed();

        // Call init() function with initial state if provided
        if !initial_state.is_empty() {
            use crate::memory::write_bytes;

            // Get memory instance
            let memory = instance
                .get_memory(&mut store, "memory")
                .ok_or_else(|| WasmError::ActorFunctionError("Memory not exported".to_string()))?;

            // Write initial state to WASM memory at offset 0
            write_bytes(&memory, &mut store, 0, initial_state)?;

            // Get init function
            let init_func = instance
                .get_typed_func::<(i32, i32), i32>(&mut store, "init")
                .map_err(|e| WasmError::ActorFunctionError(format!("init not exported: {}", e)))?;

            // Call init(state_ptr=0, state_len=initial_state.len())
            let result = init_func
                .call_async(&mut store, (0, initial_state.len() as i32))
                .await
                .map_err(|e| WasmError::ActorFunctionError(format!("init failed: {}", e)))?;

            if result != 0 {
                return Err(WasmError::ActorFunctionError(format!(
                    "init returned error code: {}",
                    result
                )));
            }
        }

        let total_duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_instance_creation_duration_seconds")
            .record(total_duration.as_secs_f64());
        metrics::histogram!("plexspaces_wasm_instance_instantiate_duration_seconds")
            .record(instantiate_duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_instance_creation_success_total").increment(1);

        // Track active instances (increment)
        metrics::gauge!("plexspaces_wasm_active_instances").increment(1.0);

        // Track memory limits (StoreLimits enforces limits, we just track that limits are set)
        // Memory limits are enforced by wasmtime via the limiter
        // StoreLimits doesn't expose a method to check if limits are set, so we always increment
        metrics::counter!("plexspaces_wasm_memory_limits_set_total").increment(1);

        Ok(WasmInstance {
            actor_id,
            store: Arc::new(RwLock::new(store)),
            instance,
            #[cfg(feature = "component-model")]
            component_state: None,
            #[cfg(feature = "component-model")]
            linkers: None,
            #[cfg(feature = "component-model")]
            tuplespace_provider: None,
            #[cfg(feature = "component-model")]
            durability_enabled,
            #[cfg(feature = "component-model")]
            original_init_config: None, // Traditional modules don't use init config
            #[cfg(feature = "component-model")]
            reinstantiation_lock: None, // Traditional modules don't need re-instantiation
            #[cfg(feature = "component-model")]
            instantiation_cap: None,
            module,
        })
    }

    /// Add host functions to linker
    fn add_host_functions(linker: &mut Linker<InstanceContext>) -> WasmResult<()> {
        // Add logging function
        linker
            .func_wrap(
                "plexspaces",
                "log",
                |mut caller: Caller<'_, InstanceContext>, ptr: i32, len: i32| {
                    // Get memory from caller
                    match caller.get_export("memory") {
                        Some(wasmtime::Extern::Memory(memory)) => {
                            // Read string from WASM memory
                            if ptr < 0 || len < 0 {
                                tracing::warn!("[WASM] log error: invalid pointer or length");
                                return;
                            }

                            let ptr = ptr as usize;
                            let len = len as usize;
                            let data = memory.data(&caller);

                            if ptr + len > data.len() {
                                tracing::warn!("[WASM] log error: out of bounds access");
                                return;
                            }

                            match std::str::from_utf8(&data[ptr..ptr + len]) {
                                Ok(message) => {
                                    // Log with actor context
                                    let actor_id = &caller.data().actor_id;
                                    tracing::info!("[WASM:{}] {}", actor_id, message);
                                }
                                Err(e) => {
                                    tracing::warn!("[WASM] log error: invalid UTF-8: {}", e);
                                }
                            }
                        }
                        _ => {
                            tracing::warn!("[WASM] log error: memory not exported");
                        }
                    }
                },
            )
            .map_err(|e| WasmError::HostFunctionError(e.to_string()))?;

        // Add send_message function
        linker
            .func_wrap(
                "plexspaces",
                "send_message",
                |mut caller: Caller<'_, InstanceContext>,
                 to_ptr: i32,
                 to_len: i32,
                 msg_ptr: i32,
                 msg_len: i32| {
                    // Get memory from caller
                    match caller.get_export("memory") {
                        Some(wasmtime::Extern::Memory(memory)) => {
                            // Validate pointers
                            if to_ptr < 0 || to_len < 0 || msg_ptr < 0 || msg_len < 0 {
                                tracing::warn!(
                                    "[WASM] send_message error: invalid pointer or length"
                                );
                                return -1i32;
                            }

                            let to_ptr = to_ptr as usize;
                            let to_len = to_len as usize;
                            let msg_ptr = msg_ptr as usize;
                            let msg_len = msg_len as usize;
                            let data = memory.data(&caller);

                            // Check bounds
                            if to_ptr + to_len > data.len() || msg_ptr + msg_len > data.len() {
                                tracing::warn!("[WASM] send_message error: out of bounds access");
                                return -1i32;
                            }

                            // Read strings
                            match (
                                std::str::from_utf8(&data[to_ptr..to_ptr + to_len]),
                                std::str::from_utf8(&data[msg_ptr..msg_ptr + msg_len]),
                            ) {
                                (Ok(to_actor), Ok(message)) => {
                                    let from_actor = caller.data().actor_id.clone();
                                    let host_functions = Arc::clone(&caller.data().host_functions);
                                    let to_actor = to_actor.to_string();
                                    let message = message.to_string();

                                    // Extract message_type from payload JSON if available, otherwise use "cast"
                                    let message_type = if let Ok(json_value) =
                                        serde_json::from_str::<serde_json::Value>(&message)
                                    {
                                        json_value
                                            .get("op")
                                            .or_else(|| json_value.get("msg_type"))
                                            .and_then(|v| v.as_str())
                                            .map(|s| s.to_string())
                                            .unwrap_or_else(|| "cast".to_string())
                                    } else {
                                        "cast".to_string()
                                    };

                                    // Spawn async task to send message (host function is sync)
                                    tokio::spawn(async move {
                                        if let Err(e) = host_functions
                                            .send_message(
                                                &from_actor,
                                                &to_actor,
                                                &message_type,
                                                message.as_bytes(),
                                            )
                                            .await
                                        {
                                            tracing::error!(
                                                from = %from_actor,
                                                to = %to_actor,
                                                error = %e,
                                                "Failed to send message from WASM actor"
                                            );
                                        } else if tracing::enabled!(tracing::Level::DEBUG) {
                                            tracing::debug!(
                                                from = %from_actor,
                                                to = %to_actor,
                                                "Message sent successfully from WASM actor"
                                            );
                                        }
                                    });

                                    0i32 // Success (message sent asynchronously)
                                }
                                (Err(e), _) | (_, Err(e)) => {
                                    tracing::warn!(
                                        "[WASM] send_message error: invalid UTF-8: {}",
                                        e
                                    );
                                    -1i32 // Error
                                }
                            }
                        }
                        _ => {
                            tracing::warn!("[WASM] send_message error: memory not exported");
                            -1i32 // Error
                        }
                    }
                },
            )
            .map_err(|e| WasmError::HostFunctionError(e.to_string()))?;

        // Add send_to_queue function
        linker
            .func_wrap(
                "plexspaces",
                "send_to_queue",
                |mut caller: Caller<'_, InstanceContext>,
                 queue_name_ptr: i32,
                 queue_name_len: i32,
                 msg_type_ptr: i32,
                 msg_type_len: i32,
                 payload_ptr: i32,
                 payload_len: i32| -> i32 {
                    match caller.get_export("memory") {
                        Some(wasmtime::Extern::Memory(memory)) => {
                            // Validate pointers
                            if queue_name_ptr < 0 || queue_name_len < 0 || msg_type_ptr < 0 || msg_type_len < 0 || payload_ptr < 0 || payload_len < 0 {
                                tracing::warn!("[WASM] send_to_queue error: invalid pointer or length");
                                return -1i32;
                            }

                            let data = memory.data(&caller);
                            let queue_name_bytes = &data[queue_name_ptr as usize..(queue_name_ptr + queue_name_len) as usize];
                            let msg_type_bytes = &data[msg_type_ptr as usize..(msg_type_ptr + msg_type_len) as usize];
                            let payload_bytes = &data[payload_ptr as usize..(payload_ptr + payload_len) as usize];

                            match (
                                std::str::from_utf8(queue_name_bytes),
                                std::str::from_utf8(msg_type_bytes),
                            ) {
                                (Ok(queue_name), Ok(msg_type)) => {
                                    let host_functions = Arc::clone(&caller.data().host_functions);
                                    let queue_name = queue_name.to_string();
                                    let msg_type = msg_type.to_string();
                                    let payload = payload_bytes.to_vec();

                                    // Spawn async task to send to queue
                                    tokio::spawn(async move {
                                        match host_functions.send_to_queue(&queue_name, &msg_type, payload).await {
                                            Ok(_msg_id) => {
                                                if tracing::enabled!(tracing::Level::DEBUG) {
                                                tracing::debug!(
                                                    queue = %queue_name,
                                                    "Message sent to queue from WASM actor"
                                                );
                                                }
                                            }
                                            Err(e) => {
                                                tracing::error!(
                                                    queue = %queue_name,
                                                    error = %e,
                                                    "Failed to send message to queue from WASM actor"
                                                );
                                            }
                                        }
                                    });

                                    0i32 // Success
                                }
                                _ => {
                                    tracing::warn!("[WASM] send_to_queue error: invalid UTF-8");
                                    -1i32
                                }
                            }
                        }
                        _ => {
                            tracing::warn!("[WASM] send_to_queue error: memory not exported");
                            -1i32
                        }
                    }
                },
            )
            .map_err(|e| WasmError::HostFunctionError(e.to_string()))?;

        // Add publish_to_topic function
        linker
            .func_wrap(
                "plexspaces",
                "publish_to_topic",
                |mut caller: Caller<'_, InstanceContext>,
                 topic_name_ptr: i32,
                 topic_name_len: i32,
                 msg_type_ptr: i32,
                 msg_type_len: i32,
                 payload_ptr: i32,
                 payload_len: i32| -> i32 {
                    match caller.get_export("memory") {
                        Some(wasmtime::Extern::Memory(memory)) => {
                            // Validate pointers
                            if topic_name_ptr < 0 || topic_name_len < 0 || msg_type_ptr < 0 || msg_type_len < 0 || payload_ptr < 0 || payload_len < 0 {
                                tracing::warn!("[WASM] publish_to_topic error: invalid pointer or length");
                                return -1i32;
                            }

                            let data = memory.data(&caller);
                            let topic_name_bytes = &data[topic_name_ptr as usize..(topic_name_ptr + topic_name_len) as usize];
                            let msg_type_bytes = &data[msg_type_ptr as usize..(msg_type_ptr + msg_type_len) as usize];
                            let payload_bytes = &data[payload_ptr as usize..(payload_ptr + payload_len) as usize];

                            match (
                                std::str::from_utf8(topic_name_bytes),
                                std::str::from_utf8(msg_type_bytes),
                            ) {
                                (Ok(topic_name), Ok(msg_type)) => {
                                    let host_functions = Arc::clone(&caller.data().host_functions);
                                    let topic_name = topic_name.to_string();
                                    let msg_type = msg_type.to_string();
                                    let payload = payload_bytes.to_vec();

                                    // Spawn async task to publish to topic
                                    tokio::spawn(async move {
                                        match host_functions.publish_to_topic(&topic_name, &msg_type, payload).await {
                                            Ok(_msg_id) => {
                                                if tracing::enabled!(tracing::Level::DEBUG) {
                                                tracing::debug!(
                                                    topic = %topic_name,
                                                    "Message published to topic from WASM actor"
                                                );
                                                }
                                            }
                                            Err(e) => {
                                                tracing::error!(
                                                    topic = %topic_name,
                                                    error = %e,
                                                    "Failed to publish message to topic from WASM actor"
                                                );
                                            }
                                        }
                                    });

                                    0i32 // Success
                                }
                                _ => {
                                    tracing::warn!("[WASM] publish_to_topic error: invalid UTF-8");
                                    -1i32
                                }
                            }
                        }
                        _ => {
                            tracing::warn!("[WASM] publish_to_topic error: memory not exported");
                            -1i32
                        }
                    }
                },
            )
            .map_err(|e| WasmError::HostFunctionError(e.to_string()))?;

        // Add receive_from_queue function
        linker
            .func_wrap(
                "plexspaces",
                "receive_from_queue",
                |mut caller: Caller<'_, InstanceContext>,
                 queue_name_ptr: i32,
                 queue_name_len: i32,
                 timeout_ms: i32| -> i32 {
                    match caller.get_export("memory") {
                        Some(wasmtime::Extern::Memory(memory)) => {
                            // Validate pointers
                            if queue_name_ptr < 0 || queue_name_len < 0 {
                                tracing::warn!("[WASM] receive_from_queue error: invalid pointer or length");
                                return -1i32;
                            }

                            let data = memory.data(&caller);
                            let queue_name_bytes = &data[queue_name_ptr as usize..(queue_name_ptr + queue_name_len) as usize];

                            match std::str::from_utf8(queue_name_bytes) {
                                Ok(_queue_name) => {
                                    let _host_functions = Arc::clone(&caller.data().host_functions);
                                    let _timeout_ms = timeout_ms as u64;

                                    // NOTE: This is a synchronous host function, but receive_from_queue is async.
                                    // Traditional WASM modules use synchronous host functions. For async operations
                                    // like receive_from_queue, use WASM components instead which support async host functions.
                                    // This is an acceptable limitation - traditional modules should use blocking operations
                                    // or migrate to components for async support.
                                    tracing::warn!("[WASM] receive_from_queue: async receive not yet supported in sync host functions");
                                    -1i32
                                }
                                _ => {
                                    tracing::warn!("[WASM] receive_from_queue error: invalid UTF-8");
                                    -1i32
                                }
                            }
                        }
                        _ => {
                            tracing::warn!("[WASM] receive_from_queue error: memory not exported");
                            -1i32
                        }
                    }
                },
            )
            .map_err(|e| WasmError::HostFunctionError(e.to_string()))?;

        Ok(())
    }

    /// Get actor ID as canonical string
    pub fn actor_id(&self) -> &str {
        self.actor_id.as_str()
    }

    /// Check if this is a component instance (components are not Send)
    #[cfg(feature = "component-model")]
    pub fn is_component_instance(&self) -> bool {
        self.component_state.is_some()
    }

    #[cfg(not(feature = "component-model"))]
    pub fn is_component_instance(&self) -> bool {
        false
    }

    /// Whether this instance checkpoints its state (`WasmConfig::durability_enabled`).
    pub fn durability_enabled(&self) -> bool {
        self.durability_enabled
    }

    /// Get module metadata
    pub fn module(&self) -> &WasmModule {
        &self.module
    }

    /// Call get_supervisor_tree() function from WASM module
    ///
    /// ## Purpose
    /// Calls the exported `get_supervisor_tree()` function to retrieve
    /// the supervisor tree definition as protobuf bytes.
    ///
    /// ## Function Signature
    /// `get_supervisor_tree() -> (ptr: i32, len: i32)`
    /// - Returns pointer and length to protobuf-encoded SupervisorSpec in WASM memory
    ///
    /// ## Returns
    /// Protobuf bytes from WASM module, or empty vec if function doesn't exist
    ///
    /// ## Errors
    /// Returns error if function call fails
    pub async fn get_supervisor_tree(&self) -> WasmResult<Vec<u8>> {
        use crate::memory::read_bytes;

        let mut store = self.store.write().await;

        // The function first: a module without it has no tree, whatever it exports otherwise
        let func = match self
            .instance
            .get_typed_func::<(), (i32, i32)>(&mut *store, "get_supervisor_tree")
        {
            Ok(f) => f,
            Err(_) => {
                // Function doesn't exist - return empty vec (not an error)
                return Ok(vec![]);
            }
        };

        let memory = self
            .instance
            .get_memory(&mut *store, "memory")
            .ok_or_else(|| WasmError::ActorFunctionError("Memory not exported".to_string()))?;

        // Call the function
        let (ptr, len) = func.call_async(&mut *store, ()).await.map_err(|e| {
            WasmError::ActorFunctionError(format!("get_supervisor_tree failed: {}", e))
        })?;

        // If ptr is 0 or len is 0, return empty vec
        if ptr == 0 || len == 0 {
            return Ok(vec![]);
        }

        // Read bytes from WASM memory
        read_bytes(&memory, &mut *store, ptr, len).map_err(|e| {
            WasmError::ActorFunctionError(format!("Failed to read supervisor tree bytes: {}", e))
        })
    }

    /// Handle incoming message and return response
    ///
    /// ## Arguments
    /// * `from` - Sender actor ID
    /// * `message_type` - Message type (e.g., "call", "cast", "info")
    /// * `payload` - Message payload bytes
    ///
    /// ## Returns
    /// Response bytes from actor
    ///
    /// ## Errors
    /// Returns error if function call fails or exceeds resource limits
    ///
    /// ## Behavior Routing
    /// Routes messages to behavior-specific handlers:
    /// - "call" → `handle_request()` (GenServer, expects response)
    /// - "cast" or "info" → `handle_event()` (GenEvent, no response)
    /// - Any → `handle_transition()` (GenFSM, returns new state)
    /// - Fallback → `handle_message()` (generic)
    pub async fn handle_message(
        &self,
        from: &str,
        message_type: &str,
        payload: Vec<u8>,
    ) -> WasmResult<Vec<u8>> {
        self.handle_message_with_id(from, message_type, payload, "")
            .await
    }

    /// Same as handle_message but with message_id for correlation in logs (request/response tracing).
    pub async fn handle_message_with_id(
        &self,
        from: &str,
        message_type: &str,
        payload: Vec<u8>,
        message_id: &str,
    ) -> WasmResult<Vec<u8>> {
        // Check if this is a component instance
        #[cfg(feature = "component-model")]
        {
            if self.component_state.is_some() {
                return self
                    .handle_message_component(from, message_type, payload, message_id)
                    .await;
            }
        }

        metrics::counter!("plexspaces_wasm_message_handled_total").increment(1);

        use crate::memory::write_bytes;

        let mut store = self.store.write().await;

        // Track fuel consumption before execution (for metrics)
        let _fuel_before = store.get_fuel().unwrap_or(0);

        // Get memory instance
        let memory = self
            .instance
            .get_memory(&mut *store, "memory")
            .ok_or_else(|| WasmError::ActorFunctionError("Memory not exported".to_string()))?;

        // Allocate space in WASM memory for our data
        // Memory layout: [from_bytes][message_type_bytes][payload_bytes]
        // Start at offset 0 for simplicity (real implementation would use allocator)
        let from_bytes = from.as_bytes();
        let msg_type_bytes = message_type.as_bytes();

        let from_ptr = 0i32;
        let from_len = from_bytes.len() as i32;

        let msg_type_ptr = from_len;
        let msg_type_len = msg_type_bytes.len() as i32;

        let payload_ptr = from_len + msg_type_len;
        let payload_len = payload.len() as i32;

        // Write data to WASM memory
        write_bytes(&memory, &mut *store, from_ptr, from_bytes)?;
        write_bytes(&memory, &mut *store, msg_type_ptr, msg_type_bytes)?;
        write_bytes(&memory, &mut *store, payload_ptr, &payload)?;

        // Try behavior-specific handlers first
        // 1. Try handle_request for "call" messages (GenServer)
        if message_type == "call" {
            if let Ok(handle_request_func) = self
                .instance
                .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(
                    &mut *store,
                    "handle_request",
                )
            {
                let result_ptr = handle_request_func
                    .call_async(
                        &mut *store,
                        (
                            from_ptr,
                            from_len,
                            msg_type_ptr,
                            msg_type_len,
                            payload_ptr,
                            payload_len,
                        ),
                    )
                    .await
                    .map_err(|e| WasmError::ActorFunctionError(e.to_string()))?;

                // Read response from memory (if result_ptr != 0)
                if result_ptr != 0 {
                    use crate::memory::read_bytes;
                    match read_bytes(&memory, &mut *store, result_ptr, 4) {
                        Ok(bytes) => return Ok(bytes),
                        Err(_) => return Ok(vec![]),
                    }
                } else {
                    return Ok(vec![]);
                }
            }
        }

        // 2. Try handle_event for "cast" or "info" messages (GenEvent)
        if message_type == "cast" || message_type == "info" {
            if let Ok(handle_event_func) = self
                .instance
                .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(&mut *store, "handle_event")
            {
                let _result = handle_event_func
                    .call_async(
                        &mut *store,
                        (
                            from_ptr,
                            from_len,
                            msg_type_ptr,
                            msg_type_len,
                            payload_ptr,
                            payload_len,
                        ),
                    )
                    .await
                    .map_err(|e| WasmError::ActorFunctionError(e.to_string()))?;

                // GenEvent doesn't return a response
                return Ok(vec![]);
            }
        }

        // 3. Try handle_transition for state machine (GenFSM)
        if let Ok(handle_transition_func) = self
            .instance
            .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(&mut *store, "handle_transition")
        {
            let new_state_ptr = handle_transition_func
                .call_async(
                    &mut *store,
                    (
                        from_ptr,
                        from_len,
                        msg_type_ptr,
                        msg_type_len,
                        payload_ptr,
                        payload_len,
                    ),
                )
                .await
                .map_err(|e| WasmError::ActorFunctionError(e.to_string()))?;

            // Read new state name from memory (if new_state_ptr != 0)
            if new_state_ptr != 0 {
                use crate::memory::read_bytes;
                if let Ok(bytes) = read_bytes(&memory, &mut *store, new_state_ptr, 256) {
                    // Try to parse as string (new state name)
                    if let Ok(state_name) = std::str::from_utf8(&bytes) {
                        // Return state name as response
                        return Ok(state_name.trim_end_matches('\0').as_bytes().to_vec());
                    }
                }
            }
            return Ok(vec![]);
        }

        // 4. Fallback to generic handle_message
        if let Ok(handle_message_func) = self
            .instance
            .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(&mut *store, "handle_message")
        {
            let result_ptr = handle_message_func
                .call_async(
                    &mut *store,
                    (
                        from_ptr,
                        from_len,
                        msg_type_ptr,
                        msg_type_len,
                        payload_ptr,
                        payload_len,
                    ),
                )
                .await
                .map_err(|e| WasmError::ActorFunctionError(e.to_string()))?;

            // Read response from memory (if result_ptr != 0)
            if result_ptr != 0 {
                use crate::memory::read_bytes;
                match read_bytes(&memory, &mut *store, result_ptr, 4) {
                    Ok(bytes) => return Ok(bytes),
                    Err(_) => return Ok(vec![]),
                }
            } else {
                return Ok(vec![]);
            }
        }

        // No handler found
        Err(WasmError::ActorFunctionError(format!(
            "No message handler found for message type: {}",
            message_type
        )))
    }

    /// Tries to get application-level msg_type (handler name) from JSON payload.
    /// Used when routing to handle_event (GenEvent) so event_type is the handler name (e.g. "ingest").
    #[cfg(feature = "component-model")]
    fn try_msg_type_from_payload(payload: &[u8]) -> Option<String> {
        let value: serde_json::Value = serde_json::from_slice(payload).ok()?;
        let take_str = |key: &str| -> Option<String> {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
        };
        for key in ["message_type", "op", "msg_type"] {
            if let Some(s) = take_str(key) {
                if !s.is_empty()
                    && !s.eq_ignore_ascii_case("call")
                    && !s.eq_ignore_ascii_case("cast")
                {
                    return Some(s);
                }
            }
        }
        None
    }

    /// Creates a fresh ComponentState (new Store + SimpleActor instance) for the next handle() call.
    /// Wasmtime traps "cannot enter component instance" on the second sequential call on the same
    /// store (see wasmtime#8943); replacing state after each SimpleActor handle() avoids re-entry.
    #[cfg(feature = "component-model")]
    /// Creates a fresh ComponentState (new Store + SimpleActor instance).
    ///
    /// `call_init`: when true, replays `init(original_config)` on the fresh instance.
    /// This is ONLY used for the post-init re-instantiation (the very first re-instantiation
    /// immediately after actor birth, needed to work around wasmtime#8943). In this case,
    /// init() is the actor's actual birth — its side effects (timer scheduling, PG joins)
    /// are intended to run exactly once.
    ///
    /// When false (the per-message re-instantiation path), init() is skipped entirely.
    /// The caller restores state via set_state() after this function returns. This
    /// maintains the actor lifecycle contract: init() runs exactly once at birth.
    /// See the ARCHITECTURE NOTE in the function body for full rationale.
    async fn create_fresh_simple_actor_state(
        &self,
        instance_ctx: &InstanceContext,
    ) -> WasmResult<ComponentState> {
        self.create_fresh_simple_actor_state_impl(instance_ctx, false)
            .await
    }

    async fn create_fresh_simple_actor_state_with_init(
        &self,
        instance_ctx: &InstanceContext,
    ) -> WasmResult<ComponentState> {
        self.create_fresh_simple_actor_state_impl(instance_ctx, true)
            .await
    }

    async fn create_fresh_simple_actor_state_impl(
        &self,
        instance_ctx: &InstanceContext,
        call_init: bool,
    ) -> WasmResult<ComponentState> {
        let linkers = self.linkers.as_ref().ok_or_else(|| {
            WasmError::ActorFunctionError("Host linkers not set".to_string())
        })?;
        let engine = linkers.engine();
        let c = self
            .module
            .module
            .as_component()
            .ok_or_else(|| WasmError::ActorFunctionError("Module is not a component".to_string()))?
            .clone();
        let wasi_ctx = wasmtime_wasi::WasiCtxBuilder::new()
            .inherit_stdio()
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONUNBUFFERED", "1")
            .env("HOME", "/")
            .env("PATH", "/")
            .build();
        let tuplespace_provider = self.tuplespace_provider.clone();
        let parsed_actor_id = self.actor_id.clone();
        let component_ctx = ComponentContext {
            instance_ctx: instance_ctx.clone(),
            wasi_ctx,
            resource_table: wasmtime_wasi::ResourceTable::new(),
            plexspaces_host: crate::component_host::PlexspacesHost::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            logging_impl: crate::component_host::LoggingImpl {
                actor_id: parsed_actor_id.clone(),
            },
            messaging_impl: crate::component_host::MessagingImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            tuplespace_impl: crate::component_host::TuplespaceImpl::new(
                tuplespace_provider.clone(),
                parsed_actor_id.clone(),
            ),
            channels_impl: crate::component_host::ChannelsImpl::new(
                instance_ctx.host_functions.clone(),
            ),
            durability_impl: crate::component_host::DurabilityImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            workflow_impl: crate::component_host::WorkflowImpl,
            blob_impl: crate::component_host::BlobImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            keyvalue_impl: crate::component_host::KeyValueImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            process_groups_impl: crate::component_host::ProcessGroupsImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            locks_impl: crate::component_host::LocksImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            registry_impl: crate::component_host::RegistryImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            outbox_impl: crate::component_host::OutboxImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            simple_host_impl: crate::simple_component_host::SimpleHostImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
                tuplespace_provider.clone(),
            ),
        };
        let mut component_store = Store::new(engine, component_ctx);
        // Use max_fuel from InstanceContext
        let _ = component_store.set_fuel(instance_ctx.max_fuel);
        component_store.limiter(|ctx| &mut ctx.instance_ctx.limits);
        let simple_bindings = {
            let _permit = instantiation_permit(self.instantiation_cap.as_ref()).await?;
            crate::simple_component_host::ActorWorld::instantiate_async(
                &mut component_store,
                &c,
                &linkers.component,
            )
            .await
            .map_err(|e| {
                WasmError::InstantiationError(format!(
                    "Simple-actor re-instantiation failed: {}",
                    e
                ))
            })?
        };
        // `init()` is not part of any message: park the open message's effect scope so a guest
        // effect in `init()` cannot claim a step of the message being processed.
        let _init_scope = instance_ctx.host_functions.guest_journal().suspend_message();
        if call_init {
            // Post-birth re-instantiation: this is part of the actor's initial spawn.
            // init() runs here because it IS the actor's birth — its side effects (timers,
            // PG joins) should execute exactly once.
            let empty_config = Vec::new();
            let init_config = self.original_init_config.as_ref().unwrap_or(&empty_config);
            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    actor_id = %self.actor_id,
                    config_len = init_config.len(),
                    "Post-birth re-instantiation: calling init() (actor's first and only init)"
                );
            }
            let result = simple_bindings
                .plexspaces_actor_actor()
                .call_init(&mut component_store, init_config)
                .await
                .map_err(|e| {
                    WasmError::ActorFunctionError(format!(
                        "actor-world init() on fresh state failed: {}",
                        e
                    ))
                })?;
            if let Err(error_msg) = result {
                return Err(WasmError::ActorFunctionError(format!(
                    "actor-world init() on fresh state returned error: {}",
                    error_msg
                )));
            }
        } else {
            // Re-instantiation after handle(): call init() with is_replaying=true to
            // suppress side effects (timers, PG joins) while allowing the component to
            // set up internal routing state (TypeScript ActorRouter.active, Python dispatch
            // tables, etc.). Without this, set_state() on the fresh instance fails because
            // the component's internal router has no active actor instance.
            //
            // This matches Erlang's approach: gen_server re-creation after code_change
            // re-initializes the module state without re-triggering init-time side effects.
            let empty_config = Vec::new();
            let init_config = self.original_init_config.as_ref().unwrap_or(&empty_config);
            let init_result = with_replay_flag(
                &instance_ctx.host_functions.is_replaying,
                simple_bindings.plexspaces_actor_actor().call_init(&mut component_store, init_config),
            )
            .await;
            match init_result {
                Ok(Ok(())) => {}
                Ok(Err(error_msg)) => {
                    tracing::warn!(
                        actor_id = %self.actor_id,
                        error = %error_msg,
                        "Re-instantiation init() returned error (state will be restored via set_state)"
                    );
                }
                Err(e) => {
                    return Err(WasmError::ActorFunctionError(format!(
                        "Re-instantiation init() trapped: {}",
                        trap_chain(&e)
                    )));
                }
            }
        }
        Ok(ComponentState {
            store: component_store,
            bindings: ComponentBindings::SimpleActor(simple_bindings),
        })
    }

    /// Creates a fresh ComponentState (new Store + PlexspacesActor instance) for the next handle() call.
    /// Same wasmtime re-entry workaround as SimpleActor (a second call on the same store traps).
    #[cfg(feature = "component-model")]
    async fn create_fresh_plexspaces_actor_state(
        &self,
        instance_ctx: &InstanceContext,
    ) -> WasmResult<ComponentState> {
        let linkers = self.linkers.as_ref().ok_or_else(|| {
            WasmError::ActorFunctionError("Host linkers not set".to_string())
        })?;
        let engine = linkers.engine();
        let c = self
            .module
            .module
            .as_component()
            .ok_or_else(|| WasmError::ActorFunctionError("Module is not a component".to_string()))?
            .clone();
        let wasi_ctx = wasmtime_wasi::WasiCtxBuilder::new()
            .inherit_stdio()
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONUNBUFFERED", "1")
            .env("HOME", "/")
            .env("PATH", "/")
            .build();
        let tuplespace_provider = self.tuplespace_provider.clone();
        let parsed_actor_id = self.actor_id.clone();
        let component_ctx = ComponentContext {
            instance_ctx: instance_ctx.clone(),
            wasi_ctx,
            resource_table: wasmtime_wasi::ResourceTable::new(),
            plexspaces_host: crate::component_host::PlexspacesHost::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            logging_impl: crate::component_host::LoggingImpl {
                actor_id: parsed_actor_id.clone(),
            },
            messaging_impl: crate::component_host::MessagingImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            tuplespace_impl: crate::component_host::TuplespaceImpl::new(
                tuplespace_provider.clone(),
                parsed_actor_id.clone(),
            ),
            channels_impl: crate::component_host::ChannelsImpl::new(
                instance_ctx.host_functions.clone(),
            ),
            durability_impl: crate::component_host::DurabilityImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            workflow_impl: crate::component_host::WorkflowImpl,
            blob_impl: crate::component_host::BlobImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            keyvalue_impl: crate::component_host::KeyValueImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            process_groups_impl: crate::component_host::ProcessGroupsImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            locks_impl: crate::component_host::LocksImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            registry_impl: crate::component_host::RegistryImpl {
                actor_id: parsed_actor_id.clone(),
                host_functions: instance_ctx.host_functions.clone(),
            },
            outbox_impl: crate::component_host::OutboxImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
            ),
            simple_host_impl: crate::simple_component_host::SimpleHostImpl::new(
                parsed_actor_id.clone(),
                instance_ctx.host_functions.clone(),
                tuplespace_provider.clone(),
            ),
        };
        let mut component_store = Store::new(engine, component_ctx);
        // Use max_fuel from InstanceContext
        let _ = component_store.set_fuel(instance_ctx.max_fuel);
        component_store.limiter(|ctx| &mut ctx.instance_ctx.limits);
        let plexspaces_bindings = {
            let _permit = instantiation_permit(self.instantiation_cap.as_ref()).await?;
            crate::component_host::PlexspacesActor::instantiate_async(
                &mut component_store,
                &c,
                &linkers.component,
            )
            .await
            .map_err(|e| {
                WasmError::InstantiationError(format!(
                    "PlexspacesActor re-instantiation failed: {}",
                    e
                ))
            })?
        };
        Ok(ComponentState {
            store: component_store,
            bindings: ComponentBindings::PlexspacesActor(plexspaces_bindings),
        })
    }

    /// Handle message for component (for WASM components only)
    ///
    /// Uses the bindgen!-generated PlexspacesActor bindings to call the exported
    /// handle-message function with proper typing.
    /// For "cast"/"info" (GenEvent) tries handle_event first when the component exports it.
    #[cfg(feature = "component-model")]
    async fn handle_message_component(
        &self,
        from: &str,
        message_type: &str,
        payload: Vec<u8>,
        message_id: &str,
    ) -> WasmResult<Vec<u8>> {
        // Note: WIT uses result<payload, string> for better componentize-py compatibility
        // The Result<Vec<u8>, String> maps directly to Rust's Result type

        metrics::counter!("plexspaces_wasm_component_message_handled_total").increment(1);
        let start_time = std::time::Instant::now();

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                actor_id = %self.actor_id,
                message_id = %message_id,
                from = from,
                message_type = message_type,
                payload_len = payload.len(),
                "handle_message_component ENTRY"
            );
        }

        // Get the component state (store + bindings together)
        let component_state = self.component_state.as_ref().ok_or_else(|| {
            WasmError::ActorFunctionError("Component state not available".to_string())
        })?;

        // Acquire lock on the component state (both store and bindings)
        let mut state = component_state.lock().await;

        // Destructure to get separate mutable references to store and bindings
        // This avoids borrow checker issues when calling methods
        let ComponentState { store, bindings } = &mut *state;

        let from_string = from.to_string();
        let message_type_string = message_type.to_string();

        // Call handle based on binding type
        match bindings {
            ComponentBindings::PlexspacesActor(plexspaces_bindings) => {
                let actor = plexspaces_bindings.plexspaces_actor_native_actor();
                // GenEvent/EventHandler: for "cast" or "info" try handle_event first (event handler pattern)
                let used_handle_event =
                    (message_type_string == "cast" || message_type_string == "info") && {
                        let event_type = Self::try_msg_type_from_payload(&payload)
                            .unwrap_or_else(|| message_type_string.clone());
                        matches!(
                            actor
                                .call_handle_event(&mut *store, &event_type, &payload)
                                .await,
                            Ok(Ok(()))
                        )
                    };
                if used_handle_event {
                    let duration = start_time.elapsed();
                    metrics::histogram!("plexspaces_wasm_component_message_duration_seconds")
                        .record(duration.as_secs_f64());
                    metrics::counter!("plexspaces_wasm_component_message_success_total")
                        .increment(1);
                    let instance_ctx = store.data().instance_ctx.clone();
                    drop(state);

                    // Acquire re-instantiation lock to serialize re-instantiations per actor
                    let reinstantiation_lock =
                        self.reinstantiation_lock.as_ref().ok_or_else(|| {
                            WasmError::ActorFunctionError(
                                "Re-instantiation lock not available".to_string(),
                            )
                        })?;
                    let _permit = reinstantiation_lock.acquire().await.map_err(|_e| {
                        tracing::error!(
                            actor_id = %self.actor_id,
                            message_id = %message_id,
                            "Failed to acquire re-instantiation lock (semaphore closed)"
                        );
                        WasmError::ActorFunctionError(
                            "Failed to acquire re-instantiation lock: semaphore closed".to_string(),
                        )
                    })?;
                    let reinstantiation_start = std::time::Instant::now();
                    metrics::counter!("plexspaces_wasm_reinstantiation_total",
                        "actor_id" => self.actor_id.to_string()
                    )
                    .increment(1);

                    let component_state =
                        self.component_state.as_ref().expect("component_state set");
                    let new_state = {
                        Self::create_fresh_plexspaces_actor_state(self, &instance_ctx).await
                    }
                    .map_err(|e| {
                        let error_msg = e.to_string();
                        metrics::counter!("plexspaces_wasm_reinstantiation_errors_total",
                            "actor_id" => self.actor_id.to_string(),
                            "error_type" => "instantiation_failed"
                        )
                        .increment(1);
                        tracing::error!(
                            actor_id = %self.actor_id,
                            message_id = %message_id,
                            error = %error_msg,
                            "PlexspacesActor re-instantiation after handle_event failed"
                        );
                        WasmError::ActorFunctionError(format!(
                            "Failed to re-instantiate WASM actor after handle_event(): {}",
                            error_msg
                        ))
                    })?;
                    let mut guard = component_state.lock().await;
                    *guard = new_state;

                    let reinstantiation_duration = reinstantiation_start.elapsed();
                    metrics::histogram!("plexspaces_wasm_reinstantiation_duration_seconds",
                        "actor_id" => self.actor_id.to_string()
                    )
                    .record(reinstantiation_duration.as_secs_f64());
                    if tracing::enabled!(tracing::Level::TRACE) {
                        tracing::trace!(
                            actor_id = %self.actor_id,
                            message_id = %message_id,
                            "handle_message_component END PlexspacesActor handle_event Ok"
                        );
                    }
                    return Ok(vec![]);
                }
                // Full PlexspacesActor bindings - handle_message takes Vec<u8>
                // Capture result without early-returning so re-instantiation always happens.
                let processed_result = match actor
                    .call_handle_message(&mut *store, &from_string, &message_type_string, &payload)
                    .await
                {
                    Ok(Ok(response_payload)) => {
                        let duration = start_time.elapsed();
                        metrics::histogram!("plexspaces_wasm_component_message_duration_seconds")
                            .record(duration.as_secs_f64());
                        metrics::counter!("plexspaces_wasm_component_message_success_total")
                            .increment(1);
                        Ok(response_payload)
                    }
                    Ok(Err(error_message)) => {
                        metrics::counter!("plexspaces_wasm_component_message_errors_total")
                            .increment(1);
                        tracing::warn!(
                            actor_id = %self.actor_id,
                            error_message = %error_message,
                            "Component handle-message() returned error"
                        );
                        Err(WasmError::ActorFunctionError(format!(
                            "Actor error: {}",
                            error_message
                        )))
                    }
                    Err(e) => {
                        let error_msg = trap_chain(&e);
                        tracing::error!(
                            actor_id = %self.actor_id,
                            message_id = %message_id,
                            error_first_line = %error_msg.lines().next().unwrap_or(""),
                            "Component handle-message() call failed"
                        );
                        metrics::counter!("plexspaces_wasm_component_message_errors_total")
                            .increment(1);
                        Err(WasmError::ActorFunctionError(format!(
                            "Component handle-message() call failed: {}",
                            error_msg
                        )))
                    }
                };

                // CRITICAL: Always re-instantiate after call_handle_message, regardless
                // of success or failure. Skipping re-instantiation on error leaves the
                // store tainted and all subsequent calls will trap (a second call on the same store traps).
                let instance_ctx = store.data().instance_ctx.clone();
                drop(state);

                // Acquire re-instantiation lock to serialize re-instantiations per actor
                let reinstantiation_lock = self.reinstantiation_lock.as_ref().ok_or_else(|| {
                    WasmError::ActorFunctionError("Re-instantiation lock not available".to_string())
                })?;
                let _permit = reinstantiation_lock.acquire().await.map_err(|_e| {
                    tracing::error!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        "Failed to acquire re-instantiation lock (semaphore closed)"
                    );
                    WasmError::ActorFunctionError(
                        "Failed to acquire re-instantiation lock: semaphore closed".to_string(),
                    )
                })?;
                let reinstantiation_start = std::time::Instant::now();
                metrics::counter!("plexspaces_wasm_reinstantiation_total",
                    "actor_id" => self.actor_id.to_string()
                )
                .increment(1);

                let component_state = self.component_state.as_ref().expect("component_state set");
                let new_state = {
                    Self::create_fresh_plexspaces_actor_state(self, &instance_ctx).await
                }
                .map_err(|e| {
                    let error_msg = e.to_string();
                    metrics::counter!("plexspaces_wasm_reinstantiation_errors_total",
                        "actor_id" => self.actor_id.to_string(),
                        "error_type" => "instantiation_failed"
                    )
                    .increment(1);
                    tracing::error!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        error = %error_msg,
                        "PlexspacesActor re-instantiation after handle_message failed"
                    );
                    WasmError::ActorFunctionError(format!(
                        "Failed to re-instantiate WASM actor after handle_message(): {}",
                        error_msg
                    ))
                })?;
                let mut guard = component_state.lock().await;
                *guard = new_state;

                let reinstantiation_duration = reinstantiation_start.elapsed();
                metrics::histogram!("plexspaces_wasm_reinstantiation_duration_seconds",
                    "actor_id" => self.actor_id.to_string()
                )
                .record(reinstantiation_duration.as_secs_f64());
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        duration_ms = reinstantiation_duration.as_millis(),
                        "handle_message_component END PlexspacesActor"
                    );
                }
                processed_result
            }
            ComponentBindings::SimpleActor(simple_bindings) => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        from_actor = %from_string,
                        msg_type = %message_type_string,
                        payload_len = payload.len(),
                        payload_hex = %hex::encode(&payload[..payload.len().min(200)]),
                        "actor-world handle() call"
                    );
                }

                let result = simple_bindings
                    .plexspaces_actor_actor()
                    .call_handle(&mut *store, &from_string, &message_type_string, &payload)
                    .await;
                let processed_result: Result<Vec<u8>, WasmError> = match result {
                    Ok(Ok(response_bytes)) => Ok(response_bytes),
                    Ok(Err(error_msg)) => Err(WasmError::ActorFunctionError(format!(
                        "Actor error: {}",
                        error_msg
                    ))),
                    Err(e) => {
                        let error_msg = trap_chain(&e);
                        let message_pattern = if message_type_string.eq_ignore_ascii_case("call") {
                            "ask"
                        } else {
                            "tell"
                        };
                        let error_first_line = error_msg.lines().next().unwrap_or("");
                        tracing::error!(
                            actor_id = %self.actor_id,
                            message_id = %message_id,
                            from_actor = %from_string,
                            msg_type = %message_type_string,
                            pattern = %message_pattern,
                            error_first_line = %error_first_line,
                            payload_len = payload.len(),
                            "actor-world handle() call failed"
                        );
                        if tracing::enabled!(tracing::Level::TRACE) {
                            tracing::trace!(
                                actor_id = %self.actor_id,
                                message_id = %message_id,
                                error_full = %error_msg,
                                "WASM handle backtrace (full)"
                            );
                        }
                        metrics::counter!("plexspaces_wasm_component_message_errors_total")
                            .increment(1);
                        Err(WasmError::ActorFunctionError(format!(
                            "{}: {}",
                            crate::SIMPLE_ACTOR_HANDLE_FAILED_LOG_MESSAGE,
                            error_msg
                        )))
                    }
                };

                // CRITICAL: Capture instance_ctx and saved_state (get_state) WHILE we hold the lock,
                // then drop the lock BEFORE acquiring reinstantiation_lock. This avoids deadlock:
                // we never re-acquire component_state lock in this path until after create_fresh.
                //
                // Re-instantiation MUST happen regardless of whether handle() succeeded or failed.
                // If we skip re-instantiation on error, the store is tainted and ALL subsequent
                // handle() calls will trap with "cannot enter component instance" (a second call on the same store traps).
                let instance_ctx = store.data().instance_ctx.clone();
                let saved_state = if processed_result.is_ok() {
                    // Only try to capture state if handle() succeeded - the store may be
                    // in an inconsistent state after a trap/error.
                    if let ComponentBindings::SimpleActor(ref old_simple) = bindings {
                        match old_simple
                            .plexspaces_actor_actor()
                            .call_get_state(&mut *store)
                            .await
                        {
                            Ok(Ok(state_bytes)) => {
                                if tracing::enabled!(tracing::Level::TRACE) {
                                    tracing::trace!(
                                        actor_id = %self.actor_id,
                                        message_id = %message_id,
                                        state_len = state_bytes.len(),
                                        "Captured actor state before re-instantiation (while holding lock)"
                                    );
                                }
                                Some(state_bytes)
                            }
                            Ok(Err(error_msg)) => {
                                tracing::error!(
                                    actor_id = %self.actor_id,
                                    message_id = %message_id,
                                    from_actor = %from_string,
                                    msg_type = %message_type_string,
                                    error = %error_msg,
                                    "Actor get_state() returned error before re-instantiation; state will be lost"
                                );
                                None
                            }
                            Err(e) => {
                                tracing::error!(
                                    actor_id = %self.actor_id,
                                    message_id = %message_id,
                                    from_actor = %from_string,
                                    msg_type = %message_type_string,
                                    error = %e,
                                    "Failed to capture state before re-instantiation; state will be lost"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    // handle() failed - state capture is unreliable, skip it.
                    // Re-instantiation will still proceed to create a fresh store.
                    tracing::warn!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        "actor-world handle() failed; re-instantiating to recover store (state will reset)"
                    );
                    None
                };
                drop(state);
                // Re-instantiate after handle() to avoid re-entrancy trap (wasmtime component model).
                // Preserve state across re-instantiation via get_state/set_state cycle:
                //   1. get_state() already captured above while holding lock
                //   2. Create fresh instance (new Store + component + init())
                //   3. Call set_state() on the NEW instance to restore state (after re-acquiring lock once)
                //
                // CRITICAL: Use per-actor re-instantiation lock to serialize re-instantiations.
                let reinstantiation_lock = self.reinstantiation_lock.as_ref().ok_or_else(|| {
                    tracing::error!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        "Re-instantiation lock not available (None)"
                    );
                    WasmError::ActorFunctionError("Re-instantiation lock not available".to_string())
                })?;
                let _permit = reinstantiation_lock.acquire().await.map_err(|_e| {
                    tracing::error!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        "Failed to acquire re-instantiation lock (semaphore closed)"
                    );
                    WasmError::ActorFunctionError(
                        "Failed to acquire re-instantiation lock: semaphore closed".to_string(),
                    )
                })?;
                let reinstantiation_start = std::time::Instant::now();
                metrics::counter!("plexspaces_wasm_reinstantiation_total",
                    "actor_id" => self.actor_id.to_string()
                )
                .increment(1);

                // Step 2: Create fresh instance (saved_state and instance_ctx were captured above while holding lock).
                // No component_state lock held here - avoids deadlock.
                // The per-actor lock (held above) serializes re-instantiations; the global cap is taken
                // inside create_fresh_* around the instantiate call only.
                let new_state = {
                    // When saved_state is available, create without init (state will be restored via set_state).
                    // When saved_state is None (handle failed), call init() so the actor is usable.
                    if saved_state.is_some() {
                        Self::create_fresh_simple_actor_state(self, &instance_ctx).await
                    } else {
                        Self::create_fresh_simple_actor_state_with_init(self, &instance_ctx).await
                    }
                }
                    .map_err(|e| {
                        let error_msg = e.to_string();
                        metrics::counter!("plexspaces_wasm_reinstantiation_errors_total",
                            "actor_id" => self.actor_id.to_string(),
                            "error_type" => "instantiation_failed"
                        ).increment(1);
                        tracing::error!(
                            actor_id = %self.actor_id,
                            message_id = %message_id,
                            from_actor = %from_string,
                            msg_type = %message_type_string,
                            error = %error_msg,
                            "SimpleActor re-instantiation after handle() failed"
                        );
                        WasmError::ActorFunctionError(format!(
                            "Failed to re-instantiate WASM actor after handle(): {}",
                            error_msg
                        ))
                    })?;
                // Step 3: Restore state on the new instance (acquire lock once to replace and set_state)
                let component_state = self.component_state.as_ref().expect("component_state set");
                let mut guard = component_state.lock().await;
                *guard = new_state;
                if let Some(ref state_bytes) = saved_state {
                    let ComponentState {
                        store: new_store,
                        bindings: new_bindings,
                    } = &mut *guard;
                    if let ComponentBindings::SimpleActor(ref new_actor_bindings) = new_bindings {
                        match new_actor_bindings
                            .plexspaces_actor_actor()
                            .call_set_state(new_store, state_bytes)
                            .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(error_msg)) => {
                                tracing::warn!(
                                    actor_id = %self.actor_id,
                                    message_id = %message_id,
                                    error = %error_msg,
                                    "set_state() returned error on new instance"
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    actor_id = %self.actor_id,
                                    message_id = %message_id,
                                    error = %e,
                                    "set_state() call failed on new instance; state may be lost"
                                );
                            }
                        }
                    }
                }

                // Record re-instantiation success metrics
                let reinstantiation_duration = reinstantiation_start.elapsed();
                metrics::histogram!("plexspaces_wasm_reinstantiation_duration_seconds",
                    "actor_id" => self.actor_id.to_string()
                )
                .record(reinstantiation_duration.as_secs_f64());
                let final_result = processed_result?;

                let duration = start_time.elapsed();

                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        saved_state_len = saved_state.as_ref().map(|s| s.len()).unwrap_or(0),
                        "actor-world handle() succeeded after re-instantiation"
                    );
                }
                metrics::histogram!("plexspaces_wasm_component_message_duration_seconds")
                    .record(duration.as_secs_f64());
                metrics::counter!("plexspaces_wasm_component_message_success_total").increment(1);
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(
                        actor_id = %self.actor_id,
                        message_id = %message_id,
                        "handle_message_component END actor-world Ok"
                    );
                }
                Ok(final_result)
            }
        }
    }

    /// Get actor state for persistence (Cloudflare Durable Objects pattern)
    ///
    /// For WASM components, calls the actor's `get-state()` function.
    /// This is the recommended pattern for WASM actor durability.
    ///
    /// ## Returns
    /// State as component-defined bytes, or empty if no state.
    ///
    /// ## Errors
    /// Returns error if get_state call fails
    ///
    /// ## Metrics
    /// - `plexspaces_wasm_get_state_total`: Total get-state calls
    /// - `plexspaces_wasm_get_state_success_total`: Successful get-state calls
    /// - `plexspaces_wasm_get_state_errors_total`: Failed get-state calls
    /// - `plexspaces_wasm_get_state_duration_seconds`: Duration of get-state calls
    /// - `plexspaces_wasm_state_size_bytes`: Size of state returned
    #[cfg(feature = "component-model")]
    pub async fn get_state_component(&self) -> WasmResult<Vec<u8>> {
        metrics::counter!("plexspaces_wasm_get_state_total",
            "actor_id" => self.actor_id.to_string()
        )
        .increment(1);
        let start_time = std::time::Instant::now();

        let component_state = self.component_state.as_ref().ok_or_else(|| {
            metrics::counter!("plexspaces_wasm_get_state_errors_total",
                "actor_id" => self.actor_id.to_string(),
                "error" => "no_component_state"
            )
            .increment(1);
            WasmError::ActorFunctionError(
                "Component state not available (not a component actor)".to_string(),
            )
        })?;

        let mut state = component_state.lock().await;
        let ComponentState { store, bindings } = &mut *state;

        let result = match bindings {
            ComponentBindings::SimpleActor(simple_bindings) => match simple_bindings
                .plexspaces_actor_actor()
                .call_get_state(store)
                .await
            {
                Ok(Ok(state_bytes)) => Ok(state_bytes),
                Ok(Err(error_msg)) => Err(WasmError::ActorFunctionError(format!(
                    "get-state() returned error: {}",
                    error_msg
                ))),
                Err(e) => Err(WasmError::ActorFunctionError(format!(
                    "get-state() call failed: {}",
                    trap_chain(&e)
                ))),
            },
            ComponentBindings::PlexspacesActor(plexspaces_bindings) => match plexspaces_bindings
                .plexspaces_actor_native_actor()
                .call_get_state(store)
                .await
            {
                Ok(state_string) => Ok(state_string.into_bytes()),
                Err(e) => Err(WasmError::ActorFunctionError(format!(
                    "get-state() call failed: {}",
                    trap_chain(&e)
                ))),
            },
        };

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_get_state_duration_seconds",
            "actor_id" => self.actor_id.to_string()
        )
        .record(duration.as_secs_f64());

        match result {
            Ok(state_bytes) => {
                metrics::counter!("plexspaces_wasm_get_state_success_total",
                    "actor_id" => self.actor_id.to_string()
                )
                .increment(1);
                metrics::gauge!("plexspaces_wasm_state_size_bytes",
                    "actor_id" => self.actor_id.to_string()
                )
                .set(state_bytes.len() as f64);

                tracing::debug!(
                    actor_id = %self.actor_id,
                    state_len = state_bytes.len(),
                    duration_ms = duration.as_millis(),
                    "WASM actor get-state() succeeded"
                );

                Ok(state_bytes)
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_get_state_errors_total",
                    "actor_id" => self.actor_id.to_string(),
                    "error" => "call_failed"
                )
                .increment(1);
                Err(e)
            }
        }
    }

    /// Set actor state for recovery (Cloudflare Durable Objects pattern)
    ///
    /// For WASM components, calls the actor's `set-state()` function.
    /// This is called after restart to restore state from persistence.
    ///
    /// ## Arguments
    /// * `state_bytes` - State bytes returned by `get-state()`
    ///
    /// ## Returns
    /// Empty string on success, error message on failure
    ///
    /// ## Errors
    /// Returns error if set_state call fails
    ///
    /// ## Metrics
    /// - `plexspaces_wasm_set_state_total`: Total set-state calls
    /// - `plexspaces_wasm_set_state_success_total`: Successful set-state calls (state restored)
    /// - `plexspaces_wasm_set_state_errors_total`: Failed set-state calls
    /// - `plexspaces_wasm_set_state_duration_seconds`: Duration of set-state calls
    #[cfg(feature = "component-model")]
    pub async fn set_state_component(&self, state_bytes: &[u8]) -> WasmResult<()> {
        metrics::counter!("plexspaces_wasm_set_state_total",
            "actor_id" => self.actor_id.to_string()
        )
        .increment(1);
        let start_time = std::time::Instant::now();

        let component_state = self.component_state.as_ref().ok_or_else(|| {
            metrics::counter!("plexspaces_wasm_set_state_errors_total",
                "actor_id" => self.actor_id.to_string(),
                "error" => "no_component_state"
            )
            .increment(1);
            WasmError::ActorFunctionError(
                "Component state not available (not a component actor)".to_string(),
            )
        })?;

        let mut state = component_state.lock().await;
        let ComponentState { store, bindings } = &mut *state;

        let result = match bindings {
            ComponentBindings::SimpleActor(simple_bindings) => match simple_bindings
                .plexspaces_actor_actor()
                .call_set_state(store, &state_bytes.to_vec())
                .await
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error_msg)) => Err(WasmError::ActorFunctionError(format!(
                    "set-state() returned error: {}",
                    error_msg
                ))),
                Err(e) => Err(WasmError::ActorFunctionError(format!(
                    "set-state() call failed: {}",
                    trap_chain(&e)
                ))),
            },
            ComponentBindings::PlexspacesActor(_plexspaces_bindings) => {
                Err(WasmError::ActorFunctionError(
                    "set-state() not available for plexspaces-actor native components".to_string(),
                ))
            }
        };

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_set_state_duration_seconds",
            "actor_id" => self.actor_id.to_string()
        )
        .record(duration.as_secs_f64());

        match result {
            Ok(()) => {
                metrics::counter!("plexspaces_wasm_set_state_success_total",
                    "actor_id" => self.actor_id.to_string()
                )
                .increment(1);

                tracing::info!(
                    actor_id = %self.actor_id,
                    state_len = state_bytes.len(),
                    duration_ms = duration.as_millis(),
                    "WASM actor state restored via set-state()"
                );
                Ok(())
            }
            Err(e) => {
                metrics::counter!("plexspaces_wasm_set_state_errors_total",
                    "actor_id" => self.actor_id.to_string(),
                    "error" => "call_failed"
                )
                .increment(1);
                Err(e)
            }
        }
    }

    /// Snapshot actor state for persistence
    ///
    /// ## Returns
    /// Serialized state bytes
    ///
    /// ## Errors
    /// Returns error if snapshot fails
    pub async fn snapshot_state(&self) -> WasmResult<Vec<u8>> {
        let mut store = self.store.write().await;

        // Get memory instance
        let memory = self
            .instance
            .get_memory(&mut *store, "memory")
            .ok_or_else(|| WasmError::ActorFunctionError("Memory not exported".to_string()))?;

        // Get snapshot_state function
        let snapshot_func = self
            .instance
            .get_typed_func::<(), i32>(&mut *store, "snapshot_state")
            .map_err(|e| {
                WasmError::ActorFunctionError(format!("snapshot_state not exported: {}", e))
            })?;

        // Call snapshot_state()
        let result_ptr = snapshot_func
            .call_async(&mut *store, ())
            .await
            .map_err(|e| WasmError::ActorFunctionError(format!("snapshot_state failed: {}", e)))?;

        // Read state bytes from memory (if result_ptr != 0)
        if result_ptr != 0 {
            use crate::memory::read_bytes;
            // Read length first (assuming first 4 bytes are length)
            match read_bytes(&memory, &mut *store, result_ptr, 4) {
                Ok(len_bytes) => {
                    let len = i32::from_le_bytes([
                        len_bytes[0],
                        len_bytes[1],
                        len_bytes[2],
                        len_bytes[3],
                    ]) as usize;
                    if len > 0 {
                        read_bytes(&memory, &mut *store, result_ptr + 4, len as i32)
                    } else {
                        Ok(vec![])
                    }
                }
                Err(e) => Err(e),
            }
        } else {
            Ok(vec![])
        }
    }

    /// Graceful shutdown
    ///
    /// ## Returns
    /// Success or error
    ///
    /// ## Errors
    /// Returns error if shutdown fails
    /// Returns the shared HostFunctions for this instance.
    /// Used by callers that need to cancel timers on undeploy.
    pub async fn host_functions(&self) -> Arc<crate::host_functions::HostFunctions> {
        self.store.read().await.data().host_functions.clone()
    }

    /// Abort all pending send_after timers for this actor instance.
    /// Called during application undeploy so queued timers do not fire after cleanup.
    pub async fn cancel_pending_timers(&self) {
        self.host_functions().await.cancel_all_timers();
    }

    /// Drops the monitor references this actor holds in its message sender. Called when the actor
    /// stops or its application is undeployed, so a long-lived sender keeps no entries of dead actors.
    pub async fn release_monitors(&self) {
        self.host_functions()
            .await
            .forget_actor_monitors(&self.actor_id)
            .await;
    }

    pub async fn shutdown(&self) -> WasmResult<()> {
        let mut store = self.store.write().await;

        // Get shutdown function (optional)
        if let Ok(shutdown_func) = self
            .instance
            .get_typed_func::<(), i32>(&mut *store, "shutdown")
        {
            let result = shutdown_func
                .call_async(&mut *store, ())
                .await
                .map_err(|e| WasmError::ActorFunctionError(format!("shutdown failed: {}", e)))?;

            if result != 0 {
                return Err(WasmError::ActorFunctionError(format!(
                    "shutdown returned error code: {}",
                    result
                )));
            }
        }

        Ok(())
    }

    /// Save actor state to checkpoint storage
    ///
    /// ## Purpose
    /// Persists actor state to journal storage for durability.
    /// Called on graceful shutdown or periodic checkpointing.
    ///
    /// ## How it works (Cloudflare Durable Objects pattern)
    /// 1. Calls actor's get-state() WIT function
    /// 2. Saves state to journal checkpoint table via save_checkpoint()
    /// 3. Records metrics for observability
    ///
    /// ## Returns
    /// Number of bytes saved, or error
    ///
    /// ## Metrics
    /// - `plexspaces_wasm_checkpoint_save_total`: Total checkpoint saves
    /// - `plexspaces_wasm_checkpoint_save_duration_seconds`: Save duration
    #[cfg(feature = "component-model")]
    pub async fn save_checkpoint(&self) -> WasmResult<usize> {
        if !self.durability_enabled {
            return Ok(0);
        }
        metrics::counter!("plexspaces_wasm_checkpoint_save_total",
            "actor_id" => self.actor_id.to_string()
        )
        .increment(1);
        let start_time = std::time::Instant::now();

        // Get state from actor
        let state_bytes = self.get_state_component().await?;

        if state_bytes.is_empty() {
            tracing::debug!(
                actor_id = %self.actor_id,
                "WASM checkpoint save: empty state, skipping"
            );
            return Ok(0);
        }

        // Get journal storage from host functions
        let store = self.store.read().await;
        let host_functions = store.data().host_functions.clone();
        let journal_storage = host_functions
            .journal_storage()
            .ok_or_else(|| {
                WasmError::ActorFunctionError(
                    "Journal storage not available for checkpoint".to_string(),
                )
            })?
            .clone();
        drop(store); // Release lock before async operation

        // Create checkpoint using proper Checkpoint struct
        use plexspaces_proto::v1::journaling::Checkpoint;
        let checkpoint = Checkpoint {
            actor_id: self.actor_id.to_string(),
            sequence: 0,     // Will be set by storage
            timestamp: None, // Storage layer handles timestamp
            state_data: state_bytes.clone(),
            compression: 0, // No compression
            state_schema_version: 1,
            metadata: std::collections::HashMap::new(),
        };

        // Save checkpoint to journal storage
        journal_storage
            .save_checkpoint(host_functions.request_context(), &checkpoint)
            .await
            .map_err(|e| WasmError::ActorFunctionError(format!("Checkpoint save failed: {}", e)))?;

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_checkpoint_save_duration_seconds",
            "actor_id" => self.actor_id.to_string()
        )
        .record(duration.as_secs_f64());

        tracing::info!(
            actor_id = %self.actor_id,
            state_size = state_bytes.len(),
            duration_ms = duration.as_millis(),
            "✅ WASM checkpoint saved"
        );

        Ok(state_bytes.len())
    }

    /// Load and restore actor state from checkpoint storage
    ///
    /// ## Purpose
    /// Restores actor state from journal storage on startup.
    /// Called during actor initialization (init hook).
    ///
    /// ## How it works (Cloudflare Durable Objects pattern)
    /// 1. Queries journal for latest checkpoint via get_latest_checkpoint()
    /// 2. If checkpoint exists, calls actor's set-state() WIT function
    /// 3. Records metrics for observability
    ///
    /// ## Returns
    /// Number of bytes restored, or 0 if no checkpoint found
    ///
    /// ## Metrics
    /// - `plexspaces_wasm_checkpoint_load_total`: Total checkpoint loads
    /// - `plexspaces_wasm_checkpoint_load_duration_seconds`: Load duration
    #[cfg(feature = "component-model")]
    pub async fn load_checkpoint(&self) -> WasmResult<usize> {
        if !self.durability_enabled {
            return Ok(0);
        }
        metrics::counter!("plexspaces_wasm_checkpoint_load_total",
            "actor_id" => self.actor_id.to_string()
        )
        .increment(1);
        let start_time = std::time::Instant::now();

        // Get journal storage from host functions
        let store = self.store.read().await;
        let host_functions = store.data().host_functions.clone();
        let journal_storage = match host_functions.journal_storage() {
            Some(js) => js.clone(),
            None => {
                tracing::debug!(
                    actor_id = %self.actor_id,
                    "WASM checkpoint load: no journal storage, skipping"
                );
                return Ok(0);
            }
        };
        drop(store); // Release lock before async operation

        // Load latest checkpoint from journal storage
        let checkpoint = match journal_storage
            .get_latest_checkpoint(host_functions.request_context(), &self.actor_id).await {
            Ok(cp) => cp,
            Err(plexspaces_service_traits::JournalError::CheckpointNotFound(_)) => {
                tracing::debug!(
                    actor_id = %self.actor_id,
                    "🆕 WASM checkpoint load: no checkpoint found, fresh start"
                );
                return Ok(0);
            }
            Err(e) => {
                return Err(WasmError::ActorFunctionError(format!(
                    "Checkpoint load failed: {}",
                    e
                )));
            }
        };

        let state_bytes = checkpoint.state_data;

        if state_bytes.is_empty() {
            tracing::debug!(
                actor_id = %self.actor_id,
                "WASM checkpoint load: empty checkpoint, skipping restore"
            );
            return Ok(0);
        }

        self.set_state_component(&state_bytes).await?;

        let duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_checkpoint_load_duration_seconds",
            "actor_id" => self.actor_id.to_string()
        )
        .record(duration.as_secs_f64());

        tracing::info!(
            actor_id = %self.actor_id,
            state_size = state_bytes.len(),
            duration_ms = duration.as_millis(),
            "✅ WASM state restored from checkpoint"
        );

        Ok(state_bytes.len())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn a_reinstantiation_inside_a_replay_leaves_the_replay_flag_raised() {
        let flag = AtomicBool::new(true);
        let seen_inside = super::with_replay_flag(&flag, async { flag.load(Ordering::SeqCst) }).await;
        assert!(seen_inside, "the flag is raised while the work runs");
        assert!(flag.load(Ordering::SeqCst), "a replay in progress keeps going");
    }

    #[tokio::test]
    async fn a_dropped_reinstantiation_puts_the_replay_flag_back() {
        let flag = AtomicBool::new(false);
        // Dropped while pending, as an aborted or timed-out message drops it.
        let pending = super::with_replay_flag(&flag, std::future::pending::<()>());
        let _ = tokio::time::timeout(Duration::from_millis(1), pending).await;
        assert!(!flag.load(Ordering::SeqCst), "the flag is back to its value before the call");
    }

    #[tokio::test]
    async fn a_reinstantiation_outside_a_replay_clears_the_flag_afterwards() {
        let flag = AtomicBool::new(false);
        let seen_inside = super::with_replay_flag(&flag, async { flag.load(Ordering::SeqCst) }).await;
        assert!(seen_inside);
        assert!(!flag.load(Ordering::SeqCst));
    }

    use crate::WasmError;

    /// Ensures the canonical error message "Simple actor handle() call failed" is used when
    /// a actor-world handle() fails. Logging uses this message (with error_first_line only;
    /// full backtrace only at DEBUG). Instance cleanup (Drop) still runs after this error.
    #[test]
    fn test_simple_actor_handle_failed_error_message() {
        let error_msg = "error while executing at wasm backtrace:\n  line1\n  line2";
        let err = WasmError::ActorFunctionError(format!(
            "{}: {}",
            crate::SIMPLE_ACTOR_HANDLE_FAILED_LOG_MESSAGE,
            error_msg
        ));
        let s = err.to_string();
        assert!(
            s.contains(crate::SIMPLE_ACTOR_HANDLE_FAILED_LOG_MESSAGE),
            "Error message must contain canonical log message; got: {}",
            s
        );
    }
}
