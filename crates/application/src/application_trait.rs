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

//! # PlexSpaces Application Trait
//!
//! ## Purpose
//! Provides the `Application` trait for implementing business logic layers that run on PlexSpaces nodes.
//! Follows Erlang/OTP application behavior pattern while optimizing for containerized deployments.
//!
//! ## Architecture Context
//! In PlexSpaces (following Erlang/OTP principles):
//! - **Node** = Infrastructure layer (gRPC, actor registry, remoting, health checks)
//! - **Application** = Business logic layer (supervision trees, workers, domain actors)
//! - **Release** = Docker image with Node binary as entry point
//!
//! See: `docs/actor-system.md` for full architecture documentation.
//!
//! ## Design Principles
//! 1. **Proto-First**: Data models defined in `proto/plexspaces/v1/application/application.proto`
//! 2. **Trait in Rust**: Application trait defines behavior (Rust-specific)
//! 3. **One app per node**: Default to single application per container
//! 4. **Clear separation**: Node provides infrastructure, Application implements logic
//!
//! ## Examples
//!
//! ### Basic Application Implementation
//! ```rust
//! use plexspaces_application::{Application, ApplicationNode, ApplicationError};
//! use plexspaces_proto::v1::application::ApplicationSpec;
//! use async_trait::async_trait;
//! use std::sync::Arc;
//!
//! pub struct MyApplication {
//!     config: ApplicationSpec,
//! }
//!
//! #[async_trait]
//! impl Application for MyApplication {
//!     fn name(&self) -> &str {
//!         &self.config.name
//!     }
//!
//!     fn version(&self) -> &str {
//!         &self.config.version
//!     }
//!
//!     async fn start(&mut self, node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
//!         // Spawn supervision tree, workers, etc.
//!         Ok(())
//!     }
//!
//!     async fn stop(&mut self) -> Result<(), ApplicationError> {
//!         // Graceful shutdown: drain work, save state
//!         Ok(())
//!     }
//!
//!     fn as_any(&self) -> &dyn std::any::Any {
//!         self
//!     }
//! }
//! ```

use async_trait::async_trait;
use plexspaces_actor::{BlobServiceTrait, InitializableServiceLocator};
use prost_types;
use std::sync::Arc;
use thiserror::Error;

// Re-export proto types for convenience
pub use plexspaces_proto::v1::application::{
    ApplicationSpec, ApplicationState, ApplicationStatistics, HealthStatus,
};

/// Application trait for implementing business logic layers
///
/// ## Purpose
/// Defines the lifecycle and behavior of a PlexSpaces application (business logic layer).
/// Applications implement domain-specific logic using the infrastructure provided by the Node.
///
/// ## Lifecycle
/// 1. **Creation**: Application struct instantiated with config and environment
/// 2. **Start**: `start()` called, application spawns supervision tree and actors
/// 3. **Running**: Application processes work via actors
/// 4. **Stop**: `stop()` called, application drains work and saves state
///
/// ## Design Notes
/// - Applications receive a reference to `ApplicationNode` (minimal Node interface)
/// - Applications are responsible for their own supervision trees
/// - Applications should implement graceful shutdown (drain in-flight work)
/// - Applications can be tested with mock `ApplicationNode` implementations
///
/// ## Configuration
/// Application configuration is loaded from TOML and parsed into `ApplicationSpec` proto message.
#[async_trait]
pub trait Application: Send + Sync {
    /// Application name (must match TOML [[applications]].name)
    ///
    /// ## Examples
    /// - "genomics-coordinator"
    /// - "finance-risk-workers"
    fn name(&self) -> &str;

    /// Application version (semantic versioning)
    ///
    /// ## Examples
    /// - "0.1.0"
    /// - "1.2.3"
    fn version(&self) -> &str;

