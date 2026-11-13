// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! WASM runtime core (wasmtime integration)

use crate::{WasmConfig, WasmError, WasmResult};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::sync::{RwLock, Semaphore};
use wasmtime::{Engine, Module};

#[cfg(feature = "component-model")]
use wasmtime::component::Component;

/// Largest module or component `load_module` accepts. Deployed bytes are copied and compiled
/// in memory, so an unbounded upload would exhaust it. Real SDK components are 10-15 MB
/// (the Python runtime is the largest).
pub const MAX_MODULE_BYTES: usize = 128 * 1024 * 1024;

/// Most core instances one store may create. A component instantiates its core modules
/// statically, so real ones need tens; the cap only stops a crafted component from creating
/// thousands.
pub const MAX_INSTANCES_PER_STORE: usize = 256;

/// Most linear memories one store may hold (see [`MAX_INSTANCES_PER_STORE`]).
pub const MAX_MEMORIES_PER_STORE: usize = 128;

/// Most tables one store may hold (see [`MAX_INSTANCES_PER_STORE`]).
pub const MAX_TABLES_PER_STORE: usize = 128;

/// The store limits for an actor: the configured memory and table sizes plus the fixed caps
/// on how many instances, memories and tables one store may create.
pub(crate) fn store_limits(limits: &crate::ResourceLimits) -> wasmtime::StoreLimits {
    wasmtime::StoreLimitsBuilder::new()
        .memory_size(limits.max_memory_bytes as usize)
        .table_elements(limits.max_table_elements)
        .instances(MAX_INSTANCES_PER_STORE)
        .memories(MAX_MEMORIES_PER_STORE)
        .tables(MAX_TABLES_PER_STORE)
        .build()
}

#[cfg(feature = "component-model")]
type CompiledModule = WasmModuleInner;
#[cfg(not(feature = "component-model"))]
type CompiledModule = Arc<Module>;

/// Whether `bytes` (already known to start with the wasm magic) is a component: the 2-byte
/// layer field after the 2-byte version is 1 for components and 0 for core modules.
#[cfg(feature = "component-model")]
fn is_component_binary(bytes: &[u8]) -> bool {
    bytes.get(6..8) == Some(&[1, 0])
}

/// Compiles `bytes` as a component or core module according to its header. Blocking: callers
/// on an async runtime go through [`WasmRuntime::compile`].
fn compile_module_bytes(engine: &Engine, bytes: &[u8]) -> WasmResult<CompiledModule> {
    #[cfg(feature = "component-model")]
    if is_component_binary(bytes) {
        return Component::new(engine, bytes)
            .map(|component| WasmModuleInner::Component(Arc::new(component)))
            .map_err(|e| {
                WasmError::CompilationError(format!("failed to compile WebAssembly component: {e}"))
            });
    }
    let module = Module::new(engine, bytes).map_err(|e| {
        WasmError::CompilationError(format!("failed to compile WebAssembly module: {e}"))
    })?;
    #[cfg(feature = "component-model")]
    return Ok(WasmModuleInner::Module(Arc::new(module)));
    #[cfg(not(feature = "component-model"))]
    Ok(Arc::new(module))
}

/// Loaded WASM module or component with metadata
#[derive(Clone)]
pub struct WasmModule {
    /// Module name
    pub name: String,

    /// Module version
    pub version: String,

    /// SHA-256 hash of module bytes
    pub hash: String,

    /// Compiled wasmtime module (for traditional modules)
    #[cfg(not(feature = "component-model"))]
    pub(crate) module: Arc<Module>,

    /// Compiled wasmtime module or component (for both traditional modules and components)
    #[cfg(feature = "component-model")]
    pub(crate) module: WasmModuleInner,

    /// Module size in bytes
    pub size_bytes: u64,
}

#[cfg(feature = "component-model")]
#[derive(Clone)]
pub enum WasmModuleInner {
    /// Traditional WASM module
    Module(Arc<Module>),
    /// WASM component (WIT-based)
    Component(Arc<Component>),
}

#[cfg(feature = "component-model")]
impl WasmModuleInner {
    pub fn as_module(&self) -> Option<&Arc<Module>> {
        match self {
            WasmModuleInner::Module(m) => Some(m),
            WasmModuleInner::Component(_) => None,
        }
    }

    pub fn as_component(&self) -> Option<&Arc<Component>> {
        match self {
            WasmModuleInner::Module(_) => None,
            WasmModuleInner::Component(c) => Some(c),
        }
    }

    pub fn is_component(&self) -> bool {
        matches!(self, WasmModuleInner::Component(_))
    }
}

impl std::fmt::Debug for WasmModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmModule")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("hash", &self.hash)
            .field("size_bytes", &self.size_bytes)
            .finish()
    }
}

/// PlexSpaces WASM runtime (wasmtime-based)
#[derive(Clone)]
pub struct WasmRuntime {
    /// wasmtime Engine (shared across all modules)
    engine: Engine,

    /// Module cache with LRU eviction (hash -> module)
    module_cache: Arc<RwLock<crate::module_cache::ModuleCache>>,

    /// Compilation locks of the hashes being compiled right now (see `load_module`): loads of
    /// the same bytes wait for the first compilation instead of repeating it.
    compile_gates:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,

