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

//! Per-actor container of attached facets
//!
//! ## Purpose
//! [`FacetContainer`] owns the facets attached to one actor, keeps them ordered by priority
//! (higher first), drives their lifecycle hooks and runs message interception through them.
//!
//! ## Architecture Context
//! The actor holds a container behind a lock; `attach_with_tenant_context` injects the actor's
//! `_tenant_id` / `_namespace` into each facet's attach config so capability facets can scope
//! their backend calls.
//!
//! ## Metrics
//! Low-cardinality counters only (see the crate README):
//! `plexspaces_facet_attach_total`, `plexspaces_facet_detach_total`,
//! `plexspaces_facet_active_total` (gauge) and `plexspaces_facet_intercept_total`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::RwLock;
use tracing::instrument;

use crate::exit_reason::ExitReason;
use crate::facet::{BeforeInterceptOutcome, Facet, FacetError, FacetMetadata, InterceptResult};

/// Outcome of an attach or detach, used as a bounded metric label.
#[derive(Clone, Copy)]
enum LifecycleOutcome {
    Ok,
    AlreadyAttached,
    NotFound,
    Failed,
}

impl LifecycleOutcome {
    fn as_str(self) -> &'static str {
        match self {
            LifecycleOutcome::Ok => "ok",
            LifecycleOutcome::AlreadyAttached => "already_attached",
            LifecycleOutcome::NotFound => "not_found",
            LifecycleOutcome::Failed => "failed",
        }
    }
}

/// Interception phase and outcome, used as bounded metric labels.
#[derive(Clone, Copy)]
enum InterceptPhase {
    Before,
    After,
    Error,
}

impl InterceptPhase {
    fn as_str(self) -> &'static str {
        match self {
            InterceptPhase::Before => "before",
            InterceptPhase::After => "after",
            InterceptPhase::Error => "error",
        }
    }
}

fn record_intercept(phase: InterceptPhase, outcome: &'static str) {
    metrics::counter!(
        "plexspaces_facet_intercept_total",
        "phase" => phase.as_str(),
        "outcome" => outcome,
    )
    .increment(1);
}

/// Counts and logs a facet that returned an `InterceptResult` its stage cannot honour, and
/// returns it as an error so the mistake is visible instead of silently ignored.
fn misused_result(phase: InterceptPhase, facet_type: &str, method: &str) -> FacetError {
    record_intercept(phase, "error");
    tracing::warn!(
        facet_type,
        method,
        phase = phase.as_str(),
        "Facet returned an intercept result its stage cannot use"
    );
    FacetError::InterceptionFailed(format!(
        "facet {facet_type} returned an intercept result invalid for the {} stage",
        phase.as_str()
    ))
}

/// Container for facets attached to an actor
///
/// `facets` and `facet_types` are parallel vectors in priority order (highest first), so
/// lookups never need to lock a facet just to learn its type.
pub struct FacetContainer {
    facets: Vec<Arc<RwLock<Box<dyn Facet>>>>,
    facet_types: Vec<String>,
    metadata: HashMap<String, FacetMetadata>,
}

impl Default for FacetContainer {
    fn default() -> Self {
        Self::new()
    }
}

impl FacetContainer {
    /// Creates a new empty facet container
    pub fn new() -> Self {
        FacetContainer {
            facets: Vec::new(),
            facet_types: Vec::new(),
            metadata: HashMap::new(),
        }
    }

    /// Attach a facet (config and priority are extracted from facet)
    pub async fn attach(
        &mut self,
        facet: Box<dyn Facet>,
        actor_id: &str,
    ) -> Result<String, FacetError> {
        self.attach_with_tenant_context(facet, actor_id, None, None)
            .await
    }

