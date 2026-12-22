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

//! # Standard gRPC Health Service Implementation
//!
//! Implements the standard `grpc.health.v1.Health` service that integrates with
//! PlexSpacesHealthReporter to provide service-specific health status.
//!
//! This service implements the standard gRPC Health Checking Protocol:
//! - <https://grpc.io/docs/guides/health-checking/>
//! - Supports service-specific health checks (e.g., "plexspaces.actor.v1.ActorService")
//! - Integrates with PlexSpacesHealthReporter for status tracking
//! - Rejects requests during shutdown
//!
//! ## Design decisions
//! - **The Kubernetes probe names are service names.** `Check` and `Watch` understand
//!   `liveness` (alive and not shutting down, no dependency view), `readiness` (alive and
//!   ready through the cached dependency view: the same rule as the overall status) and
//!   `startup` (startup complete); the empty name is the overall status (alive and ready).
//!   All three are `NOT_SERVING` once shutdown began. Any other unknown name stays `UNKNOWN`
//!   (`NOT_FOUND` is deferred). The manifests and compose files probe with
//!   `grpc_health_probe -service=startup|liveness|readiness`, so a restart-worthy failure
//!   (liveness) can differ from "take me out of rotation" (readiness). The mapping lives once
//!   in `HealthSnapshot::status_of`; `Check` reads it through
//!   `PlexSpacesHealthReporter::serving_status_of`, `Watch` through the status channel.
//!   Rejected: answering every probe name with the overall status (a dependency outage would
//!   then fail the liveness probe and restart a healthy node).
//! - **`Watch` is pushed, not polled.** Each stream follows the reporter's status channel
//!   (`PlexSpacesHealthReporter::subscribe`), so an idle watcher costs nothing and a change
//!   reaches it as soon as a lifecycle event or the node's background evaluator publishes it.
//!   Rejected: a per-watcher poll (cost grew with watchers and every poll re-ran the rule).
//! - **`Watch` counts no probe.** It only reads published statuses; `Check` of the empty name
//!   counts one liveness and one readiness probe (`source="probe"`), of `liveness` or
//!   `readiness` one of that kind, of `startup` or a service name none, and the evaluator
//!   counts its own runs (`source="background"`).
//! - **A shutdown ends the stream.** The last message is `NOT_SERVING` (for any service name),
//!   then the stream closes cleanly, so clients re-resolve instead of waiting on a dead node.
//! - **A stalled watcher is dropped.** A send that the client does not read within
//!   `WATCH_SEND_TIMEOUT` ends the stream and frees its slot.
//! - **One task per watcher.** Rejected: a `futures::stream::unfold` stream without a task per
//!   watcher, which needs the same slot accounting moved into the stream's drop.

use plexspaces_actor::{HealthSnapshot, PlexSpacesHealthReporter};
use plexspaces_proto::system::v1::ServingStatus;
use std::sync::Arc;
use tonic::{Request, Response, Status};
use tonic_health::pb::health_check_response::ServingStatus as HealthServingStatus;
use tonic_health::pb::health_server::Health;
use tonic_health::pb::HealthCheckRequest;
use tonic_health::pb::HealthCheckResponse;

/// Standard gRPC Health Service implementation
pub struct StandardHealthServiceImpl {
    /// Health reporter for status tracking
    health_reporter: Arc<PlexSpacesHealthReporter>,
    /// One permit per open `Watch` stream, so watchers cannot exhaust the node.
    watchers: Arc<tokio::sync::Semaphore>,
    /// Open `Watch` streams per tenant, so one tenant cannot hold every permit.
    per_tenant: Arc<TenantWatchers>,
}

/// Most `Watch` streams open at once. `Check` is unauthenticated for probes; `Watch` holds a
/// task per caller, so it requires authentication (see `node::grpc_auth`) and is capped.
pub const MAX_HEALTH_WATCHERS: usize = 64;