    /// When pooling is enabled, limits concurrent re-instantiations across all actors so we stay
    /// under Wasmtime's memory-stripe concurrent limit (default 10). Per-actor semaphore serializes
    /// per actor; this global cap prevents N actors from re-instantiating at once and hitting the limit.
    ///
    /// ## Semaphore Usage
    /// - **Per-actor lock**: Serializes re-instantiation per actor (prevents concurrent re-instantiations
    ///   of the same actor). Acquired before `create_fresh_simple_actor_state` / `create_fresh_plexspaces_actor_state`.
    /// - **Global semaphore**: Caps total concurrent instantiations (initial + re-) across all actors to avoid
    ///   Wasmtime's "memory stripe 0" limit. Both `instantiate()` and `WasmRuntimeTrait::instantiate()` hold
    ///   a global permit for the full `WasmInstance::new(...).await`. Re-instantiation paths also acquire
    ///   the global permit around `create_fresh_*_actor_state` calls.
    /// - **Both must be held**: When re-instantiating, both the per-actor lock AND global semaphore must be
    ///   held to ensure we stay under Wasmtime's concurrent limit while serializing per actor.
    /// - **Configurable**: Permit count is configurable via `WasmConfig.max_concurrent_instantiations` (default: 8).
    #[cfg(feature = "component-model")]
    global_reinstantiation_semaphore: Option<Arc<Semaphore>>,

    /// Outbox state shared by all actors of a (tenant, namespace) scope; injected into every
    /// instance's host functions.
    outbox_scopes: Arc<crate::outbox_scopes::OutboxScopes>,
}

impl std::fmt::Debug for WasmRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmRuntime")
            .field("module_cache", &"<ModuleCache>")
            .finish()
    }
}

impl WasmRuntime {
    /// Create new WASM runtime with default configuration
    ///
    /// # Errors
    /// Returns error if wasmtime engine initialization fails
    pub async fn new() -> WasmResult<Self> {
        Self::with_config(WasmConfig::default()).await
    }

    /// Create new WASM runtime with custom configuration
    ///
    /// # Errors
    /// Returns error if wasmtime engine initialization fails
    pub async fn with_config(config: WasmConfig) -> WasmResult<Self> {
        // Create wasmtime engine with Component Model support
        let mut wasmtime_config = wasmtime::Config::new();

        // Enable Component Model (User Decision A2)
        #[cfg(feature = "component-model")]
        wasmtime_config.wasm_component_model(true);

        // Enable async support for tokio integration
        wasmtime_config.async_support(true);

        // Set async stack size (must be >= max_wasm_stack)
        // Python components need larger stacks
        wasmtime_config.async_stack_size(config.limits.max_stack_bytes as usize);

        // Enable fuel metering for resource limits (User Decision A6)
        wasmtime_config.consume_fuel(config.limits.max_fuel > 0);

        // Set memory limits
        if config.limits.max_memory_bytes > 0 {
            wasmtime_config.max_wasm_stack(config.limits.max_stack_bytes as usize);
        }

        // Enable ahead-of-time compilation if requested
        if config.enable_aot {
            // AOT compilation happens during module loading
        }

        // Enable instance pooling for warm starts
        // DISABLED: Pooling allocator to remove Wasmtime's concurrent limit of 10.
        // With per-actor reinstantiation locks serializing re-instantiations per actor,
        // we don't need pooling's memory management benefits, and disabling it removes
        // the hard concurrent limit that was causing "maximum concurrent limit of 10
        // for memory stripe 0 reached" errors.
        //
        // Note: This may have performance implications (no pre-allocated memory pools),
        // but it allows unlimited concurrent instantiations as long as per-actor locks
        // serialize re-instantiations per actor.
        //
        // TODO: Make this configurable via WasmConfig if needed for performance tuning.
        // EXPLICITLY set OnDemand allocation strategy to ensure pooling is disabled.
        // Wasmtime defaults to OnDemand, but we set it explicitly to be certain.
        // OnDemand has no concurrent limit, allowing unlimited concurrent instantiations.
        wasmtime_config.allocation_strategy(wasmtime::InstanceAllocationStrategy::OnDemand);

        // Pooling is disabled - the condition below never executes
        #[allow(clippy::overly_complex_bool_expr)]
        if config.enable_pooling && false {
            let mut pooling = wasmtime::PoolingAllocationConfig::default();
            pooling.max_memory_size(config.limits.max_memory_bytes as usize);
            pooling.total_memories(config.limits.max_pooled_instances);

            // Note: Wasmtime's PoolingAllocationConfig doesn't expose InstanceLimits directly
            // in the public API. The concurrent limit is managed internally by Wasmtime.
            // We handle concurrency at the application level using per-actor re-instantiation
            // locks (Semaphore) to serialize re-instantiations per actor, preventing concurrent
            // re-instantiations that hit Wasmtime's internal memory stripe concurrent limit.

            wasmtime_config
                .allocation_strategy(wasmtime::InstanceAllocationStrategy::Pooling(pooling));
        }

        let engine = Engine::new(&wasmtime_config)
            .map_err(|e| WasmError::CompilationError(e.to_string()))?;

        #[cfg(feature = "component-model")]
        // Global reinstantiation semaphore not needed when pooling is disabled.
        // With pooling disabled, Wasmtime has no concurrent limit, and per-actor locks
        // are sufficient to serialize re-instantiations per actor.
        let global_reinstantiation_semaphore = None;

        Ok(Self {
            engine,
            module_cache: Arc::new(RwLock::new(crate::module_cache::ModuleCache::default())),
            compile_gates: Arc::default(),
            #[cfg(feature = "component-model")]
            global_reinstantiation_semaphore,
            outbox_scopes: Arc::default(),
        })
    }

