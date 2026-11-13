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

//! Registering and unregistering applications, and their object-registry entries.
//!
//! The registering tenant is the verified tenant of the request; the same name may be
//! registered once per tenant.

use super::state::{not_found, AppKey, ApplicationInstance, ApplicationManagerImpl};
use crate::{Application, ApplicationError, SpecApplication, WasmApplication};
use plexspaces_actor::object_registrations;
use plexspaces_common::{advertised_grpc_address, RequestContext, RequestContextExt};
use plexspaces_proto::v1::application::ApplicationState;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// What `register` works out about an application before it touches any shared state.
/// `pub(super)` with `prepare_registration`, so the manager's tests can drive a registration
/// that is refused.
pub(super) struct Prepared {
    key: AppKey,
    version: String,
    dependencies: Vec<String>,
    start_timeout: Duration,
    tracked_supervisor_count: u32,
    application_id: String,
    registration_ctx: RequestContext,
}

impl ApplicationManagerImpl {
    /// Register an application
    ///
    /// Records metrics and logs for observability.
    /// ## Purpose
    /// Add an application to the manager without starting it.
    ///
    /// ## Arguments
    /// * `ctx` - Request context; tenant comes from auth and namespace is normalized to the application ID
    /// * `app` - Application implementation
    ///
    /// ## Returns
    /// * `Ok(())` - Application registered successfully
    /// * `Err(ApplicationError)` - The tenant already has an application with the same name, the
    ///   tenant is empty, or the application's settings (start timeout) are invalid
    pub async fn register(
        &self,
        ctx: &RequestContext,
        app: Box<dyn Application>,
    ) -> Result<(), ApplicationError> {
        let prepared = self.prepare_registration(ctx, app.as_ref()).await?;
        self.register_in_object_registry(&prepared, app.name()).await?;
        self.insert_instance(prepared, app).await
    }