/// Most `Watch` streams one tenant may hold at once. A fraction of [`MAX_HEALTH_WATCHERS`], so
/// several tenants always keep room to watch.
pub const MAX_HEALTH_WATCHERS_PER_TENANT: usize = 8;

/// How long a `Watch` stream waits for its client to read one status before it is dropped. Each
/// stream buffers a few statuses; a client that stops reading would otherwise hold its slot (and
/// a task) forever.
const WATCH_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Open `Watch` streams per tenant. Bounded by the global permit count, since an entry exists
/// only while a stream holds a permit.
struct TenantWatchers {
    limit: usize,
    open: std::sync::Mutex<std::collections::HashMap<String, usize>>,
}

/// One open `Watch` stream's claim on the global and per-tenant caps.
struct WatchSlot {
    tenants: Arc<TenantWatchers>,
    tenant: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for WatchSlot {
    fn drop(&mut self) {
        // Runs before `_permit` is released, so a freed global slot never shows a stale tenant count.
        let mut open = self.tenants.open.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = open.get_mut(&self.tenant) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.tenant);
            }
        }
    }
}

impl StandardHealthServiceImpl {
    /// Create new standard health service
    pub fn new(health_reporter: Arc<PlexSpacesHealthReporter>) -> Self {
        Self::with_watcher_limits(
            health_reporter,
            MAX_HEALTH_WATCHERS,
            MAX_HEALTH_WATCHERS_PER_TENANT,
        )
    }

    /// Create a health service that allows at most `limit` open `Watch` streams.
    pub fn with_watcher_limit(
        health_reporter: Arc<PlexSpacesHealthReporter>,
        limit: usize,
    ) -> Self {
        Self::with_watcher_limits(health_reporter, limit, MAX_HEALTH_WATCHERS_PER_TENANT)
    }

    /// Create a health service that allows at most `limit` open `Watch` streams, of which one
    /// tenant may hold at most `per_tenant`.
    pub fn with_watcher_limits(
        health_reporter: Arc<PlexSpacesHealthReporter>,
        limit: usize,
        per_tenant: usize,
    ) -> Self {
        Self {
            health_reporter,
            watchers: Arc::new(tokio::sync::Semaphore::new(limit)),
            per_tenant: Arc::new(TenantWatchers {
                limit: per_tenant,
                open: std::sync::Mutex::new(std::collections::HashMap::new()),
            }),
        }
    }

    /// Claims a stream slot for `tenant`, or `RESOURCE_EXHAUSTED` when the node or the tenant
    /// is at its cap.
    fn claim_slot(&self, tenant: String) -> Result<WatchSlot, Status> {
        let permit = self
            .watchers
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("too many open health watchers"))?;
        {
            let mut open = self
                .per_tenant
                .open
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let count = open.entry(tenant.clone()).or_insert(0);
            if *count >= self.per_tenant.limit {
                if *count == 0 {
                    open.remove(&tenant);
                }
                return Err(Status::resource_exhausted(
                    "too many open health watchers for this tenant",
                ));
            }
            *count += 1;
        }
        Ok(WatchSlot {
            tenants: self.per_tenant.clone(),
            tenant,
            _permit: permit,
        })
    }

    /// Sends `status`; false when the watcher is gone or did not read within
    /// [`WATCH_SEND_TIMEOUT`] (a stalled watcher is dropped rather than kept holding its slot).
    async fn send_status(
        tx: &tokio::sync::mpsc::Sender<Result<HealthCheckResponse, Status>>,
        status: i32,
    ) -> bool {
        matches!(
            tokio::time::timeout(
                WATCH_SEND_TIMEOUT,
                tx.send(Ok(HealthCheckResponse { status })),
            )
            .await,
            Ok(Ok(()))
        )
    }

    /// Convert PlexSpaces ServingStatus to tonic-health ServingStatus
    fn convert_status(status: ServingStatus) -> HealthServingStatus {
        match status {
            ServingStatus::ServingStatusServing => HealthServingStatus::Serving,
            ServingStatus::ServingStatusNotServing => HealthServingStatus::NotServing,
            ServingStatus::ServingStatusUnknown => HealthServingStatus::Unknown,
            _ => HealthServingStatus::Unknown,
        }
    }
}