    /// Start the application
    ///
    /// ## Purpose
    /// Initialize application resources and spawn actors/supervision trees.
    ///
    /// ## Arguments
    /// * `node` - Reference to minimal Node interface providing infrastructure
    ///
    /// ## Returns
    /// * `Ok(())` - Application started successfully
    /// * `Err(ApplicationError)` - Startup failed
    ///
    /// ## Typical Implementation
    /// 1. Create root supervision tree
    /// 2. Spawn worker pools based on environment config
    /// 3. Initialize application-specific resources
    /// 4. Register actors with node
    async fn start(&mut self, node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError>;

    /// Stop the application gracefully
    ///
    /// ## Purpose
    /// Perform graceful shutdown: drain in-flight work, save state, cleanup resources.
    ///
    /// ## Returns
    /// * `Ok(())` - Application stopped successfully
    /// * `Err(ApplicationError)` - Shutdown failed
    ///
    /// ## Typical Implementation
    /// 1. Stop accepting new work
    /// 2. Drain in-flight messages/tasks
    /// 3. Save durable state (if applicable)
    /// 4. Stop supervision tree and actors
    /// 5. Disconnect from external services
    ///
    /// ## Timeout
    /// Applications have `shutdown_timeout` from `ApplicationSpec` to complete.
    /// If exceeded, node may force kill the application.
    async fn stop(&mut self) -> Result<(), ApplicationError>;

    /// Cleanup application-owned durable state during explicit undeploy.
    ///
    /// ## Purpose
    /// Removes registrations and persisted state that should not survive a full undeploy.
    /// This is distinct from `stop()`, which only performs graceful runtime shutdown.
    async fn cleanup_for_undeploy(&mut self) -> Result<(), ApplicationError> {
        Ok(())
    }

    /// Health check for application
    ///
    /// ## Purpose
    /// Report application health status for monitoring and readiness probes.
    ///
    /// ## Returns
    /// `HealthStatus` from proto (Healthy, Degraded, Unhealthy)
    ///
    /// ## Design Notes
    /// - Default implementation returns `Healthy`
    /// - Override for custom health checks
    /// - Called periodically by Node health service
    /// - Used for Kubernetes readiness/liveness probes
    async fn health_check(&self) -> HealthStatus {
        HealthStatus::HealthStatusHealthy
    }

    /// Get reference to Any for downcasting
    ///
    /// ## Purpose
    /// Allows downcasting to concrete application types (SpecApplication, WasmApplication).
    ///
    /// ## Returns
    /// Reference to `std::any::Any` for type checking and downcasting
    fn as_any(&self) -> &dyn std::any::Any;

    /// Module hash for cleanup on undeploy (WASM applications only).
    ///
    /// ## Purpose
    /// When unregistering a WASM application, the runtime can evict the compiled module
    /// from cache to avoid memory leaks. Non-WASM applications return `None`.
    ///
    /// ## Returns
    /// `Some(hash)` for WASM apps (to evict from module cache), `None` otherwise
    fn module_hash_for_cleanup(&self) -> Option<String> {
        None
    }

    /// Supervisor-tree outcomes recorded since the last call, for the application manager to
    /// publish as metrics. Applications without a supervision tree record none.
    fn take_lifecycle_report(&self) -> Option<crate::lifecycle_report::LifecycleReport> {
        None
    }

    /// The root supervisor this application declares, from which the manager counts the
    /// supervisors it tracks. Applications that declare none return `None`.
    fn supervisor_spec(&self) -> Option<&plexspaces_proto::supervision::v1::SupervisorSpec> {
        None
    }

    /// What the manager reads from the application's declared spec to order and bound its
    /// lifecycle. Read once, at registration. Applications without a spec return the default
    /// (no dependencies, the manager's start limit).
    fn settings(&self) -> ApplicationSettings<'_> {
        ApplicationSettings::default()
    }
}

/// The part of an application's `ApplicationSpec` the manager acts on, borrowed from the
/// application.
///
/// Design decision: one accessor returning one small struct instead of a trait method per
/// field, so a new setting is a field here and not a new method on every implementation.
/// Rejected alternative: a trait method per setting, which grows the trait with every setting.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApplicationSettings<'a> {
    /// Names of the applications of the same tenant that must be running before this one starts
    /// (`ApplicationSpec.dependencies`). Empty for none.
    pub dependencies: &'a [String],
    /// Own limit for one start (`ApplicationSpec.start_timeout`); `None` means the manager's
    /// default. The manager validates it at registration.
    pub start_timeout: Option<&'a prost_types::Duration>,
}

impl<'a> ApplicationSettings<'a> {
    /// The settings declared by `spec`.
    pub fn from_spec(spec: &'a ApplicationSpec) -> Self {
        Self {
            dependencies: &spec.dependencies,
            start_timeout: spec.start_timeout.as_ref(),
        }
    }
}