    /// Attach a facet with tenant_id/namespace from API request
    /// This allows facets (like RegistryFacet) to use API-provided tenant_id/namespace
    pub async fn attach_with_tenant_context(
        &mut self,
        facet: Box<dyn Facet>,
        actor_id: &str,
        tenant_id: Option<String>,
        namespace: Option<String>,
    ) -> Result<String, FacetError> {
        let facet_type = facet.facet_type().to_string();
        let result = self
            .attach_inner(facet, &facet_type, actor_id, tenant_id, namespace)
            .await;
        let outcome = match &result {
            Ok(()) => LifecycleOutcome::Ok,
            Err(FacetError::AlreadyAttached(_)) => LifecycleOutcome::AlreadyAttached,
            Err(_) => LifecycleOutcome::Failed,
        };
        metrics::counter!(
            "plexspaces_facet_attach_total",
            "facet_type" => facet_type.clone(),
            "outcome" => outcome.as_str(),
        )
        .increment(1);
        if result.is_ok() {
            metrics::gauge!("plexspaces_facet_active_total", "facet_type" => facet_type.clone())
                .increment(1.0);
        }
        result.map(|()| facet_type)
    }

    async fn attach_inner(
        &mut self,
        mut facet: Box<dyn Facet>,
        facet_type: &str,
        actor_id: &str,
        tenant_id: Option<String>,
        namespace: Option<String>,
    ) -> Result<(), FacetError> {
        if self.metadata.contains_key(facet_type) {
            tracing::warn!(facet_type = %facet_type, "Facet already attached");
            return Err(FacetError::AlreadyAttached(facet_type.to_string()));
        }

        let mut config = facet.get_config();
        let priority = facet.get_priority();

        // Inject tenant_id/namespace into every facet's config so they can build
        // a properly-scoped RequestContext without hard-coding actor_id as tenant.
        if let Some(config_obj) = config.as_object_mut() {
            // The scope comes only from the actor: a value in the facet's own config (an
            // application spec) must not name another tenant.
            config_obj.remove("_tenant_id");
            config_obj.remove("_namespace");
            if let Some(tid) = tenant_id {
                config_obj.insert("_tenant_id".to_string(), Value::String(tid));
            }
            if let Some(ns) = namespace {
                config_obj.insert("_namespace".to_string(), Value::String(ns));
            }
        }

        facet.on_attach(actor_id, config.clone()).await?;

        // Insert after every facet with priority >= the new one (stable for equal priorities).
        let insert_pos = self
            .facet_types
            .iter()
            .position(|existing| self.metadata[existing].priority < priority)
            .unwrap_or(self.facets.len());
        self.facets
            .insert(insert_pos, Arc::new(RwLock::new(facet)));
        self.facet_types.insert(insert_pos, facet_type.to_string());
        self.metadata.insert(
            facet_type.to_string(),
            FacetMetadata {
                facet_type: facet_type.to_string(),
                priority,
                attached_at: std::time::Instant::now(),
                config,
            },
        );
        Ok(())
    }