    /// Load WASM module from bytes
    ///
    /// Parses module bytes, computes hash, and caches the compiled module.
    ///
    /// # Arguments
    /// - `name`: Module name (e.g., "counter-actor")
    /// - `version`: Module version (e.g., "1.0.0")
    /// - `bytes`: WASM module bytes (Component Model format)
    ///
    /// # Returns
    /// Loaded module with computed hash
    ///
    /// # Errors
    /// - [`WasmError::CompilationError`]: Module compilation failed
    /// - [`WasmError::HashMismatch`]: Provided hash doesn't match computed hash
    pub async fn load_module(
        &self,
        name: &str,
        version: &str,
        bytes: &[u8],
    ) -> WasmResult<WasmModule> {
        let start_time = std::time::Instant::now();
        metrics::counter!("plexspaces_wasm_module_load_attempts_total").increment(1);

        if bytes.len() > MAX_MODULE_BYTES {
            metrics::counter!("plexspaces_wasm_module_load_errors_total").increment(1);
            return Err(WasmError::ResourceLimitExceeded(format!(
                "WASM module is {} bytes, the maximum is {} bytes",
                bytes.len(),
                MAX_MODULE_BYTES
            )));
        }

        // Compute SHA-256 hash
        let hash = Self::compute_hash(bytes);

        // Check cache first (a hit only needs the read lock)
        if let Some(hit) = self.cache_hit(&hash, name, version, start_time).await {
            return Ok(hit);
        }

        // One compilation per content hash: concurrent loads of the same bytes (several tenants
        // deploying one module, or a redeploy storm) wait here and take the first one's result
        // instead of each compiling and holding its own copy of the bytes.
        let gate = self.compile_gate(&hash);
        let _compiling = gate.lock().await;
        if let Some(hit) = self.cache_hit(&hash, name, version, start_time).await {
            self.release_compile_gate(&hash, &gate);
            return Ok(hit);
        }
        let loaded = self.compile_and_cache(name, version, bytes, hash.clone(), start_time).await;
        self.release_compile_gate(&hash, &gate);
        loaded
    }

    /// The cached module for `hash`, labelled with the caller's `name` and `version`: a cache
    /// hit is keyed by content, so the stored labels are those of whoever loaded the bytes first.
    async fn cache_hit(
        &self,
        hash: &str,
        name: &str,
        version: &str,
        start_time: std::time::Instant,
    ) -> Option<WasmModule> {
        let cached = self.module_cache.read().await.get(hash)?;
        metrics::histogram!("plexspaces_wasm_module_load_duration_seconds")
            .record(start_time.elapsed().as_secs_f64());
        metrics::counter!("plexspaces_wasm_module_cache_hits_total").increment(1);
        let mut module = (*cached).clone();
        module.name = name.to_string();
        module.version = version.to_string();
        Some(module)
    }

    /// The lock serializing compilation of `hash`.
    fn compile_gate(&self, hash: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.compile_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(hash.to_string())
            .or_default()
            .clone()
    }

    /// Drops the gate of `hash` from the table once nobody else holds or waits on it, so the
    /// table only holds hashes being compiled right now.
    fn release_compile_gate(&self, hash: &str, gate: &Arc<tokio::sync::Mutex<()>>) {
        let mut gates = self
            .compile_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The table and this caller hold two references; any more are waiters.
        if Arc::strong_count(gate) == 2 {
            gates.remove(hash);
        }
    }

    /// Compiles `bytes`, caches the result under `hash` and records the load metrics.
    async fn compile_and_cache(
        &self,
        name: &str,
        version: &str,
        bytes: &[u8],
        hash: String,
        start_time: std::time::Instant,
    ) -> WasmResult<WasmModule> {
        // Compile module
        let compile_start = std::time::Instant::now();

        // Verify WASM magic number before attempting to parse
        if bytes.len() < 4 {
            metrics::counter!("plexspaces_wasm_module_load_errors_total").increment(1);
            return Err(WasmError::CompilationError(format!(
                "WASM module too small: {} bytes (minimum 4 bytes for magic number)",
                bytes.len()
            )));
        }

        let magic = &bytes[0..4];
        if magic != b"\0asm" {
            metrics::counter!("plexspaces_wasm_module_load_errors_total").increment(1);
            return Err(WasmError::CompilationError(format!(
                "Invalid WASM magic number: got {:02x?}, expected 0061736d. File may be corrupted or not a WASM module.",
                magic
            )));
        }

        let compiled = self.compile(bytes).await.inspect_err(|err| {
            metrics::counter!("plexspaces_wasm_module_load_errors_total").increment(1);
            tracing::error!(
                module_name = name,
                module_version = version,
                module_size = bytes.len(),
                error = %err,
                first_16_bytes = format!("{:02x?}", bytes.iter().take(16).collect::<Vec<_>>()),
                "WASM module compilation failed"
            );
        })?;
        let compile_duration = compile_start.elapsed();

        let wasm_module = WasmModule {
            name: name.to_string(),
            version: version.to_string(),
            hash: hash.clone(),
            module: compiled,
            size_bytes: bytes.len() as u64,
        };

        // Cache module (evicts least recently used entries if over the limits)
        self.module_cache
            .write()
            .await
            .insert(hash.clone(), Arc::new(wasm_module.clone()));

        let total_duration = start_time.elapsed();
        metrics::histogram!("plexspaces_wasm_module_load_duration_seconds")
            .record(total_duration.as_secs_f64());
        metrics::histogram!("plexspaces_wasm_module_compile_duration_seconds")
            .record(compile_duration.as_secs_f64());
        metrics::counter!("plexspaces_wasm_modules_loaded_total").increment(1);
        #[cfg(feature = "component-model")]
        if wasm_module.module.is_component() {
            metrics::counter!("plexspaces_wasm_components_loaded_total").increment(1);
        }

        tracing::info!(
            module_name = name,
            module_version = version,
            module_hash = %hash,
            module_size = bytes.len(),
            load_duration_ms = total_duration.as_millis(),
            "WASM module loaded successfully"
        );

        Ok(wasm_module)
    }

