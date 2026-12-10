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

//! Behavior Factory for Dynamic Actor Spawning
//!
//! ## Purpose
//! Enables native Rust applications to dynamically spawn actors from `start_module` strings
//! in ApplicationSpec supervisor trees. This bridges the gap between proto-defined supervisor
//! trees and runtime actor instantiation.
//!
//! ## Problem
//! Native Rust applications cannot dynamically instantiate behaviors from `start_module` strings
//! at runtime because Rust doesn't support dynamic code loading. The `start_module` field in
//! `ChildSpec` is a string like `"my_app::Worker"`, but there's no way to convert this string
//! to a `Box<dyn ActorBehavior>` at runtime without a registry.
//!
//! ## Solution
//! The BehaviorFactory trait and BehaviorRegistry provide a registry pattern where behavior
//! constructors are registered at compile-time or startup, mapping module names to constructors.
//!
//! ## Usage
//! ```rust
//! # use plexspaces_actor::behavior_factory::{BehaviorFactory, BehaviorFactoryError, BehaviorRegistry};
//! # use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, Message};
//! # struct Worker;
//! # impl Worker { fn new() -> Self { Worker } }
//! # #[async_trait::async_trait]
//! # impl Actor for Worker {
//! #     async fn handle_message(&mut self, _ctx: &ActorContext, _msg: Message) -> Result<(), BehaviorError> { Ok(()) }
//! #     fn behavior_type(&self) -> BehaviorType { BehaviorType::GenServer }
//! # }
//! # tokio_test::block_on(async {
//! use plexspaces_actor::{RequestContext, RequestContextExt};
//! let scope = RequestContext::new_without_auth("tenant".into(), "ns".into());
//! let registry = BehaviorRegistry::new();
//! registry
//!     .register_simple(&scope, "my_app", "my_app::Worker", || async {
//!         Ok(Box::new(Worker::new()) as Box<dyn Actor>)
//!     })
//!     .await?;
//!
//! let _behavior = registry.create(&scope, "my_app::Worker", &[]).await?;
//! # Ok::<(), BehaviorFactoryError>(())
//! # }).unwrap();
//! ```
//!
//! ## Design
//! - **BehaviorFactory**: Trait for creating behaviors from module names
//! - **BehaviorRegistry**: Default implementation using a HashMap
//! - **Registration**: Behaviors registered at compile-time or startup
//! - **Error Handling**: Returns `BehaviorFactoryError` for unknown modules or creation failures
//! - **Scope**: entries are keyed by (tenant, namespace, class), so a guest cannot spawn another
//!   application's class by name (confused deputy); a second owner of a key is refused.

use crate::actor_types::Actor;
use crate::{RequestContext, RequestContextExt};
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

/// Error types for behavior factory operations
#[derive(Error, Debug)]
pub enum BehaviorFactoryError {
    /// Unknown module name
    #[error("Unknown behavior module: {0}")]
    UnknownModule(String),

    /// The class is already registered in this scope by another owner
    #[error("Behavior class '{0}' is already registered in this scope by another application")]
    AlreadyRegistered(String),

    /// Failed to create behavior
    #[error("Failed to create behavior from module '{0}': {1}")]
    CreationFailed(String, String),

    /// Invalid arguments
    #[error("Invalid arguments for module '{0}': {1}")]
    InvalidArguments(String, String),
}