#[tonic::async_trait]
impl Health for StandardHealthServiceImpl {
    async fn check(
        &self,
        request: Request<HealthCheckRequest>,
    ) -> Result<Response<HealthCheckResponse>, Status> {
        let req = request.into_inner();

        // Health checks keep working during shutdown and answer NOT_SERVING. An external
        // probe: the reporter counts it in the probe counters.
        let status = self.health_reporter.serving_status_of(&req.service).await;

        Ok(Response::new(HealthCheckResponse {
            status: Self::convert_status(status) as i32,
        }))
    }

    type WatchStream = tokio_stream::wrappers::ReceiverStream<Result<HealthCheckResponse, Status>>;

    async fn watch(
        &self,
        request: Request<HealthCheckRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        // The tenant is read from the context built under the auth layer's marker; a request
        // that skipped the layer, or has no tenant, shares one entry with the other such watchers.
        let tenant = plexspaces_common::AuthLayerApplied::of(request.extensions())
            .and_then(|marker| {
                plexspaces_actor::request_context_from_grpc_metadata(
                    request.metadata(),
                    &std::collections::HashMap::new(),
                    marker.auth_enabled(),
                )
                .ok()
            })
            .map(|ctx| plexspaces_common::RequestContextExt::tenant_id(&ctx).to_string())
            .unwrap_or_default();
        let service_name = request.into_inner().service;

        let slot = self.claim_slot(tenant)?;

        let (tx, rx) = tokio::sync::mpsc::channel(8);

        // The receiver (not the reporter) moves into the task, so the stream also ends when
        // the reporter, and with it the sender, is dropped.
        let snapshots = self.health_reporter.subscribe();
        tokio::spawn(Self::follow(snapshots, tx, service_name, slot));

        Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
            rx,
        )))
    }
}