    /// Compiles `bytes` on a blocking thread: compiling a multi-megabyte component takes
    /// hundreds of milliseconds to seconds and must not stall a tokio worker.
    async fn compile(&self, bytes: &[u8]) -> WasmResult<CompiledModule> {
        let engine = self.engine.clone();
        let bytes = bytes.to_vec();
        tokio::task::spawn_blocking(move || compile_module_bytes(&engine, &bytes))
            .await
            .map_err(|e| {
                WasmError::CompilationError(format!("module compilation task failed: {e}"))
            })?
    }

    /// Load WASM module from bytes with hash verification
    ///
    /// # Arguments
    /// - `name`: Module name
    /// - `version`: Module version
    /// - `bytes`: WASM module bytes
    /// - `expected_hash`: Expected SHA-256 hash (hex-encoded)
    ///
    /// # Errors
    /// Returns [`WasmError::HashMismatch`] if hash doesn't match
    pub async fn load_module_verified(
        &self,
        name: &str,
        version: &str,
        bytes: &[u8],
        expected_hash: &str,
    ) -> WasmResult<WasmModule> {
        let actual_hash = Self::compute_hash(bytes);

        if actual_hash != expected_hash {
            return Err(WasmError::HashMismatch {
                expected: expected_hash.to_string(),
                actual: actual_hash,
            });
        }

        self.load_module(name, version, bytes).await
    }

    /// Get cached module by hash
    ///
    /// # Arguments
    /// - `hash`: SHA-256 hash (hex-encoded)
    ///
    /// # Returns
    /// Cached module if found, None otherwise
    pub async fn get_module(&self, hash: &str) -> Option<WasmModule> {
        let cache = self.module_cache.read().await;
        cache.get(hash).map(|m| (*m).clone())
    }