/// Why an application is `Failed`. It decides whether the manager starts it again by itself:
/// only a start that failed and whose cleanup stop succeeded leaves nothing behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCause {
    /// `start()` failed or timed out and the cleanup `stop()` succeeded: restartable.
    StartFailed,
    /// `start()` failed or timed out and the cleanup `stop()` failed or timed out: it may have
    /// left actors or registrations behind.
    CleanupFailed,
    /// `stop()` failed or timed out.
    StopFailed,
    /// A start or stop was abandoned (a panic in the application or its task).
    Abandoned,
}

impl std::fmt::Display for FailureCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FailureCause::StartFailed => "its start failed",
            FailureCause::CleanupFailed => "its start failed and the cleanup stop failed",
            FailureCause::StopFailed => "its stop failed",
            FailureCause::Abandoned => "a start or stop was abandoned",
        })
    }
}

/// Minimal Node interface needed by Applications
///
/// ## Purpose
/// Defines the minimal infrastructure services that Applications need from the Node.
/// This trait allows applications to be tested with mock implementations.
///
/// ## Design Notes
/// - Applications should NOT access Node internals directly
/// - This trait provides a stable interface for application development
/// - Mock implementations can be used for testing applications in isolation
/// - `ActorFactory` and other services are accessed via `service_locator().get_actor_factory()`,
///   not as a direct method on `ApplicationNode` — keeping this trait minimal and stable
#[async_trait]
pub trait ApplicationNode: Send + Sync {
    /// Get node ID
    fn id(&self) -> &str;

    /// Get node listen address (gRPC server address)
    fn listen_addr(&self) -> &str;

    /// Get ServiceLocator (optional - only Node implements this)
    ///
    /// ## Purpose
    /// Allows applications to access ServiceLocator for other services.
    /// Node implementations return Some(service_locator), mocks return None.
    ///
    /// ## Returns
    /// Some(ServiceLocator) if available, None otherwise
    fn service_locator(&self) -> Option<Arc<dyn plexspaces_actor::ServiceLocator>> {
        None
    }

    /// Get InitializableServiceLocator (optional - only Node implements this)
    ///
    /// ## Purpose
    /// Allows startup/initialization code to register services.
    /// Node implementations return Some(...), mocks return None.
    ///
    /// ## Returns
    /// Some(InitializableServiceLocator) if available, None otherwise
    fn initializable_service_locator(&self) -> Option<Arc<dyn InitializableServiceLocator>> {
        None
    }

    /// Get BlobService if available.
    ///
    /// ## Purpose
    /// WASM actors need BlobService for blob_upload, blob_download, blob_list, etc.
    /// Node implementations return Some(blob_service), mocks return None.
    ///
    /// ## Returns
    /// Some(BlobServiceTrait) if available, None otherwise
    async fn blob_service(&self) -> Option<Arc<dyn BlobServiceTrait>> {
        None
    }
}

/// Application errors
///
/// ## Purpose
/// Errors that can occur during application lifecycle (start, stop, health checks).
///
/// ## Design Notes
/// - Proto error codes are in `ApplicationErrorCode` (application.proto)
/// - Proto defines `ApplicationState::ApplicationStateFailed` for state tracking
/// - Error messages can be logged and reported via proto `Application` message
#[derive(Debug, Error)]
pub enum ApplicationError {
    /// Application startup failed
    #[error("Application startup failed: {0}")]
    StartupFailed(String),

    /// Application shutdown failed
    #[error("Application shutdown failed: {0}")]
    ShutdownFailed(String),

    /// Application not found
    #[error("Application not found: {0}")]
    NotFound(String),

    /// A dependency was not running at the moment the application was to start
    #[error("Application dependency failed: {0}")]
    DependencyFailed(String),

    /// Configuration error
    #[error("Application configuration error: {0}")]
    ConfigError(String),

    /// Shutdown timeout exceeded
    #[error("Application shutdown timeout exceeded ({0:?})")]
    ShutdownTimeout(prost_types::Duration),

    /// Actor spawn error
    #[error("Actor spawn failed for '{0}': {1}")]
    ActorSpawnFailed(String, String),