/// Trait for creating actor behaviors from module names
///
/// ## Purpose
/// Allows applications to dynamically create behaviors from `start_module` strings
/// defined in ApplicationSpec supervisor trees.
///
/// ## Implementation
/// Implementations should maintain a registry mapping module names to constructors.
/// The registry can be populated at compile-time (via macros) or at runtime (via registration).
///
/// ## Example
/// ```rust
/// # use plexspaces_actor::behavior_factory::{BehaviorFactory, BehaviorFactoryError, BehaviorRegistry};
/// # use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, Message};
/// # struct Worker;
/// # impl Worker { fn new() -> Self { Worker } }
/// # #[async_trait::async_trait]
/// # impl Actor for Worker {
/// #     async fn handle_message(&mut self, _ctx: &ActorContext, _msg: Message) -> Result<(), BehaviorError> { Ok(()) }
/// #     fn behavior_type(&self) -> BehaviorType { BehaviorType::GenServer }
/// # }
/// use plexspaces_actor::RequestContext;
/// use std::collections::HashMap;
///
/// struct MyBehaviorFactory {
///     registry: HashMap<String, Box<dyn Fn(&[u8]) -> Result<Box<dyn Actor>, BehaviorFactoryError> + Send + Sync>>,
/// }
///
/// #[async_trait::async_trait]
/// impl BehaviorFactory for MyBehaviorFactory {
///     async fn create(
///         &self,
///         _scope: &RequestContext,
///         module: &str,
///         args: &[u8],
///     ) -> Result<Box<dyn Actor>, BehaviorFactoryError> {
///         let constructor = self.registry.get(module)
///             .ok_or_else(|| BehaviorFactoryError::UnknownModule(module.to_string()))?;
///         constructor(args)
///     }
///
///     async fn is_registered(&self, _scope: &RequestContext, module: &str) -> bool {
///         self.registry.contains_key(module)
///     }
/// }
/// ```
#[async_trait::async_trait]
pub trait BehaviorFactory: Send + Sync {
    /// Create a behavior from a module name
    ///
    /// ## Arguments
    /// * `scope` - Tenant and namespace of the spawn; only classes of this scope are visible
    /// * `module` - Module name (e.g., "my_app::Worker")
    /// * `args` - Optional arguments (protobuf-encoded, from ChildSpec.args)
    ///
    /// ## Returns
    /// * `Ok(Box<dyn ActorBehavior>)` - Created behavior
    /// * `Err(BehaviorFactoryError)` - Creation failed
    async fn create(
        &self,
        scope: &RequestContext,
        module: &str,
        args: &[u8],
    ) -> Result<Box<dyn Actor>, BehaviorFactoryError>;

    /// Check if a module is registered in `scope`
    ///
    /// ## Arguments
    /// * `scope` - Tenant and namespace to look in
    /// * `module` - Module name to check
    ///
    /// ## Returns
    /// `true` if module is registered, `false` otherwise
    async fn is_registered(&self, scope: &RequestContext, module: &str) -> bool;
}

