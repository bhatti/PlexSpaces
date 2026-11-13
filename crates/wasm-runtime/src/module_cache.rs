// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Content-addressed module cache with LRU eviction

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::WasmModule;

// Metrics are recorded via the metrics crate macros (no import needed)

/// Default bound on the summed source size of cached modules (1 GiB). Compiled code is a small
/// multiple of the source size, so this keeps the cache's footprint predictable even when
/// every cached module is a 10-15 MB SDK component.
pub const DEFAULT_MAX_CACHE_BYTES: usize = 1024 * 1024 * 1024;

/// One cached module and when it was last used.
struct Entry {
    module: Arc<WasmModule>,
    /// Value of the cache's use counter at the last `get` or `insert`; the smallest is the
    /// least recently used. Atomic so a hit needs only `&self` (the runtime's read lock).
    last_used: AtomicU64,
}

/// Module cache for WASM modules (content-addressed by SHA-256 hash)
///
/// ## Design
/// - Content-addressed by SHA-256 hash (same module = same hash)
/// - Bounded by entry count and by the summed source size of the modules
/// - LRU eviction when either bound is exceeded; a hit is O(1) and takes `&self`, eviction
///   scans for the oldest use stamp
/// - Thread-safe when wrapped in `Arc<RwLock<>>`
/// - Tracks cache hits/misses for metrics
pub struct ModuleCache {
    /// Maximum number of modules to cache
    capacity: usize,
    /// Maximum summed `size_bytes` of cached modules
    max_bytes: usize,
    /// Summed `size_bytes` of cached modules
    total_bytes: usize,
    /// Monotonic use counter handing out `Entry::last_used` stamps
    use_counter: AtomicU64,
    /// hash -> entry
    modules: HashMap<String, Entry>,
}

impl ModuleCache {
    /// Create new module cache bounded by entry count only
    ///
    /// ## Arguments
    /// * `capacity` - Maximum number of modules to cache
    pub fn new(capacity: usize) -> Self {
        Self::with_limits(capacity, usize::MAX)
    }

    /// Create new module cache bounded by entry count and by the summed source size of its modules
    ///
    /// ## Arguments
    /// * `capacity` - Maximum number of modules to cache
    /// * `max_bytes` - Maximum summed `WasmModule::size_bytes`; least recently used modules are
    ///   evicted until the cache fits
    pub fn with_limits(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity,
            max_bytes,
            total_bytes: 0,
            use_counter: AtomicU64::new(0),
            modules: HashMap::new(),
        }
    }

    fn next_stamp(&self) -> u64 {
        self.use_counter.fetch_add(1, Ordering::Relaxed)
    }

    /// Get module by hash (marks it most recently used)
    ///
    /// ## Returns
    /// Cloned `Arc<WasmModule>` if found, None otherwise
    pub fn get(&self, hash: &str) -> Option<Arc<WasmModule>> {
        match self.modules.get(hash) {
            Some(entry) => {
                entry.last_used.store(self.next_stamp(), Ordering::Relaxed);
                metrics::counter!("plexspaces_wasm_module_cache_hits_total").increment(1);
                Some(Arc::clone(&entry.module))
            }
            None => {
                metrics::counter!("plexspaces_wasm_module_cache_misses_total").increment(1);
                None
            }
        }
    }

    /// Insert module into cache (evicts least recently used modules while over a bound)
    ///
    /// ## Arguments
    /// * `hash` - SHA-256 hash of module bytes
    /// * `module` - Compiled WASM module
    pub fn insert(&mut self, hash: String, module: Arc<WasmModule>) {
        // If already exists, just update LRU order
        if let Some(entry) = self.modules.get(&hash) {
            entry.last_used.store(self.next_stamp(), Ordering::Relaxed);
            return;
        }

        self.total_bytes += module.size_bytes as usize;
        let last_used = AtomicU64::new(self.next_stamp());
        self.modules.insert(hash, Entry { module, last_used });

        while !self.modules.is_empty()
            && (self.modules.len() > self.capacity || self.total_bytes > self.max_bytes)
        {
            self.evict_least_recently_used();
        }

        metrics::gauge!("plexspaces_wasm_module_cache_size").set(self.modules.len() as f64);
    }

    fn evict_least_recently_used(&mut self) {
        let oldest = self
            .modules
            .iter()
            .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
            .map(|(hash, _)| hash.clone());
        if let Some(hash) = oldest {
            self.remove(&hash);
        }
    }

    /// Removes `hash` and records the eviction; false when it was not cached.
    fn remove(&mut self, hash: &str) -> bool {
        match self.modules.remove(hash) {
            Some(entry) => {
                self.total_bytes -= entry.module.size_bytes as usize;
                metrics::counter!("plexspaces_wasm_module_cache_evictions_total").increment(1);
                metrics::histogram!("plexspaces_wasm_module_cache_evicted_size_bytes")
                    .record(entry.module.size_bytes as f64);
                true
            }
            None => false,
        }
    }

    /// Evict module by hash (manual eviction)
    pub fn evict(&mut self, hash: &str) -> bool {
        let removed = self.remove(hash);
        if removed {
            metrics::gauge!("plexspaces_wasm_module_cache_size").set(self.modules.len() as f64);
        }
        removed
    }

    /// Clear all modules from cache
    pub fn clear(&mut self) {
        let count = self.modules.len();
        self.modules.clear();
        self.total_bytes = 0;
        metrics::gauge!("plexspaces_wasm_module_cache_size").set(0.0);
        metrics::counter!("plexspaces_wasm_module_cache_clears_total").increment(count as u64);
    }

    /// Get current cache size
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    /// Summed source size of the cached modules
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Check if cache is empty
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    /// Iterate over all cached modules (for listing)
    /// Returns vector of (name, version, hash) tuples
    pub fn iter(&self) -> Vec<(String, String, String)> {
        self.modules
            .values()
            .map(|entry| {
                (
                    entry.module.name.clone(),
                    entry.module.version.clone(),
                    entry.module.hash.clone(),
                )
            })
            .collect()
    }
}

