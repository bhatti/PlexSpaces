// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! WasmRuntimeTrait: module management of the WASM runtime for callers that must not depend on
//! the `wasm-runtime` crate (the ServiceLocator, the module gRPC service).
//!
//! Decision: instantiation is not part of this trait. It needs the concrete module, config and
//! instance types, and the crates that instantiate guests (application, services, node) depend
//! on `plexspaces-wasm-runtime` directly and call `WasmRuntime::instantiate`. Putting it here
//! meant `Arc<dyn Any>` for every argument and the result.

use async_trait::async_trait;

/// Module cache management of a WASM runtime.
#[async_trait]
pub trait WasmRuntimeTrait: Send + Sync {
    /// Number of cached modules.
    async fn module_count(&self) -> usize;
    /// Drops every cached module.
    async fn clear_cache(&self);
    /// Compiles and caches `bytes`; returns the content hash that keys the module.
    async fn load_module(
        &self,
        name: &str,
        version: &str,
        bytes: &[u8],
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>>;
    /// Whether the module with content hash `hash` is cached.
    async fn contains_module(&self, hash: &str) -> bool;
    /// `(name, version, hash)` of every cached module.
    async fn list_modules(&self) -> Vec<(String, String, String)>;
    /// Removes the module with content hash `hash`; false when it was not cached.
    async fn evict_module(&self, hash: &str) -> bool;
}