    /// Compute SHA-256 hash of bytes
    ///
    /// # Arguments
    /// - `bytes`: Data to hash
    ///
    /// # Returns
    /// Hex-encoded SHA-256 hash
    pub fn compute_hash(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    /// Get number of cached modules
    pub async fn module_count(&self) -> usize {
        let cache = self.module_cache.read().await;
        cache.len()
    }

    /// Clear module cache
    pub async fn clear_cache(&self) {
        let mut cache = self.module_cache.write().await;
        cache.clear();
    }

    /// Get reference to wasmtime Engine
    ///
    /// Used by WasmInstance for creating stores
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Instantiate WASM module with actor ID and configuration
    ///
    /// High-level method that creates a WasmInstance ready to execute.
    ///
    /// # Arguments
    /// - `module`: Compiled WASM module
    /// - `actor_id`: Unique actor identifier
    /// - `initial_state`: Initial state bytes (empty for new actors)
    /// - `config`: WASM configuration (limits, tenant scope, declared service links)
    ///
    /// # Returns
    /// Ready-to-execute WasmInstance
    ///
    /// # Arguments
    /// * `channel_service` - Optional ChannelService for queue/topic operations
    ///
    /// # Errors
    /// Returns error if instantiation fails
    #[allow(clippy::too_many_arguments)]
    pub async fn instantiate(
        &self,
        module: WasmModule,
        actor_id: plexspaces_actor::ActorId,
        initial_state: &[u8],
        config: crate::WasmConfig,
        channel_service: Option<std::sync::Arc<dyn plexspaces_actor::ChannelService>>,
        message_sender: Option<std::sync::Arc<dyn crate::MessageSender>>,
        tuplespace_provider: Option<std::sync::Arc<dyn plexspaces_actor::TupleSpaceProvider>>,
        keyvalue_store: Option<std::sync::Arc<dyn plexspaces_common::KeyValueStore>>,
        process_group_registry: Option<
            std::sync::Arc<plexspaces_actor::process_groups::ProcessGroupRegistry>,
        >,
        lock_manager: Option<std::sync::Arc<dyn plexspaces_actor::LockManager + Send + Sync>>,
        object_registry: Option<
            std::sync::Arc<dyn plexspaces_actor::actor_context::ObjectRegistry>,
        >,
        journal_storage: Option<std::sync::Arc<dyn plexspaces_journaling::JournalStorage>>,
        blob_service: Option<std::sync::Arc<plexspaces_blob::BlobService>>,
        elastic_pool_service: Option<std::sync::Arc<dyn plexspaces_service_traits::elastic_pool::ElasticPoolService>>,
        outbound_http_client: Option<std::sync::Arc<dyn plexspaces_actor::OutboundHttpClient>>,
    ) -> WasmResult<crate::WasmInstance> {
        let _global_permit = if let Some(ref sem) = self.global_reinstantiation_semaphore {
            Some(sem.clone().acquire_owned().await.map_err(|_| {
                WasmError::ActorFunctionError(format!(
                    "Concurrent instantiation limit reached (max_concurrent_instantiations={}). \
                            Reduce load or increase WasmConfig.max_concurrent_instantiations. \
                            Global instantiation semaphore closed.",
                    sem.available_permits()
                ))
            })?)
        } else {
            None
        };

        let limits = store_limits(&config.limits);

        crate::WasmInstance::new(
            &self.engine,
            module,
            actor_id,
            initial_state,
            config.allowed_service_links,
            limits,
            config.limits.max_fuel,
            channel_service,
            message_sender,
            tuplespace_provider,
            keyvalue_store,
            process_group_registry,
            lock_manager,
            object_registry,
            journal_storage,
            blob_service,
            elastic_pool_service,
            outbound_http_client,
            config.durability_enabled,
            #[cfg(feature = "component-model")]
            self.global_reinstantiation_semaphore.clone(),
            #[cfg(not(feature = "component-model"))]
            None,
            config.shared_timer_pool,
            config.tenant_id,
            config.default_namespace,
            config.node_id,
            config.node_grpc_address,
            Some(self.outbox_scopes.clone()),
            config.reminder_wake,
        )
        .await
    }

    /// Check if module is cached
    ///
    /// # Arguments
    /// - `hash`: SHA-256 hash to check
    ///
    /// # Returns
    /// true if module is in cache, false otherwise
    pub async fn contains_module(&self, hash: &str) -> bool {
        let cache = self.module_cache.read().await;
        cache.get(hash).is_some()
    }

    /// List all cached modules
    ///
    /// # Returns
    /// Vector of (name, version, hash) tuples
    pub async fn list_modules(&self) -> Vec<(String, String, String)> {
        let cache = self.module_cache.read().await;
        cache.iter()
    }

    /// Remove module from cache
    ///
    /// # Arguments
    /// - `hash`: SHA-256 hash of module to evict
    ///
    /// # Returns
    /// true if module was removed, false if not found
    pub async fn evict_module(&self, hash: &str) -> bool {
        let mut cache = self.module_cache.write().await;
        cache.evict(hash)
    }

    /// Resolve module by reference (name@version or hash)
    ///
    /// # Arguments
    /// - `module_ref`: Either "name@version" or SHA-256 hash
    ///
    /// # Returns
    /// Cached module if found, None otherwise
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use plexspaces_wasm_runtime::*;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let runtime = WasmRuntime::new().await?;
    /// // By name@version
    /// let module1 = runtime.resolve_module("counter-actor@1.0.0").await;
    ///
    /// // By hash
    /// let module2 = runtime.resolve_module("a1b2c3d4...").await;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn resolve_module(&self, module_ref: &str) -> Option<WasmModule> {
        let cache = self.module_cache.read().await;

        // Try direct hash lookup first
        if let Some(module) = cache.get(module_ref) {
            return Some((*module).clone());
        }

        // Try name@version format
        // NOTE: ModuleCache is hash-based, so name@version lookup requires
        // maintaining a separate index or iterating. For now, only hash-based lookup
        // is supported. This is an acceptable limitation - name@version indexing can be
        // added if needed for specific use cases, but hash-based lookup is the primary method.
        if let Some((name, version)) = module_ref.split_once('@') {
            tracing::debug!(
                name = %name,
                version = %version,
                "name@version lookup not yet supported, use hash instead"
            );
        }

        None
    }
}

// Implement WasmRuntimeTrait to allow WasmRuntime to be used through ServiceLocator
#[async_trait::async_trait]
impl plexspaces_actor::WasmRuntimeTrait for WasmRuntime {
    async fn module_count(&self) -> usize {
        self.module_count().await
    }

    async fn clear_cache(&self) {
        self.clear_cache().await
    }