    /// Detach a facet
    ///
    /// The facet and its metadata are removed together; `on_detach` then runs with the facet's
    /// write lock, waiting for any in-flight holder of the facet to release it.
    pub async fn detach(&mut self, facet_type: &str, actor_id: &str) -> Result<(), FacetError> {
        let Some(pos) = self.facet_types.iter().position(|t| t == facet_type) else {
            Self::record_detach("unknown", LifecycleOutcome::NotFound);
            tracing::warn!(facet_type = %facet_type, "Facet not found for detach");
            return Err(FacetError::NotFound(facet_type.to_string()));
        };

        self.facet_types.remove(pos);
        self.metadata.remove(facet_type);
        let facet = self.facets.remove(pos);
        metrics::gauge!("plexspaces_facet_active_total", "facet_type" => facet_type.to_string())
            .decrement(1.0);

        let result = facet.write().await.on_detach(actor_id).await;
        let outcome = if result.is_ok() {
            LifecycleOutcome::Ok
        } else {
            LifecycleOutcome::Failed
        };
        Self::record_detach(facet_type, outcome);
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(facet_type = %facet_type, actor_id = %actor_id, "Facet detached");
        }
        result
    }

    fn record_detach(facet_type: &str, outcome: LifecycleOutcome) {
        metrics::counter!(
            "plexspaces_facet_detach_total",
            "facet_type" => facet_type.to_string(),
            "outcome" => outcome.as_str(),
        )
        .increment(1);
    }

    /// Execute before interceptors
    ///
    /// ## Returns
    /// `BeforeInterceptOutcome` enum that clearly indicates what the caller should do:
    /// - `CallActor`: call the actor with the original args (nothing was copied)
    /// - `CallActorWithArgs(args)`: call the actor with args a facet replaced
    /// - `ShortCircuit(result)`: don't call the actor, return this result directly
    /// - `Reject { facet, rejection }`: don't call the actor; the named facet refused
    ///
    /// A facet returning `ReplaceResult` here is an `InterceptionFailed` error.
    #[instrument(level = "trace", name = "facet.intercept_before", skip_all, fields(method = %method))]
    pub async fn intercept_before(
        &self,
        method: &str,
        args: &[u8],
        headers: &HashMap<String, String>,
    ) -> Result<BeforeInterceptOutcome, FacetError> {
        if self.facets.is_empty() {
            return Ok(BeforeInterceptOutcome::CallActor);
        }
        // Borrow the caller's bytes until a facet replaces them.
        let mut current_args: Cow<'_, [u8]> = Cow::Borrowed(args);

        for facet in &self.facets {
            let facet = facet.read().await;
            let intercepted = facet.before_method(method, &current_args, headers).await;
            match intercepted {
                Err(e) => {
                    record_intercept(InterceptPhase::Before, "error");
                    return Err(e);
                }
                Ok(InterceptResult::Continue) => {}
                Ok(InterceptResult::ReplaceArgs(new_args)) => {
                    current_args = Cow::Owned(new_args);
                }
                Ok(InterceptResult::ShortCircuit(result)) => {
                    record_intercept(InterceptPhase::Before, "short_circuit");
                    if tracing::enabled!(tracing::Level::TRACE) {
                        tracing::trace!(facet_type = %facet.facet_type(), "Facet short-circuited message");
                    }
                    return Ok(BeforeInterceptOutcome::ShortCircuit(result));
                }
                Ok(InterceptResult::Reject(rejection)) => {
                    record_intercept(InterceptPhase::Before, "reject");
                    return Ok(BeforeInterceptOutcome::Reject {
                        facet: facet.facet_type().to_string(),
                        rejection,
                    });
                }
                Ok(InterceptResult::ReplaceResult(_)) => {
                    return Err(misused_result(InterceptPhase::Before, facet.facet_type(), method));
                }
            }
        }

        record_intercept(InterceptPhase::Before, "continue");
        Ok(match current_args {
            Cow::Borrowed(_) => BeforeInterceptOutcome::CallActor,
            Cow::Owned(args) => BeforeInterceptOutcome::CallActorWithArgs(args),
        })
    }

    /// Execute after interceptors (in reverse priority order)
    ///
    /// `result` is the serialized reply, or empty when no reply payload is available (see
    /// [`Facet::after_method`]). The returned bytes borrow `result` unless a facet replaced it,
    /// so the common path copies nothing.
    #[instrument(level = "trace", name = "facet.intercept_after", skip_all, fields(method = %method))]
    pub async fn intercept_after<'a>(
        &self,
        method: &str,
        args: &[u8],
        result: &'a [u8],
        headers: &HashMap<String, String>,
    ) -> Result<Cow<'a, [u8]>, FacetError> {
        let mut current_result: Cow<'a, [u8]> = Cow::Borrowed(result);
        if self.facets.is_empty() {
            return Ok(current_result);
        }

        for facet in self.facets.iter().rev() {
            let facet = facet.read().await;
            match facet
                .after_method(method, args, &current_result, headers)
                .await
            {
                Err(e) => {
                    record_intercept(InterceptPhase::After, "error");
                    return Err(e);
                }
                Ok(InterceptResult::ReplaceResult(new_result)) => {
                    current_result = Cow::Owned(new_result);
                }
                Ok(InterceptResult::Continue) => {}
                Ok(
                    InterceptResult::ReplaceArgs(_)
                    | InterceptResult::ShortCircuit(_)
                    | InterceptResult::Reject(_),
                ) => {
                    return Err(misused_result(InterceptPhase::After, facet.facet_type(), method));
                }
            }
        }

        record_intercept(InterceptPhase::After, "continue");
        Ok(current_result)
    }

    /// Tell every facet (in reverse priority order, like `intercept_after`) that the actor
    /// failed to process a method, so facets such as durability can record the failure.
    ///
    /// Every facet is notified even when an earlier one errors, and the errors are returned.
    /// The `ErrorHandling` a facet answers with is not acted on: the actor's own error is
    /// always propagated.
    #[instrument(level = "trace", name = "facet.intercept_error", skip_all, fields(method = %method))]
    pub async fn intercept_error(&self, method: &str, error: &str) -> Vec<FacetError> {
        let mut errors = Vec::new();
        for facet in self.facets.iter().rev() {
            let facet = facet.read().await;
            match facet.on_error(method, error).await {
                Ok(_) => record_intercept(InterceptPhase::Error, "continue"),
                Err(e) => {
                    record_intercept(InterceptPhase::Error, "error");
                    errors.push(e);
                }
            }
        }
        errors
    }

    /// Get the number of facets attached
    pub fn get_facet_count(&self) -> usize {
        self.facets.len()
    }

    /// List all attached facet types
    pub fn list_facets(&self) -> Vec<String> {
        self.metadata.keys().cloned().collect()
    }

    /// Get a facet by type
    ///
    /// ## Returns
    /// Arc to the facet if found, None otherwise. Never blocks on the facet's lock.
    pub fn get_facet(&self, facet_type: &str) -> Option<Arc<RwLock<Box<dyn Facet>>>> {
        self.facet_types
            .iter()
            .position(|t| t == facet_type)
            .map(|pos| self.facets[pos].clone())
    }

    /// Get all facets (in priority order, high priority first)
    pub fn get_all_facets(&self) -> &[Arc<RwLock<Box<dyn Facet>>>] {
        &self.facets
    }

    /// Get metadata for all facets (facet_type -> FacetMetadata)
    pub fn get_metadata(&self) -> &HashMap<String, FacetMetadata> {
        &self.metadata
    }

    /// Detach all facets (for actor termination)
    ///
    /// Detaches in reverse priority order (low priority first, reverse of attach) and
    /// continues past failures, returning every error encountered.
    pub async fn detach_all(&mut self, actor_id: &str) -> Vec<FacetError> {
        let mut errors = Vec::new();
        for facet_type in self.facet_types.clone().into_iter().rev() {
            if let Err(e) = self.detach(&facet_type, actor_id).await {
                errors.push(e);
            }
        }
        errors
    }

    /// Call on_exit() on all facets (in priority order, descending)
    ///
    /// Continues calling even if one fails; returns the errors encountered.
    pub async fn call_on_exit(
        &mut self,
        actor_id: &str,
        from: &str,
        reason: &ExitReason,
    ) -> Vec<FacetError> {
        let mut errors = Vec::new();
        for facet_arc in &self.facets {
            if let Err(e) = facet_arc.write().await.on_exit(actor_id, from, reason).await {
                errors.push(e);
            }
        }
        errors
    }

    /// Call on_down() on all facets (in priority order, descending)
    ///
    /// Continues calling even if one fails; returns the errors encountered.
    pub async fn call_on_down(
        &mut self,
        actor_id: &str,
        monitored_id: &str,
        reason: &ExitReason,
    ) -> Vec<FacetError> {
        let mut errors = Vec::new();
        for facet_arc in &self.facets {
            let mut facet = facet_arc.write().await;
            if let Err(e) = facet.on_down(actor_id, monitored_id, reason).await {
                errors.push(e);
            }
        }
        errors
    }

    /// Call on_init_complete() on all facets (in priority order, descending)
    ///
    /// Continues calling even if one fails; returns the errors encountered.
    pub async fn call_on_init_complete(&mut self, actor_id: &str) -> Vec<FacetError> {
        let mut errors = Vec::new();
        for facet_arc in &self.facets {
            if let Err(e) = facet_arc.write().await.on_init_complete(actor_id).await {
                errors.push(e);
            }
        }
        errors
    }

    /// Call on_terminate_start() on all facets (in priority order, descending)
    ///
    /// Continues calling even if one fails; returns the errors encountered.
    pub async fn call_on_terminate_start(
        &mut self,
        actor_id: &str,
        reason: &ExitReason,
    ) -> Vec<FacetError> {
        let mut errors = Vec::new();
        for facet_arc in &self.facets {
            if let Err(e) = facet_arc
                .write()
                .await
                .on_terminate_start(actor_id, reason)
                .await
            {
                errors.push(e);
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests;