    /// Actor stop error
    #[error("Actor stop failed for '{0}': {1}")]
    ActorStopFailed(String, String),

    /// The application is in a state that does not allow the operation, e.g. a second start
    /// while the first is still in flight.
    #[error("Application '{application}' is in state {state:?}, expected {expected:?}")]
    InvalidState {
        /// Application name.
        application: String,
        /// State the application is in.
        state: ApplicationState,
        /// State the operation requires.
        expected: ApplicationState,
    },

    /// The application is `Failed` for a reason that makes starting it again unsafe; redeploy it.
    #[error("Application '{application}' failed ({cause}) and is not started again automatically")]
    NotRestartable {
        /// Application name.
        application: String,
        /// Why it is failed.
        cause: FailureCause,
    },

    /// The node is shutting down; no application starts.
    #[error("The node is shutting down; applications are not started")]
    ShuttingDown,

    /// The declared dependencies form a cycle. The path starts at the first application of the
    /// cycle and ends with the same application again.
    #[error("Application dependency cycle: {}", .0.join(" -> "))]
    DependencyCycle(Vec<String>),

    /// An application declares a dependency that is not registered for its tenant.
    #[error("Application '{application}' depends on '{dependency}', which is not registered")]
    MissingDependency {
        /// Application that declares the dependency.
        application: String,
        /// Dependency that is not registered.
        dependency: String,
    },

    /// The application did not finish starting in time
    #[error("Application start timeout exceeded ({0:?})")]
    StartTimeout(prost_types::Duration),

    /// A start covering several applications (the requested one and its dependencies) failed at
    /// `application`; the ones started before it were stopped again, last started first.
    #[error("Start of '{application}' failed ({cause}); rolled back: {rolled_back:?}; not rolled back (possibly still running): {rollback_failed:?}")]
    StartAborted {
        /// Application whose start failed.
        application: String,
        /// Why it failed.
        #[source]
        cause: Box<ApplicationError>,
        /// Applications started earlier in the same start and stopped again, in the order
        /// they were stopped.
        rolled_back: Vec<String>,
        /// Applications started earlier in the same start whose rollback stop failed, timed
        /// out, was refused because a dependent is running, or was not attempted because the
        /// rollback budget was used up. They may still be running.
        rollback_failed: Vec<String>,
    },

    /// A stop covering several applications (the requested one and its running dependents)
    /// failed at `application`; the ones in `stopped` are stopped, the rest were left alone.
    #[error("Stop of '{application}' failed ({cause}); stopped before it: {stopped:?}")]
    StopAborted {
        /// Application whose stop failed.
        application: String,
        /// Why it failed.
        #[source]
        cause: Box<ApplicationError>,
        /// Applications stopped before the failure, in the order they were stopped.
        stopped: Vec<String>,
    },

    /// Generic application error
    #[error("Application error: {0}")]
    Other(String),
}