    async fn load_module(
        &self,
        name: &str,
        version: &str,
        bytes: &[u8],
    ) -> Result<
        std::sync::Arc<dyn std::any::Any + Send + Sync>,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let module = WasmRuntime::load_module(self, name, version, bytes).await?;
        Ok(Arc::new(module) as Arc<dyn std::any::Any + Send + Sync>)
    }

    async fn get_module(
        &self,
        hash: &str,
    ) -> Option<std::sync::Arc<dyn std::any::Any + Send + Sync>> {
        self.get_module(hash)
            .await
            .map(|m| Arc::new(m) as Arc<dyn std::any::Any + Send + Sync>)
    }

    async fn resolve_module(
        &self,
        module_ref: &str,
    ) -> Option<std::sync::Arc<dyn std::any::Any + Send + Sync>> {
        self.resolve_module(module_ref)
            .await
            .map(|m| Arc::new(m) as Arc<dyn std::any::Any + Send + Sync>)
    }

    async fn contains_module(&self, hash: &str) -> bool {
        self.contains_module(hash).await
    }

    async fn list_modules(&self) -> Vec<(String, String, String)> {
        self.list_modules().await
    }

    async fn evict_module(&self, hash: &str) -> bool {
        self.evict_module(hash).await
    }

    async fn instantiate(
        &self,
        module: std::sync::Arc<dyn std::any::Any + Send + Sync>,
        actor_id: String,
        initial_state: &[u8],
        config: std::sync::Arc<dyn std::any::Any + Send + Sync>,
        channel_service: Option<std::sync::Arc<dyn plexspaces_actor::ChannelService>>,
        message_sender: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
        tuplespace_provider: Option<std::sync::Arc<dyn plexspaces_actor::TupleSpaceProvider>>,
        keyvalue_store: Option<std::sync::Arc<dyn plexspaces_common::KeyValueStore>>,
        process_group_registry: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
        lock_manager: Option<std::sync::Arc<dyn plexspaces_actor::LockManager + Send + Sync>>,
        object_registry: Option<std::sync::Arc<dyn plexspaces_actor::ObjectRegistry>>,
        journal_storage: Option<std::sync::Arc<dyn plexspaces_service_traits::JournalStorage>>,
        blob_service: Option<std::sync::Arc<dyn plexspaces_actor::BlobServiceTrait>>,
        outbound_http_client: Option<std::sync::Arc<dyn plexspaces_actor::OutboundHttpClient>>,
    ) -> Result<
        std::sync::Arc<dyn std::any::Any + Send + Sync>,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        // Gate all Wasmtime instantiations (initial + re-) so we stay under the memory-stripe limit.
        // Without this, initial activations (e.g. 10 virtual actors) + re-instantiations can exceed 10 concurrent.
        let _global_permit = if let Some(ref sem) = self.global_reinstantiation_semaphore {
            Some(sem.clone().acquire_owned().await.map_err(|_| {
                Box::new(WasmError::ActorFunctionError(format!(
                    "Concurrent instantiation limit reached (max_concurrent_instantiations={}). \
                                Reduce load or increase WasmConfig.max_concurrent_instantiations. \
                                Global instantiation semaphore closed.",
                    sem.available_permits()
                ))) as Box<dyn std::error::Error + Send + Sync>
            })?)
        } else {
            None
        };

        // Downcast module from Arc<dyn Any> to WasmModule
        let wasm_module = crate::wasm_runtime_helpers::extract_wasm_module(module)?;

        // Downcast config or use default
        let wasm_config = config
            .downcast::<WasmConfig>()
            .map(|c| (*c).clone())
            .unwrap_or_default();

        // TODO(instance-pool): When wasm_config.use_instance_pool is true, get or create per-module
        // InstancePool and checkout instead of WasmInstance::new. Requires binding actor_id and
        // services on checkout. See PROJECT_TRACKER.md and instance_pool.rs.

        let limits = store_limits(&wasm_config.limits);

        // Downcast process_group_registry if provided
        let pg_registry = process_group_registry.and_then(|pg| {
            pg.downcast::<plexspaces_actor::process_groups::ProcessGroupRegistry>()
                .ok()
        });

        // Downcast message_sender from Arc<dyn Any> to Arc<dyn MessageSender>
        // The caller passes Arc<dyn wasm_runtime::MessageSender> wrapped in Arc<dyn Any>
        let wasm_message_sender: Option<std::sync::Arc<dyn crate::MessageSender>> =
            message_sender.and_then(|ms| {
                let result = ms.downcast::<std::sync::Arc<dyn crate::MessageSender>>()
                    .ok()
                    .map(|inner| (*inner).clone());
                if result.is_none() {
                    tracing::warn!("Failed to downcast MessageSender from Arc<dyn Any> - host.ask() will not work");
                }
                result
            });

        // TODO(wasm-runtime pass): replace this `Any` downcast. The hosts call BlobService methods
        // that BlobServiceTrait lacks (upload with group/kind params, ListFilters, by-name ops);
        // widen the trait and hand the hosts `Arc<dyn BlobServiceTrait>` so no downcast is needed.
        // Convert BlobServiceTrait to concrete BlobService via as_any + downcast
        let concrete_blob_service: Option<std::sync::Arc<plexspaces_blob::BlobService>> =
            blob_service
                .map(|bs| bs.as_any())
                .and_then(|any| any.downcast::<plexspaces_blob::BlobService>().ok());

        // Parse actor_id string to ActorId at the boundary
        let parsed_actor_id =
            plexspaces_actor::ActorId::from_canonical(&actor_id).map_err(|err| {
                Box::new(WasmError::ActorFunctionError(format!(
                    "invalid canonical actor id '{}': {err}",
                    actor_id
                ))) as Box<dyn std::error::Error + Send + Sync>
            })?;

        // Create the instance using WasmInstance::new
        let instance = crate::WasmInstance::new(
            &self.engine,
            (*wasm_module).clone(),
            parsed_actor_id,
            initial_state,
            wasm_config.allowed_service_links,
            limits,
            wasm_config.limits.max_fuel,
            channel_service,
            wasm_message_sender,
            tuplespace_provider,
            keyvalue_store,
            pg_registry,
            lock_manager,
            object_registry,
            journal_storage,
            concrete_blob_service,
            None, // elastic_pool_service - caller can add via create_instance when using pool
            outbound_http_client,
            wasm_config.durability_enabled,
            #[cfg(feature = "component-model")]
            self.global_reinstantiation_semaphore.clone(),
            #[cfg(not(feature = "component-model"))]
            None,
            wasm_config.shared_timer_pool,
            wasm_config.tenant_id,
            wasm_config.default_namespace,
            wasm_config.node_id,
            wasm_config.node_grpc_address,
            Some(self.outbox_scopes.clone()),
            wasm_config.reminder_wake,
        )
        .await?;

        Ok(Arc::new(instance) as Arc<dyn std::any::Any + Send + Sync>)
    }

    fn as_any(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn std::any::Any + Send + Sync> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResourceLimits;

    // Simple WASM module: (module (func (export "test") (result i32) i32.const 42))
    const SIMPLE_WASM: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, // Magic: \0asm
        0x01, 0x00, 0x00, 0x00, // Version: 1
        0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f, // Type section
        0x03, 0x02, 0x01, 0x00, // Function section
        0x07, 0x08, 0x01, 0x04, 0x74, 0x65, 0x73, 0x74, 0x00, 0x00, // Export section
        0x0a, 0x06, 0x01, 0x04, 0x00, 0x41, 0x2a, 0x0b, // Code section
    ];

    #[tokio::test]
    async fn test_runtime_creation_default() {
        let runtime = WasmRuntime::new().await;
        assert!(
            runtime.is_ok(),
            "Failed to create runtime: {:?}",
            runtime.err()
        );
    }

    #[tokio::test]
    async fn test_runtime_creation_with_config() {
        let config = WasmConfig {
            limits: ResourceLimits {
                max_memory_bytes: 8 * 1024 * 1024, // 8MB
                max_stack_bytes: 512 * 1024,
                max_fuel: 1_000_000,
                max_execution_time: None,
                max_table_elements: 10_000,
                max_pooled_instances: 10,
            },
            enable_pooling: false,
            enable_aot: false,
            ..Default::default()
        };

        let runtime = WasmRuntime::with_config(config).await;
        assert!(
            runtime.is_ok(),
            "Failed to create runtime with config: {:?}",
            runtime.err()
        );
    }

    #[tokio::test]
    async fn test_compute_hash() {
        let hash = WasmRuntime::compute_hash(SIMPLE_WASM);

        // Hash should be 64 hex characters (32 bytes * 2)
        assert_eq!(hash.len(), 64);

        // Hash should be deterministic
        let hash2 = WasmRuntime::compute_hash(SIMPLE_WASM);
        assert_eq!(hash, hash2);

        // Different data should produce different hash
        let hash3 = WasmRuntime::compute_hash(b"different data");
        assert_ne!(hash, hash3);
    }

    #[tokio::test]
    async fn test_load_module_simple() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        let module = runtime
            .load_module("test-module", "1.0.0", SIMPLE_WASM)
            .await;
        assert!(module.is_ok(), "Failed to load module: {:?}", module.err());

        let module = module.unwrap();
        assert_eq!(module.name, "test-module");
        assert_eq!(module.version, "1.0.0");
        assert_eq!(module.size_bytes, SIMPLE_WASM.len() as u64);
        assert_eq!(module.hash.len(), 64); // SHA-256 hex = 64 chars
    }

    #[tokio::test]
    async fn test_module_caching() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        // Load module first time
        let module1 = runtime
            .load_module("test", "1.0.0", SIMPLE_WASM)
            .await
            .expect("Failed to load module");

        assert_eq!(runtime.module_count().await, 1);

        // Load same module again (should use cache)
        let module2 = runtime
            .load_module("test", "1.0.0", SIMPLE_WASM)
            .await
            .expect("Failed to load module");

        // Should still only have 1 cached module (same hash)
        assert_eq!(runtime.module_count().await, 1);

        // Modules should have same hash
        assert_eq!(module1.hash, module2.hash);
    }

    #[tokio::test]
    async fn a_cache_hit_carries_the_callers_name_and_version() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        runtime.load_module("first", "1.0.0", SIMPLE_WASM).await.unwrap();

        let second = runtime.load_module("second", "2.5.0", SIMPLE_WASM).await.unwrap();

        assert_eq!((second.name.as_str(), second.version.as_str()), ("second", "2.5.0"));
        assert_eq!(runtime.module_count().await, 1);
    }

    #[tokio::test]
    async fn concurrent_loads_of_one_module_share_a_single_compilation() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        let loads: Vec<_> = (0..8)
            .map(|i| {
                let runtime = runtime.clone();
                tokio::spawn(async move {
                    runtime
                        .load_module(&format!("tenant-{i}"), "1.0.0", SIMPLE_WASM)
                        .await
                        .map(|module| module.name)
                })
            })
            .collect();
        for (i, load) in loads.into_iter().enumerate() {
            assert_eq!(load.await.unwrap().unwrap(), format!("tenant-{i}"));
        }

        assert_eq!(runtime.module_count().await, 1);
        assert!(
            runtime.compile_gates.lock().unwrap().is_empty(),
            "finished compilations leave no gate behind"
        );
    }

    #[tokio::test]
    async fn a_failed_compilation_releases_its_gate_and_can_be_retried() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        // Valid magic, invalid body: passes the header check and fails in the compiler.
        let broken = b"\0asm\x01\0\0\0\xff\xff";

        assert!(runtime.load_module("broken", "1.0.0", broken).await.is_err());
        assert!(runtime.load_module("broken", "1.0.0", broken).await.is_err());

        assert!(runtime.compile_gates.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_get_module_by_hash() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        // Load module
        let module = runtime
            .load_module("test", "1.0.0", SIMPLE_WASM)
            .await
            .expect("Failed to load module");

        let hash = module.hash.clone();

        // Get module by hash
        let cached = runtime.get_module(&hash).await;
        assert!(cached.is_some());

        let cached = cached.unwrap();
        assert_eq!(cached.name, "test");
        assert_eq!(cached.hash, hash);

        // Try non-existent hash
        let not_found = runtime.get_module("nonexistent").await;
        assert!(not_found.is_none());
    }

    #[tokio::test]
    async fn test_load_module_verified_success() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        // Compute expected hash
        let expected_hash = WasmRuntime::compute_hash(SIMPLE_WASM);

        // Load with verification
        let module = runtime
            .load_module_verified("test", "1.0.0", SIMPLE_WASM, &expected_hash)
            .await;

        assert!(
            module.is_ok(),
            "Verification should succeed with correct hash"
        );
    }

    #[tokio::test]
    async fn test_load_module_verified_hash_mismatch() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        // Use wrong hash
        let wrong_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        // Load with verification
        let result = runtime
            .load_module_verified("test", "1.0.0", SIMPLE_WASM, wrong_hash)
            .await;

        assert!(result.is_err(), "Verification should fail with wrong hash");

        match result {
            Err(WasmError::HashMismatch { expected, actual }) => {
                assert_eq!(expected, wrong_hash);
                assert_ne!(actual, wrong_hash);
            }
            _ => panic!("Expected HashMismatch error"),
        }
    }

    #[tokio::test]
    async fn test_clear_cache() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        // Load module
        runtime
            .load_module("test", "1.0.0", SIMPLE_WASM)
            .await
            .expect("Failed to load module");

        assert_eq!(runtime.module_count().await, 1);

        // Clear cache
        runtime.clear_cache().await;

        assert_eq!(runtime.module_count().await, 0);
    }

    #[test]
    fn test_component_header_is_detected_by_layer() {
        assert!(is_component_binary(b"\0asm\x0d\x00\x01\x00"));
        assert!(!is_component_binary(b"\0asm\x01\x00\x00\x00"));
        assert!(!is_component_binary(b"\0asm"));
        assert!(!is_component_binary(b""));
    }

    #[tokio::test]
    async fn test_load_module_compiles_by_header_kind() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        let core = runtime.load_module("core", "1.0.0", SIMPLE_WASM).await.unwrap();
        assert!(!core.module.is_component());

        let component_bytes = wat::parse_str("(component)").unwrap();
        let component = runtime
            .load_module("component", "1.0.0", &component_bytes)
            .await
            .unwrap();
        assert!(component.module.is_component());
    }

    #[tokio::test]
    async fn test_load_module_reports_the_failing_kind() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        // A valid header followed by garbage fails as the kind the header announces.
        let mut bad_component = b"\0asm\x0d\x00\x01\x00".to_vec();
        bad_component.extend_from_slice(&[0xff; 8]);
        let error = runtime.load_module("bad", "1.0.0", &bad_component).await.unwrap_err();
        assert!(
            matches!(&error, WasmError::CompilationError(msg) if msg.contains("component")),
            "{error:?}"
        );

        let mut bad_module = b"\0asm\x01\x00\x00\x00".to_vec();
        bad_module.extend_from_slice(&[0xff; 8]);
        let error = runtime.load_module("bad", "1.0.0", &bad_module).await.unwrap_err();
        assert!(
            matches!(&error, WasmError::CompilationError(msg) if msg.contains("module")),
            "{error:?}"
        );
        assert_eq!(runtime.module_count().await, 0, "nothing failed is cached");
    }

    #[tokio::test]
    async fn test_load_module_refuses_oversized_input() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");
        let mut oversized = vec![0u8; MAX_MODULE_BYTES + 1];
        oversized[..4].copy_from_slice(b"\0asm");

        let error = runtime.load_module("big", "1.0.0", &oversized).await.unwrap_err();

        assert!(matches!(error, WasmError::ResourceLimitExceeded(_)), "{error:?}");
        assert_eq!(runtime.module_count().await, 0);
    }

    #[test]
    fn test_store_limits_cap_instances_memories_and_tables() {
        use wasmtime::ResourceLimiter;
        let mut limits = store_limits(&ResourceLimits {
            max_memory_bytes: 1024 * 1024,
            max_table_elements: 77,
            ..Default::default()
        });

        assert_eq!(limits.instances(), MAX_INSTANCES_PER_STORE);
        assert_eq!(limits.memories(), MAX_MEMORIES_PER_STORE);
        assert_eq!(limits.tables(), MAX_TABLES_PER_STORE);
        assert!(limits.memory_growing(0, 1024 * 1024, None).unwrap());
        assert!(!limits.memory_growing(0, 1024 * 1024 + 1, None).unwrap());
        assert!(!limits.table_growing(0, 78, None).unwrap());
    }

    #[tokio::test]
    async fn test_load_invalid_wasm_fails() {
        let runtime = WasmRuntime::new().await.expect("Failed to create runtime");

        let invalid_wasm = b"not valid wasm";

        let result = runtime.load_module("invalid", "1.0.0", invalid_wasm).await;

        assert!(result.is_err(), "Loading invalid WASM should fail");

        match result {
            Err(WasmError::CompilationError(_)) => { /* Expected */ }
            _ => panic!("Expected CompilationError"),
        }
    }
}