/// Type alias for asynchronous behavior constructor functions
///
/// The first argument is the spawn scope the class was looked up in, so an instance takes its
/// tenant and namespace from the spawn and not from whatever the registrant captured.
pub type BehaviorConstructor = dyn Fn(
        &RequestContext,
        &[u8],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Box<dyn Actor>, BehaviorFactoryError>> + Send>,
    > + Send
    + Sync;

/// Registry key: (tenant, namespace, class).
type BehaviorKey = (String, String, String);

/// A registered constructor and the application that owns the key.
struct BehaviorEntry {
    owner: String,
    constructor: Box<BehaviorConstructor>,
}

fn key_of(scope: &RequestContext, module: &str) -> BehaviorKey {
    (
        scope.tenant_id().to_string(),
        scope.namespace().to_string(),
        module.to_string(),
    )
}

/// Default implementation of BehaviorFactory using a HashMap registry
///
/// ## Purpose
/// Provides a simple, thread-safe registry for behavior constructors.
///
/// ## Usage
/// ```rust
/// # use plexspaces_actor::behavior_factory::{BehaviorFactory, BehaviorFactoryError, BehaviorRegistry};
/// # use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, Message};
/// # struct Worker;
/// # impl Worker { fn new() -> Self { Worker } }
/// # #[async_trait::async_trait]
/// # impl Actor for Worker {
/// #     async fn handle_message(&mut self, _ctx: &ActorContext, _msg: Message) -> Result<(), BehaviorError> { Ok(()) }
/// #     fn behavior_type(&self) -> BehaviorType { BehaviorType::GenServer }
/// # }
/// # tokio_test::block_on(async {
/// use plexspaces_actor::{RequestContext, RequestContextExt};
/// let scope = RequestContext::new_without_auth("tenant".into(), "ns".into());
/// let registry = BehaviorRegistry::new();
/// registry
///     .register(&scope, "my_app", "my_app::Worker", |_scope, _args| async {
///         Ok(Box::new(Worker::new()) as Box<dyn Actor>)
///     })
///     .await?;
///
/// let _behavior = registry.create(&scope, "my_app::Worker", &[]).await?;
/// # Ok::<(), BehaviorFactoryError>(())
/// # }).unwrap();
/// ```
pub struct BehaviorRegistry {
    entries: Arc<tokio::sync::RwLock<HashMap<BehaviorKey, Arc<BehaviorEntry>>>>,
}

impl BehaviorRegistry {
    /// Create a new behavior registry
    pub fn new() -> Self {
        Self {
            entries: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
        }
    }

    /// Register an asynchronous behavior constructor
    ///
    /// ## Purpose
    /// Registers an async constructor (async-only, so no `block_on()` deadlocks). A key belongs
    /// to its first `owner`: the same owner replaces its constructor, another owner is refused
    /// with [`BehaviorFactoryError::AlreadyRegistered`].
    ///
    /// ## Arguments
    /// * `scope` - Tenant and namespace the class belongs to
    /// * `owner` - Application that owns the entry (see [`Self::unregister_owner`])
    /// * `module` - Module name (e.g., "my_app::Worker")
    /// * `constructor` - Async function that creates the behavior
    ///
    /// ## Example
    /// ```rust
    /// # use plexspaces_actor::behavior_factory::{BehaviorFactory, BehaviorFactoryError, BehaviorRegistry};
    /// # use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, Message};
    /// # struct Worker;
    /// # impl Worker { fn new() -> Self { Worker } }
    /// # #[async_trait::async_trait]
    /// # impl Actor for Worker {
    /// #     async fn handle_message(&mut self, _ctx: &ActorContext, _msg: Message) -> Result<(), BehaviorError> { Ok(()) }
    /// #     fn behavior_type(&self) -> BehaviorType { BehaviorType::GenServer }
    /// # }
    /// # tokio_test::block_on(async {
    /// use plexspaces_actor::{RequestContext, RequestContextExt};
    /// let scope = RequestContext::new_without_auth("tenant".into(), "ns".into());
    /// let registry = BehaviorRegistry::new();
    /// registry
    ///     .register(&scope, "my_app", "my_app::Worker", |_scope, _args| async {
    ///         Ok(Box::new(Worker::new()) as Box<dyn Actor>)
    ///     })
    ///     .await
    ///     .unwrap();
    /// # });
    /// ```
    pub async fn register<F, Fut>(
        &self,
        scope: &RequestContext,
        owner: &str,
        module: impl Into<String>,
        constructor: F,
    ) -> Result<(), BehaviorFactoryError>
    where
        F: Fn(&RequestContext, &[u8]) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Box<dyn Actor>, BehaviorFactoryError>>
            + Send
            + 'static,
    {
        let module_name = module.into();
        let key = key_of(scope, &module_name);
        let mut entries = self.entries.write().await;
        if entries.get(&key).is_some_and(|existing| existing.owner != owner) {
            return Err(BehaviorFactoryError::AlreadyRegistered(module_name));
        }
        let constructor: Box<BehaviorConstructor> =
            Box::new(move |scope: &RequestContext, args: &[u8]| {
                Box::pin(constructor(scope, args))
            });
        entries.insert(
            key,
            Arc::new(BehaviorEntry {
                owner: owner.to_string(),
                constructor,
            }),
        );
        Ok(())
    }

    /// Removes every entry `owner` registered in `scope`, e.g. when its application is undeployed.
    pub async fn unregister_owner(&self, scope: &RequestContext, owner: &str) {
        let (tenant, namespace) = (scope.tenant_id(), scope.namespace());
        self.entries.write().await.retain(|(t, n, _), entry| {
            !(t == tenant && n == namespace && entry.owner == owner)
        });
    }

    /// Register a behavior constructor that doesn't use arguments
    ///
    /// ## Arguments
    /// * `scope` - Tenant and namespace the class belongs to
    /// * `owner` - Application that owns the entry
    /// * `module` - Module name
    /// * `constructor` - Async function that creates the behavior (ignores args)
    ///
    /// ## Example
    /// ```rust
    /// # use plexspaces_actor::behavior_factory::{BehaviorFactory, BehaviorFactoryError, BehaviorRegistry};
    /// # use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, Message};
    /// # struct Worker;
    /// # impl Worker { fn new() -> Self { Worker } }
    /// # #[async_trait::async_trait]
    /// # impl Actor for Worker {
    /// #     async fn handle_message(&mut self, _ctx: &ActorContext, _msg: Message) -> Result<(), BehaviorError> { Ok(()) }
    /// #     fn behavior_type(&self) -> BehaviorType { BehaviorType::GenServer }
    /// # }
    /// # tokio_test::block_on(async {
    /// use plexspaces_actor::{RequestContext, RequestContextExt};
    /// let scope = RequestContext::new_without_auth("tenant".into(), "ns".into());
    /// let registry = BehaviorRegistry::new();
    /// registry
    ///     .register_simple(&scope, "my_app", "my_app::Worker", || async {
    ///         Ok(Box::new(Worker::new()) as Box<dyn Actor>)
    ///     })
    ///     .await
    ///     .unwrap();
    /// # });
    /// ```
    pub async fn register_simple<F, Fut>(
        &self,
        scope: &RequestContext,
        owner: &str,
        module: impl Into<String>,
        constructor: F,
    ) -> Result<(), BehaviorFactoryError>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Box<dyn Actor>, BehaviorFactoryError>>
            + Send
            + 'static,
    {
        self.register(scope, owner, module, move |_, _| constructor())
            .await
    }

    /// Get the module names registered in `scope`
    pub async fn registered_modules(&self, scope: &RequestContext) -> Vec<String> {
        let (tenant, namespace) = (scope.tenant_id(), scope.namespace());
        let entries = self.entries.read().await;
        entries
            .keys()
            .filter(|(t, n, _)| t == tenant && n == namespace)
            .map(|(_, _, module)| module.clone())
            .collect()
    }
}

impl Default for BehaviorRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// Implement Service trait so BehaviorRegistry can be registered in ServiceLocator
impl crate::Service for BehaviorRegistry {
    fn service_name(&self) -> String {
        "BehaviorRegistry".to_string()
    }
}

#[async_trait::async_trait]
impl BehaviorFactory for BehaviorRegistry {
    async fn create(
        &self,
        scope: &RequestContext,
        module: &str,
        args: &[u8],
    ) -> Result<Box<dyn Actor>, BehaviorFactoryError> {
        // A class of another scope is reported exactly like an unknown one. The lock is not
        // held while the constructor runs (it may instantiate a module).
        let entry = self
            .entries
            .read()
            .await
            .get(&key_of(scope, module))
            .cloned()
            .ok_or_else(|| BehaviorFactoryError::UnknownModule(module.to_string()))?;

        (entry.constructor)(scope, args)
            .await
            .map_err(|e| BehaviorFactoryError::CreationFailed(module.to_string(), e.to_string()))
    }

    async fn is_registered(&self, scope: &RequestContext, module: &str) -> bool {
        self.entries
            .read()
            .await
            .contains_key(&key_of(scope, module))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor_types::Actor;
    use crate::Message;

    struct TestBehavior;

    #[async_trait::async_trait]
    impl Actor for TestBehavior {
        async fn handle_message(
            &mut self,
            _ctx: &crate::ActorContext,
            _msg: Message,
        ) -> Result<(), crate::BehaviorError> {
            Ok(())
        }

        fn behavior_type(&self) -> crate::BehaviorType {
            crate::BehaviorType::GenServer
        }
    }

    fn scope(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    async fn register(
        registry: &BehaviorRegistry,
        scope: &RequestContext,
        owner: &str,
        module: &str,
    ) -> Result<(), BehaviorFactoryError> {
        registry
            .register_simple(scope, owner, module, || async {
                Ok(Box::new(TestBehavior) as Box<dyn Actor>)
            })
            .await
    }

    #[tokio::test]
    async fn test_register_and_create() {
        let registry = BehaviorRegistry::new();
        let scope = scope("t", "ns");
        register(&registry, &scope, "app", "test::Worker").await.unwrap();

        let _behavior = registry.create(&scope, "test::Worker", &[]).await.unwrap();
        assert!(registry.is_registered(&scope, "test::Worker").await);
        assert!(!registry.is_registered(&scope, "test::Unknown").await);
    }

    #[tokio::test]
    async fn test_unknown_module() {
        let registry = BehaviorRegistry::new();
        let result = registry.create(&scope("t", "ns"), "test::Unknown", &[]).await;
        assert!(matches!(
            result,
            Err(BehaviorFactoryError::UnknownModule(_))
        ));
    }

    #[tokio::test]
    async fn test_registered_modules() {
        let registry = BehaviorRegistry::new();
        let scope = scope("t", "ns");
        register(&registry, &scope, "app", "test::Worker1").await.unwrap();
        register(&registry, &scope, "app", "test::Worker2").await.unwrap();
        register(&registry, &self::scope("t", "other"), "app", "test::Worker3")
            .await
            .unwrap();

        let modules = registry.registered_modules(&scope).await;
        assert_eq!(modules.len(), 2);
        assert!(modules.contains(&"test::Worker1".to_string()));
        assert!(modules.contains(&"test::Worker2".to_string()));
    }

    #[tokio::test]
    async fn another_owner_of_a_key_is_refused_and_the_entry_is_untouched() {
        let registry = BehaviorRegistry::new();
        let scope = scope("t", "ns");
        registry
            .register(&scope, "app-a", "Worker", |_, _| async {
                Err(BehaviorFactoryError::InvalidArguments("Worker".into(), "from a".into()))
            })
            .await
            .unwrap();

        let refused = register(&registry, &scope, "app-b", "Worker").await;
        assert!(matches!(refused, Err(BehaviorFactoryError::AlreadyRegistered(_))));
        // A's constructor still answers: B did not overwrite it.
        let err = registry.create(&scope, "Worker", &[]).await.err().unwrap();
        assert!(err.to_string().contains("from a"), "{err}");
    }

    #[tokio::test]
    async fn the_same_owner_registers_again_and_replaces_the_constructor() {
        let registry = BehaviorRegistry::new();
        let scope = scope("t", "ns");
        registry
            .register(&scope, "app", "Worker", |_, _| async {
                Err(BehaviorFactoryError::InvalidArguments("Worker".into(), "old".into()))
            })
            .await
            .unwrap();
        register(&registry, &scope, "app", "Worker").await.unwrap();

        assert!(registry.create(&scope, "Worker", &[]).await.is_ok());
    }

    #[tokio::test]
    async fn a_class_is_invisible_across_tenants_and_namespaces() {
        let registry = BehaviorRegistry::new();
        register(&registry, &scope("t", "ns"), "app-a", "Worker").await.unwrap();

        for other in [scope("t2", "ns"), scope("t", "ns2")] {
            assert!(!registry.is_registered(&other, "Worker").await);
            let err = registry.create(&other, "Worker", &[]).await.err().unwrap();
            assert!(matches!(err, BehaviorFactoryError::UnknownModule(_)));
            // The same class name in another scope is a separate key, owned by its own app.
            register(&registry, &other, "app-b", "Worker").await.unwrap();
        }
    }

    #[tokio::test]
    async fn unregister_owner_removes_only_its_entries_in_that_scope() {
        let registry = BehaviorRegistry::new();
        let scope = scope("t", "ns");
        register(&registry, &scope, "app-a", "A1").await.unwrap();
        register(&registry, &scope, "app-a", "A2").await.unwrap();
        register(&registry, &scope, "app-b", "B1").await.unwrap();
        register(&registry, &self::scope("t", "other"), "app-a", "A1").await.unwrap();

        registry.unregister_owner(&scope, "app-a").await;

        assert!(!registry.is_registered(&scope, "A1").await);
        assert!(!registry.is_registered(&scope, "A2").await);
        assert!(registry.is_registered(&scope, "B1").await);
        assert!(registry.is_registered(&self::scope("t", "other"), "A1").await);
        // The key is free again for another application.
        register(&registry, &scope, "app-c", "A1").await.unwrap();
    }

    #[tokio::test]
    async fn the_constructor_receives_the_scope_of_the_lookup() {
        let registry = BehaviorRegistry::new();
        let scope = scope("t", "ns");
        registry
            .register(&scope, "app", "Worker", |lookup, _| {
                let seen = format!("{}/{}", lookup.tenant_id(), lookup.namespace());
                async move {
                    Err(BehaviorFactoryError::InvalidArguments("Worker".into(), seen))
                }
            })
            .await
            .unwrap();

        let err = registry.create(&scope, "Worker", &[]).await.err().unwrap();
        assert!(err.to_string().contains("t/ns"), "{err}");
    }
}