    /// Validates the application and works out its key and settings. Touches no shared state
    /// except to tell a WASM application its tenant and namespace.
    pub(super) async fn prepare_registration(
        &self,
        ctx: &RequestContext,
        app: &dyn Application,
    ) -> Result<Prepared, ApplicationError> {
        let name = app.name().to_string();
        let settings = app.settings();
        let start_timeout = Self::resolve_start_timeout(&name, settings.start_timeout)?;
        let dependencies = settings.dependencies.to_vec();
        // Decision: the application is its own namespace, whatever namespace the caller's context
        // names: the registry entry, the `ApplicationInfo` the manager reports and the entry
        // `unregister` removes all use the application name, and the dashboard lists an
        // application by that REGISTERED namespace. Pinned by the test
        // `every_writer_of_an_applications_namespace_uses_the_application_name`. Rejected
        // alternative: registering under the caller's namespace (two callers deploying the same
        // name from different namespaces would then address one application by two scopes).
        let registration_ctx = ctx.clone().with_namespace(name.clone());
        let tenant_id = registration_ctx.tenant_id().to_string();
        // Every application deploys under a tenant; its actors, journal and registrations are
        // scoped to it, so there is nothing to fall back to.
        if tenant_id.is_empty() {
            return Err(ApplicationError::ConfigError(format!(
                "application '{name}' cannot be registered without a tenant"
            )));
        }
        let key = Self::key(&registration_ctx, &name);
        // The duplicate check comes BEFORE the application is told its tenant: a registration
        // that fails leaves the instance exactly as the caller built it (unbound). Rejected:
        // binding first and documenting that a refused instance stays bound.
        if self.applications.read().await.contains_key(&key) {
            return Err(already_registered(&name));
        }

        let mut application_id = name.clone();
        if let Some(wasm_app) = app.as_any().downcast_ref::<WasmApplication>() {
            wasm_app.set_tenant_namespace(tenant_id, name.clone()).await?;
            application_id = wasm_app.application_id().to_string();
        } else if let Some(spec_app) = app.as_any().downcast_ref::<SpecApplication>() {
            // Stamps the verified tenant into a spec that names none and refuses a spec that
            // names another tenant (see `SpecApplication::bind_tenant`)
            spec_app.bind_tenant(&tenant_id)?;
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                application_id = %name,
                application_name = %name,
                application_type = if app.as_any().is::<WasmApplication>() {
                    "wasm"
                } else if app.as_any().is::<SpecApplication>() {
                    "native"
                } else {
                    "unknown"
                },
                "Registering application"
            );
        }
        Ok(Prepared {
            key,
            version: app.version().to_string(),
            dependencies,
            start_timeout,
            tracked_supervisor_count: Self::tracked_supervisor_count_for_app(app),
            application_id,
            registration_ctx,
        })
    }

    /// Records the application in the object registry when the node has one.
    ///
    /// Known gap: this runs before the final duplicate check under the table lock, so two
    /// racing registrations of one name both write the (identical) entry before one is refused.
    /// Tracked in PROJECT_TRACKER.md.
    async fn register_in_object_registry(
        &self,
        prepared: &Prepared,
        name: &str,
    ) -> Result<(), ApplicationError> {
        let Some(node_context) = self.node_context.read().await.clone() else {
            return Ok(());
        };
        let Some(service_locator) = node_context.service_locator() else {
            return Ok(());
        };
        let Some(object_registry) = service_locator.get_object_registry().await else {
            return Ok(());
        };
        // The address other nodes dial: the same one the node registry entry has.
        let Some(node_config) = service_locator.get_node_config().await else {
            return Err(ApplicationError::ConfigError(format!(
                "application '{name}' cannot be registered: the node config is not available"
            )));
        };
        object_registrations::register_application(
            &object_registry,
            &prepared.registration_ctx,
            name,
            &prepared.version,
            node_context.id(),
            &advertised_grpc_address(&node_config),
        )
        .await
        .map_err(|err| {
            ApplicationError::Other(format!(
                "Failed to register application '{name}' in object registry: {err}"
            ))
        })
    }

    /// Adds the instance to the table unless the name was taken in the meantime.
    async fn insert_instance(
        &self,
        prepared: Prepared,
        app: Box<dyn Application>,
    ) -> Result<(), ApplicationError> {
        let key = prepared.key;
        let mut apps = self.applications.write().await;
        if apps.contains_key(&key) {
            return Err(already_registered(&key.name));
        }
        if prepared.application_id != key.name {
            self.ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(AppKey::new(&key.tenant_id, &prepared.application_id), key.clone());
        }
        apps.insert(
            key.clone(),
            ApplicationInstance {
                app: Arc::new(tokio::sync::Mutex::new(app)),
                version: prepared.version,
                dependencies: prepared.dependencies,
                start_timeout: prepared.start_timeout,
                failure: None,
                application_id: prepared.application_id,
                sequence: self.next_sequence.fetch_add(1, Ordering::Relaxed),
                state: ApplicationState::ApplicationStateCreated,
                deployed_at: std::time::SystemTime::now(),
                started_at: None,
                stopped_at: None,
                metrics: None,
                tracked_actor_count: 0,
                tracked_supervisor_count: prepared.tracked_supervisor_count,
            },
        );
        drop(apps);

        self.metric_scopes.admit(&key.tenant_id, &key.name);
        self.admit_metrics_service_scope(&key).await;
        self.emit_tracked_counts(&key, 0, prepared.tracked_supervisor_count, 0);
        Ok(())
    }

    /// Unregister an application
    ///
    /// ## Purpose
    /// Remove an application from the manager. The application must be stopped first.
    /// For WASM applications, returns the module hash so the caller can evict the
    /// compiled module from cache (cleanup to avoid memory leaks).
    ///
    /// ## Arguments
    /// * `ctx` - Request context; only the applications of its tenant are reachable
    /// * `name` - Application name
    ///
    /// ## Returns
    /// * `Ok(Some(hash))` - WASM app unregistered; caller should evict module with this hash
    /// * `Ok(None)` - Non-WASM app unregistered
    /// * `Err(ApplicationError)` - The tenant has no such application, or it is still running
    ///
    /// Design decision: the state check and the removal from the table are one step under the
    /// table lock, before the object registry is touched. A start that claimed the application
    /// in between would otherwise leave it running with its registry entry gone. If the registry
    /// then fails, the instance is put back. Rejected alternative: checking, then unregistering
    /// from the registry, then removing (a start can claim the application in between).
    pub async fn unregister(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<Option<String>, ApplicationError> {
        let key = self.resolve_key(ctx, name).await;
        let instance = self.remove_unregisterable(&key).await?;
        let module_hash = instance.app.lock().await.module_hash_for_cleanup();

        if let Err(error) = self.unregister_from_object_registry(&key).await {
            self.restore_instance(&key, instance).await;
            return Err(error);
        }
        self.ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&AppKey::new(&key.tenant_id, &instance.application_id));
        self.retract_application_gauges(&key);
        instance.app.lock().await.cleanup_for_undeploy().await?;
        if tracing::enabled!(tracing::Level::INFO) {
            tracing::info!("Unregistered application: {}", key.name);
        }
        Ok(module_hash)
    }

    /// Removes the application from the table if its state allows it.
    async fn remove_unregisterable(&self, key: &AppKey) -> Result<ApplicationInstance, ApplicationError> {
        let mut apps = self.applications.write().await;
        let instance = apps.get(key).ok_or_else(|| not_found(&key.name))?;
        Self::ensure_unregisterable(&key.name, instance.state.clone())?;
        apps.remove(key).ok_or_else(|| not_found(&key.name))
    }

    /// Puts back an instance whose registry removal failed, unless the name was taken since.
    async fn restore_instance(&self, key: &AppKey, instance: ApplicationInstance) {
        let mut apps = self.applications.write().await;
        if apps.contains_key(key) {
            tracing::error!(
                application = %key.name,
                tenant_id = %key.tenant_id,
                "Could not restore an application whose registry removal failed: the name was registered again"
            );
            return;
        }
        apps.insert(key.clone(), instance);
    }

    /// Removes the application's object-registry entry when the node has a registry.
    async fn unregister_from_object_registry(&self, key: &AppKey) -> Result<(), ApplicationError> {
        let Some(node_context) = self.node_context.read().await.clone() else {
            return Ok(());
        };
        let Some(service_locator) = node_context.service_locator() else {
            return Ok(());
        };
        let Some(object_registry) = service_locator.get_object_registry().await else {
            return Ok(());
        };
        // tenant-source: the registered key's tenant; the application is its own namespace.
        let ctx = RequestContext::new_without_auth(key.tenant_id.clone(), key.name.clone());
        object_registrations::unregister_application(&object_registry, &ctx, &key.name, node_context.id())
            .await
            .map_err(|err| {
                ApplicationError::Other(format!(
                    "Failed to unregister application '{}' from object registry: {}",
                    key.name, err
                ))
            })
    }

    /// Only an application that is not running and not in the middle of a start or stop may be
    /// removed.
    fn ensure_unregisterable(name: &str, state: ApplicationState) -> Result<(), ApplicationError> {
        match state {
            ApplicationState::ApplicationStateRunning
            | ApplicationState::ApplicationStateStarting
            | ApplicationState::ApplicationStateStopping => Err(ApplicationError::Other(format!(
                "Cannot unregister application '{}' in state {:?}. Stop it first.",
                name, state
            ))),
            _ => Ok(()),
        }
    }
}

fn already_registered(name: &str) -> ApplicationError {
    ApplicationError::Other(format!("Application '{}' already registered", name))
}