impl StandardHealthServiceImpl {
    /// Sends the status of `service_name` to the watcher: the current one first, then each
    /// change, until the watcher goes away, stalls, or the node shuts down. Holds `_slot` for
    /// its whole life, which releases the watcher slot when the stream ends.
    async fn follow(
        mut snapshots: tokio::sync::watch::Receiver<HealthSnapshot>,
        tx: tokio::sync::mpsc::Sender<Result<HealthCheckResponse, Status>>,
        service_name: String,
        _slot: WatchSlot,
    ) {
        let mut last_sent = None;
        loop {
            let snapshot = snapshots.borrow_and_update().clone();
            let status = if snapshot.shutting_down {
                // Whatever the service name: the node is going away.
                ServingStatus::ServingStatusNotServing
            } else {
                snapshot.status_of(&service_name)
            };
            let health_status = Self::convert_status(status) as i32;

            // Only changes are sent; the first iteration sends the current status.
            if last_sent != Some(health_status) {
                last_sent = Some(health_status);
                if !Self::send_status(&tx, health_status).await {
                    return;
                }
            }
            // NOT_SERVING was the last word: end the stream cleanly.
            if snapshot.shutting_down {
                return;
            }

            tokio::select! {
                changed = snapshots.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = tx.closed() => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_test_utils::wait::HANG_GUARD;
    use std::time::Duration;
    use tokio_stream::StreamExt;

    fn service(limit: usize) -> StandardHealthServiceImpl {
        StandardHealthServiceImpl::with_watcher_limit(
            Arc::new(PlexSpacesHealthReporter::new().0),
            limit,
        )
    }

    fn watch_request() -> Request<HealthCheckRequest> {
        Request::new(HealthCheckRequest {
            service: String::new(),
        })
    }

    #[tokio::test]
    async fn watchers_beyond_the_limit_are_refused_and_slots_are_released_on_close() {
        let service = service(1);
        let mut first = service.watch(watch_request()).await.unwrap().into_inner();
        let second = service.watch(watch_request()).await;
        assert_eq!(second.unwrap_err().code(), tonic::Code::ResourceExhausted);

        assert!(
            first.next().await.is_some(),
            "the current status is sent first"
        );
        drop(first);
        // The slot returns once the watcher task notices the closed stream.
        let permit = service.watchers.clone().acquire_owned().await.unwrap();
        drop(permit);
        assert!(service.watch(watch_request()).await.is_ok());
    }

    fn tenant_watch(tenant: &str) -> Request<HealthCheckRequest> {
        let mut request = watch_request();
        request
            .metadata_mut()
            .insert("x-tenant-id", tenant.parse().unwrap());
        request
            .extensions_mut()
            .insert(plexspaces_common::AuthLayerApplied::new(true));
        request
    }

    #[tokio::test]
    async fn a_tenant_header_without_the_auth_marker_is_not_a_tenant() {
        let service = StandardHealthServiceImpl::with_watcher_limits(
            Arc::new(PlexSpacesHealthReporter::new().0),
            8,
            2,
        );
        let forged = |tenant: &str| {
            let mut request = watch_request();
            request
                .metadata_mut()
                .insert("x-tenant-id", tenant.parse().unwrap());
            request
        };

        let _first = service.watch(forged("a")).await.unwrap().into_inner();
        let _second = service.watch(forged("b")).await.unwrap().into_inner();
        let denied = service.watch(forged("c")).await.unwrap_err();

        assert_eq!(denied.code(), tonic::Code::ResourceExhausted);
        assert!(denied.message().contains("tenant"), "{}", denied.message());
    }

    #[tokio::test]
    async fn one_tenant_cannot_take_the_slots_of_the_others() {
        let service = StandardHealthServiceImpl::with_watcher_limits(
            Arc::new(PlexSpacesHealthReporter::new().0),
            4,
            2,
        );
        let a1 = service.watch(tenant_watch("a")).await.unwrap().into_inner();
        let _a2 = service.watch(tenant_watch("a")).await.unwrap().into_inner();
        let denied = service.watch(tenant_watch("a")).await.unwrap_err();
        assert_eq!(denied.code(), tonic::Code::ResourceExhausted);
        assert!(denied.message().contains("tenant"), "{}", denied.message());

        // Tenant b still has its two of the four slots, then the node itself is full.
        let _b1 = service.watch(tenant_watch("b")).await.unwrap().into_inner();
        let _b2 = service.watch(tenant_watch("b")).await.unwrap().into_inner();
        let full = service.watch(tenant_watch("c")).await.unwrap_err();
        assert_eq!(full.message(), "too many open health watchers");

        // Closing a stream frees both the node slot and the tenant's count.
        drop(a1);
        let permit = service.watchers.clone().acquire_owned().await.unwrap();
        drop(permit);
        assert!(service.watch(tenant_watch("a")).await.is_ok());
    }

    const PROBE_COUNTERS: [&str; 2] = [
        "plexspaces_node_liveness_checks_total",
        "plexspaces_node_readiness_checks_total",
    ];

    #[tokio::test]
    async fn check_reports_the_overall_status_of_the_node() {
        let (reporter, _service) = PlexSpacesHealthReporter::new();
        let reporter = Arc::new(reporter);
        let service = StandardHealthServiceImpl::new(reporter.clone());
        let overall = || HealthCheckRequest {
            service: String::new(),
        };

        let before = service.check(Request::new(overall())).await.unwrap();
        assert_eq!(
            before.get_ref().status,
            HealthServingStatus::NotServing as i32
        );

        reporter.mark_startup_complete(None).await;
        let after = service.check(Request::new(overall())).await.unwrap();
        assert_eq!(after.get_ref().status, HealthServingStatus::Serving as i32);
    }

    fn counted(totals: &plexspaces_actor::test_metrics::CounterTotals, source: &str) -> [u64; 2] {
        PROBE_COUNTERS.map(|counter| {
            plexspaces_actor::test_metrics::counter_sum(totals, counter, "source", source)
        })
    }

    #[test]
    fn check_counts_one_probe_and_watch_counts_nothing() {
        let (reporter, _service) = PlexSpacesHealthReporter::new();
        let service = StandardHealthServiceImpl::new(Arc::new(reporter));

        let checked = plexspaces_actor::test_metrics::counter_totals_async(async {
            service
                .check(Request::new(HealthCheckRequest {
                    service: String::new(),
                }))
                .await
                .unwrap();
        });
        assert_eq!(
            counted(&checked, "probe"),
            [1, 1],
            "Check counts one liveness and one readiness probe"
        );
        assert_eq!(counted(&checked, "background"), [0, 0]);

        let watched = plexspaces_actor::test_metrics::counter_totals_async(async {
            let mut stream = service.watch(watch_request()).await.unwrap().into_inner();
            assert!(
                stream.next().await.is_some(),
                "the current status is sent first"
            );
            service.health_reporter.mark_startup_complete(None).await;
            assert!(stream.next().await.is_some(), "the change is pushed");
        });
        assert_eq!(
            counted(&watched, "probe"),
            [0, 0],
            "Watch must not count probes"
        );
        assert_eq!(counted(&watched, "background"), [0, 0]);
    }

    /// Signals when the evaluator runs it, so a test waits for the run instead of yielding.
    struct SignalChecker(tokio::sync::Semaphore);

    #[async_trait::async_trait]
    impl plexspaces_actor::HealthChecker for SignalChecker {
        fn name(&self) -> &str {
            "signal"
        }

        fn is_critical(&self) -> bool {
            true
        }

        async fn check(
            &self,
            _ctx: &plexspaces_actor::HealthCheckContext,
        ) -> plexspaces_actor::HealthCheckResult {
            self.0.add_permits(1);
            Ok(())
        }
    }

    #[test]
    fn the_evaluator_counts_one_background_run_and_no_probe() {
        let (reporter, _service) = PlexSpacesHealthReporter::new();

        let evaluated = plexspaces_actor::test_metrics::counter_totals_async(async {
            let checker = Arc::new(SignalChecker(tokio::sync::Semaphore::new(0)));
            reporter.register_readiness_checker(checker.clone()).await;
            // The run is counted when it starts; the evaluator then waits for its next
            // interval, so the first checker call marks the end of the first run's counting.
            tokio::select! {
                _ = reporter.run_evaluator() => {}
                _ = checker.0.acquire() => {}
            }
        });
        assert_eq!(counted(&evaluated, "background"), [1, 1]);
        assert_eq!(counted(&evaluated, "probe"), [0, 0]);
    }

    /// The next status of `stream`: `None` once the stream has ended.
    async fn next_status(
        stream: &mut <StandardHealthServiceImpl as Health>::WatchStream,
    ) -> Option<i32> {
        tokio::time::timeout(HANG_GUARD, stream.next())
            .await
            .expect("the watch stream sent nothing")
            .map(|response| response.unwrap().status)
    }

    const SERVING: i32 = HealthServingStatus::Serving as i32;
    const NOT_SERVING: i32 = HealthServingStatus::NotServing as i32;
    const UNKNOWN: i32 = HealthServingStatus::Unknown as i32;

    fn service_with_reporter() -> (StandardHealthServiceImpl, Arc<PlexSpacesHealthReporter>) {
        let reporter = Arc::new(PlexSpacesHealthReporter::new().0);
        (StandardHealthServiceImpl::new(reporter.clone()), reporter)
    }

    fn service_watch(name: &str) -> Request<HealthCheckRequest> {
        Request::new(HealthCheckRequest {
            service: name.to_string(),
        })
    }

    #[tokio::test]
    async fn watch_sends_the_current_status_first_and_pushes_a_change_without_polling() {
        let (service, reporter) = service_with_reporter();
        let mut stream = service.watch(watch_request()).await.unwrap().into_inner();
        assert_eq!(next_status(&mut stream).await, Some(NOT_SERVING));

        reporter.mark_startup_complete(None).await;
        assert_eq!(next_status(&mut stream).await, Some(SERVING));
    }

    #[tokio::test]
    async fn watch_does_not_resend_a_status_that_did_not_change() {
        let (service, reporter) = service_with_reporter();
        let mut stream = service.watch(watch_request()).await.unwrap().into_inner();
        assert_eq!(next_status(&mut stream).await, Some(NOT_SERVING));

        // Changes the snapshot but not the overall status.
        reporter
            .set_service_status("other", ServingStatus::ServingStatusServing)
            .await;
        reporter.mark_startup_complete(None).await;
        assert_eq!(
            next_status(&mut stream).await,
            Some(SERVING),
            "the unchanged NOT_SERVING must not be sent again"
        );
    }

    #[tokio::test]
    async fn a_service_watcher_ignores_changes_of_the_overall_status() {
        let (service, reporter) = service_with_reporter();
        let mut stream = service
            .watch(service_watch("svc"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            next_status(&mut stream).await,
            Some(UNKNOWN),
            "unknown names stay UNKNOWN"
        );

        reporter.mark_startup_complete(None).await;
        reporter
            .set_service_status("svc", ServingStatus::ServingStatusNotServing)
            .await;
        assert_eq!(
            next_status(&mut stream).await,
            Some(NOT_SERVING),
            "the overall change sent nothing; the first message is the service's own"
        );
    }

    async fn check_status(service: &StandardHealthServiceImpl, name: &str) -> i32 {
        service
            .check(service_watch(name))
            .await
            .unwrap()
            .get_ref()
            .status
    }

    /// The statuses of `["", "liveness", "readiness", "startup"]`, in that order.
    async fn probe_statuses(service: &StandardHealthServiceImpl) -> [i32; 4] {
        [
            check_status(service, "").await,
            check_status(service, "liveness").await,
            check_status(service, "readiness").await,
            check_status(service, "startup").await,
        ]
    }

    #[tokio::test]
    async fn check_understands_the_probe_names_through_startup_and_shutdown() {
        let (service, reporter) = service_with_reporter();
        assert_eq!(
            probe_statuses(&service).await,
            [NOT_SERVING, SERVING, NOT_SERVING, NOT_SERVING],
            "alive, not ready, not started"
        );
        assert_eq!(check_status(&service, "no.such.Service").await, UNKNOWN);

        reporter.mark_startup_complete(None).await;
        assert_eq!(probe_statuses(&service).await, [SERVING; 4]);

        reporter.begin_shutdown(Some(Duration::ZERO)).await;
        assert_eq!(probe_statuses(&service).await, [NOT_SERVING; 4]);
    }

    #[tokio::test]
    async fn watch_follows_each_probe_name_and_ends_at_shutdown() {
        let (service, reporter) = service_with_reporter();
        let mut liveness = service
            .watch(service_watch("liveness"))
            .await
            .unwrap()
            .into_inner();
        let mut readiness = service
            .watch(service_watch("readiness"))
            .await
            .unwrap()
            .into_inner();
        let mut startup = service
            .watch(service_watch("startup"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(next_status(&mut liveness).await, Some(SERVING));
        assert_eq!(next_status(&mut readiness).await, Some(NOT_SERVING));
        assert_eq!(next_status(&mut startup).await, Some(NOT_SERVING));

        reporter.mark_startup_complete(None).await;
        assert_eq!(next_status(&mut readiness).await, Some(SERVING));
        assert_eq!(next_status(&mut startup).await, Some(SERVING));

        reporter.begin_shutdown(Some(Duration::ZERO)).await;
        for stream in [&mut liveness, &mut readiness, &mut startup] {
            assert_eq!(next_status(stream).await, Some(NOT_SERVING));
            assert_eq!(next_status(stream).await, None);
        }
    }

    #[test]
    fn check_counts_the_probe_a_name_stands_for() {
        let (service, _reporter) = service_with_reporter();
        let count = |name: &'static str| {
            let service = &service;
            let totals = plexspaces_actor::test_metrics::counter_totals_async(async move {
                check_status(service, name).await;
            });
            counted(&totals, "probe")
        };
        assert_eq!(count("liveness"), [1, 0]);
        assert_eq!(count("readiness"), [0, 1]);
        assert_eq!(count("startup"), [0, 0]);
    }

    #[tokio::test]
    async fn watch_ends_the_stream_after_not_serving_on_shutdown_and_frees_its_slot() {
        let reporter = Arc::new(PlexSpacesHealthReporter::new().0);
        let service = StandardHealthServiceImpl::with_watcher_limits(reporter.clone(), 1, 1);
        reporter.mark_startup_complete(None).await;
        let mut stream = service.watch(tenant_watch("a")).await.unwrap().into_inner();
        assert_eq!(next_status(&mut stream).await, Some(SERVING));

        reporter.begin_shutdown(Some(Duration::ZERO)).await;
        assert_eq!(next_status(&mut stream).await, Some(NOT_SERVING));
        assert_eq!(
            next_status(&mut stream).await,
            None,
            "the stream ends after NOT_SERVING"
        );

        // The slot returns once the task has ended.
        drop(service.watchers.clone().acquire_owned().await.unwrap());
        assert!(service.per_tenant.open.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn watch_of_a_node_already_shutting_down_sends_not_serving_and_ends() {
        let (service, reporter) = service_with_reporter();
        reporter.begin_shutdown(Some(Duration::ZERO)).await;
        let mut stream = service
            .watch(service_watch("svc"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(next_status(&mut stream).await, Some(NOT_SERVING));
        assert_eq!(next_status(&mut stream).await, None);
    }

    #[tokio::test]
    async fn watch_ends_when_the_reporter_is_dropped() {
        let (service, reporter) = service_with_reporter();
        let mut stream = service.watch(watch_request()).await.unwrap().into_inner();
        assert_eq!(next_status(&mut stream).await, Some(NOT_SERVING));

        drop(service);
        drop(reporter);
        assert_eq!(next_status(&mut stream).await, None);
    }

    /// A watcher whose buffer is full and never drained is dropped once the send times out, and
    /// its slot returns.
    #[tokio::test(start_paused = true)]
    async fn a_watcher_that_never_reads_is_dropped_after_the_send_timeout() {
        let (service, reporter) = service_with_reporter();
        let slot = service.claim_slot("a".to_string()).unwrap();
        assert_eq!(
            service.watchers.available_permits(),
            MAX_HEALTH_WATCHERS - 1
        );

        // A buffer that is already full, so the first status cannot be sent.
        let (tx, _unread) = tokio::sync::mpsc::channel(1);
        tx.send(Ok(HealthCheckResponse { status: UNKNOWN }))
            .await
            .unwrap();
        let started = tokio::time::Instant::now();

        let follow =
            StandardHealthServiceImpl::follow(reporter.subscribe(), tx, String::new(), slot);
        tokio::time::timeout(2 * WATCH_SEND_TIMEOUT, follow)
            .await
            .expect("the stalled watcher was never dropped");

        assert_eq!(started.elapsed(), WATCH_SEND_TIMEOUT);
        assert_eq!(service.watchers.available_permits(), MAX_HEALTH_WATCHERS);
        assert!(service.per_tenant.open.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_refused_watcher_leaves_no_trace() {
        let service = StandardHealthServiceImpl::with_watcher_limits(
            Arc::new(PlexSpacesHealthReporter::new().0),
            1,
            1,
        );
        let _held = service.watch(tenant_watch("a")).await.unwrap().into_inner();
        for tenant in ["a", "b", "c"] {
            let refused = service
                .watch(tenant_watch(tenant))
                .await
                .err()
                .expect("refused");
            assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        }
        let open = service.per_tenant.open.lock().unwrap();
        assert_eq!(open.len(), 1, "only the holder is tracked: {open:?}");
    }
}