impl Default for ModuleCache {
    fn default() -> Self {
        Self::with_limits(1000, DEFAULT_MAX_CACHE_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::WasmModuleInner;

    // (module (func (export "test") (result i32) i32.const 42))
    const SIMPLE_WASM: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f,
        0x03, 0x02, 0x01, 0x00, 0x07, 0x08, 0x01, 0x04, 0x74, 0x65, 0x73, 0x74, 0x00, 0x00, 0x0a,
        0x06, 0x01, 0x04, 0x00, 0x41, 0x2a, 0x0b,
    ];

    /// A real compiled module that claims `size_bytes` of source.
    fn module(hash: &str, size_bytes: u64) -> Arc<WasmModule> {
        let engine = wasmtime::Engine::default();
        let compiled = wasmtime::Module::new(&engine, SIMPLE_WASM).unwrap();
        Arc::new(WasmModule {
            name: format!("module-{hash}"),
            version: "1.0.0".to_string(),
            hash: hash.to_string(),
            module: WasmModuleInner::Module(Arc::new(compiled)),
            size_bytes,
        })
    }

    #[test]
    fn test_new() {
        let cache = ModuleCache::new(100);
        assert_eq!(cache.capacity, 100);
        assert!(cache.is_empty());
    }

    #[test]
    fn test_default() {
        let cache = ModuleCache::default();
        assert_eq!(cache.capacity, 1000);
        assert_eq!(cache.max_bytes, DEFAULT_MAX_CACHE_BYTES);
    }

    #[test]
    fn test_insert_and_get() {
        let mut cache = ModuleCache::new(10);
        assert!(cache.get("a").is_none());
        cache.insert("a".to_string(), module("a", 10));
        assert_eq!(cache.get("a").unwrap().hash, "a");
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 10);
    }

    #[test]
    fn test_hit_needs_only_a_shared_reference() {
        let mut cache = ModuleCache::new(10);
        cache.insert("a".to_string(), module("a", 1));
        let shared: &ModuleCache = &cache;
        assert!(shared.get("a").is_some());
        assert!(shared.get("missing").is_none());
    }

    #[test]
    fn test_lru_eviction_by_count_keeps_recently_used() {
        let mut cache = ModuleCache::new(2);
        cache.insert("a".to_string(), module("a", 1));
        cache.insert("b".to_string(), module("b", 1));
        // Touch "a" so "b" is the least recently used.
        assert!(cache.get("a").is_some());
        cache.insert("c".to_string(), module("c", 1));

        assert!(cache.get("b").is_none(), "least recently used is evicted");
        assert!(cache.get("a").is_some());
        assert!(cache.get("c").is_some());
    }

    #[test]
    fn test_eviction_by_bytes() {
        let mut cache = ModuleCache::with_limits(10, 100);
        cache.insert("a".to_string(), module("a", 60));
        cache.insert("b".to_string(), module("b", 30));
        assert_eq!(cache.total_bytes(), 90);

        cache.insert("c".to_string(), module("c", 40));

        assert!(cache.get("a").is_none(), "oldest evicted until the cache fits");
        assert!(cache.get("b").is_some());
        assert!(cache.get("c").is_some());
        assert_eq!(cache.total_bytes(), 70);
    }

    #[test]
    fn test_reinsert_refreshes_without_double_counting() {
        let mut cache = ModuleCache::with_limits(2, 100);
        cache.insert("a".to_string(), module("a", 10));
        cache.insert("b".to_string(), module("b", 10));
        cache.insert("a".to_string(), module("a", 10));
        assert_eq!(cache.total_bytes(), 20);

        cache.insert("c".to_string(), module("c", 10));
        assert!(cache.get("b").is_none(), "re-inserting a made b the oldest");
        assert!(cache.get("a").is_some());
    }

    #[test]
    fn test_evict_and_clear_update_the_byte_total() {
        let mut cache = ModuleCache::new(10);
        cache.insert("a".to_string(), module("a", 10));
        cache.insert("b".to_string(), module("b", 20));

        assert!(cache.evict("a"));
        assert!(!cache.evict("a"));
        assert_eq!(cache.total_bytes(), 20);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn test_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<ModuleCache>();
        assert_sync::<ModuleCache>();
    }
}