impl ApplicationError {
    /// Return the proto error code for this error.
    pub fn code(&self) -> plexspaces_proto::application::v1::ApplicationErrorCode {
        use plexspaces_proto::application::v1::ApplicationErrorCode;
        match self {
            ApplicationError::StartupFailed(_) => {
                ApplicationErrorCode::ApplicationErrorStartupFailed
            }
            ApplicationError::ShutdownFailed(_) => {
                ApplicationErrorCode::ApplicationErrorShutdownFailed
            }
            ApplicationError::NotFound(_) => ApplicationErrorCode::ApplicationErrorNotFound,
            ApplicationError::DependencyFailed(_) => {
                ApplicationErrorCode::ApplicationErrorDependencyFailed
            }
            ApplicationError::ConfigError(_) => ApplicationErrorCode::ApplicationErrorConfigError,
            ApplicationError::ShutdownTimeout(_) => {
                ApplicationErrorCode::ApplicationErrorShutdownTimeout
            }
            ApplicationError::ActorSpawnFailed(_, _) => {
                ApplicationErrorCode::ApplicationErrorActorSpawnFailed
            }
            ApplicationError::ActorStopFailed(_, _) => {
                ApplicationErrorCode::ApplicationErrorActorStopFailed
            }
            ApplicationError::DependencyCycle(_) | ApplicationError::MissingDependency { .. } => {
                ApplicationErrorCode::ApplicationErrorDependencyFailed
            }
            ApplicationError::StartTimeout(_) => ApplicationErrorCode::ApplicationErrorStartupFailed,
            ApplicationError::StartAborted { cause, .. }
            | ApplicationError::StopAborted { cause, .. } => cause.code(),
            ApplicationError::NotRestartable { .. }
            | ApplicationError::ShuttingDown
            | ApplicationError::InvalidState { .. }
            | ApplicationError::Other(_) => {
                ApplicationErrorCode::ApplicationErrorOther
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockNode {
        id: String,
        addr: String,
    }

    #[async_trait]
    impl ApplicationNode for MockNode {
        fn id(&self) -> &str {
            &self.id
        }

        fn listen_addr(&self) -> &str {
            &self.addr
        }
    }

    struct TestApplication {
        name: String,
        version: String,
    }

    #[async_trait]
    impl Application for TestApplication {
        fn name(&self) -> &str {
            &self.name
        }

        fn version(&self) -> &str {
            &self.version
        }

        async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
            Ok(())
        }

        async fn stop(&mut self) -> Result<(), ApplicationError> {
            Ok(())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[tokio::test]
    async fn test_application_trait() {
        let node = Arc::new(MockNode {
            id: "test-node".to_string(),
            addr: "0.0.0.0:9000".to_string(),
        });

        let mut app = TestApplication {
            name: "test-app".to_string(),
            version: "0.1.0".to_string(),
        };

        assert_eq!(app.name(), "test-app");
        assert_eq!(app.version(), "0.1.0");

        app.start(node.clone()).await.unwrap();
        assert_eq!(app.health_check().await, HealthStatus::HealthStatusHealthy);
        app.stop().await.unwrap();
    }

    #[test]
    fn test_application_error_display() {
        let err = ApplicationError::StartupFailed("test error".to_string());
        assert_eq!(err.to_string(), "Application startup failed: test error");

        let duration = prost_types::Duration {
            seconds: 60,
            nanos: 0,
        };
        let err = ApplicationError::ShutdownTimeout(duration);
        assert!(err.to_string().contains("shutdown timeout exceeded"));
    }

    #[test]
    fn dependency_errors_name_the_applications_and_carry_the_proto_code() {
        use plexspaces_proto::application::v1::ApplicationErrorCode;

        let cycle = ApplicationError::DependencyCycle(vec!["a".into(), "b".into(), "a".into()]);
        assert_eq!(cycle.to_string(), "Application dependency cycle: a -> b -> a");
        assert_eq!(cycle.code(), ApplicationErrorCode::ApplicationErrorDependencyFailed);

        let missing = ApplicationError::MissingDependency {
            application: "web".into(),
            dependency: "db".into(),
        };
        assert_eq!(missing.to_string(), "Application 'web' depends on 'db', which is not registered");
        assert_eq!(missing.code(), ApplicationErrorCode::ApplicationErrorDependencyFailed);

        let timeout = ApplicationError::StartTimeout(prost_types::Duration { seconds: 60, nanos: 0 });
        assert_eq!(timeout.code(), ApplicationErrorCode::ApplicationErrorStartupFailed);
    }

    #[test]
    fn an_aborted_batch_names_the_failing_application_and_reports_the_code_of_its_cause() {
        use plexspaces_proto::application::v1::ApplicationErrorCode;

        let start = ApplicationError::StartAborted {
            application: "db".into(),
            cause: Box::new(ApplicationError::StartupFailed("disk full".into())),
            rolled_back: vec!["cache".into()],
            rollback_failed: vec![],
        };
        assert!(start.to_string().starts_with("Start of 'db' failed (Application startup failed: disk full)"));
        assert_eq!(start.code(), ApplicationErrorCode::ApplicationErrorStartupFailed);
        assert!(std::error::Error::source(&start).is_some());

        let stop = ApplicationError::StopAborted {
            application: "api".into(),
            cause: Box::new(ApplicationError::ShutdownFailed("stuck".into())),
            stopped: vec!["web".into()],
        };
        assert!(stop.to_string().contains("Stop of 'api' failed"));
        assert_eq!(stop.code(), ApplicationErrorCode::ApplicationErrorShutdownFailed);
    }
}
