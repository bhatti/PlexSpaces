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

//! Counts the requests the node's server is handling, so a shutdown can wait for them.
//!
//! The shutdown drain waits for in-flight requests and the readiness probe reports the queue
//! depth; both read the count of [`InFlightRequests`]. This layer is what feeds it.
//!
//! ## Design decisions
//! - **One layer on the final router.** gRPC services and HTTP routes are merged into one axum
//!   `Router` (see `grpc_server`), so a single outermost layer sees every request of the
//!   single-port server and nothing needs to be kept in step across two stacks. Rejected: a
//!   tonic interceptor plus an HTTP middleware (two places to forget).
//! - **A request is in flight while its handler runs, not while its response body is sent.**
//!   The guard lives in the future that produces the response. Long-lived streams therefore
//!   never hold the drain, with no list of methods to maintain: a server-streaming or
//!   bidirectional gRPC handler (`Health/Watch`, `StreamMessages`, `StreamConnectedNodes`,
//!   `DownloadBlob`, ...) returns its response stream as soon as it is set up, a WebSocket
//!   upgrade returns its `101` before the socket task starts, and none of the protos declares a
//!   client-streaming method. The cost is that a large unary response still being written when
//!   the drain ends is not waited for; its handler, which is what applications and storage back
//!   onto, has finished. Rejected: counting until the body ends plus an exclusion list of
//!   streaming methods (a body wrapper per request, and a new streaming method that is not
//!   listed would hold every shutdown for the full drain cap).
//! - **Requests that wait for the drain are not counted.** `SystemService.BeginShutdown` calls
//!   the health reporter's drain itself; counted, it would wait for itself until the timeout.
//!   `SystemService.Shutdown` does not wait (it starts the node's shutdown in the background and
//!   answers), so it is counted like any other request and its guard is gone before the drain
//!   stage matters.
//! - **Hot path.** Two atomic operations per request, no lock. The one boxed future per request
//!   comes from axum's `from_fn`, as for the authentication layer; the guard adds no allocation
//!   (it clones one `Arc`).

use axum::extract::{Request, State};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use plexspaces_actor::InFlightRequests;
use std::sync::Arc;

/// The method whose handler waits for the in-flight requests to drain; see the module docs.
const DRAINING_METHOD: &str = "/plexspaces.system.v1.SystemService/BeginShutdown";

/// Wraps every route of `app` so that `requests` counts the requests being handled.
pub(super) fn count_in_flight_requests(app: Router, requests: Arc<InFlightRequests>) -> Router {
    app.layer(from_fn_with_state(requests, count_request))
}

async fn count_request(
    State(requests): State<Arc<InFlightRequests>>,
    request: Request,
    next: Next,
) -> Response {
    // Dropped when this future completes or is cancelled, so a request that fails or whose
    // connection goes away is uncounted too.
    let _in_flight = (request.uri().path() != DRAINING_METHOD).then(|| requests.begin());
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standard_health_service::StandardHealthServiceImpl;
    use axum::body::Body;
    use axum::http::{header, Method, StatusCode};
    use axum::routing::{get, post};
    use http_body_util::BodyExt;
    use plexspaces_actor::PlexSpacesHealthReporter;
    use std::time::Duration;
    use tokio::sync::Notify;
    use tonic_health::pb::health_server::HealthServer;
    use tower::ServiceExt;

    const HANG_GUARD: Duration = Duration::from_secs(30);
    const GRPC_METHOD: &str = "/plexspaces.test.v1.TestService/Hold";
    const HTTP_ROUTE: &str = "/api/v1/hold";
    const BEGIN_SHUTDOWN: &str = "/plexspaces.system.v1.SystemService/BeginShutdown";

    /// Handlers that signal when they start and then wait until released.
    struct Held {
        started: Notify,
        release: Notify,
    }

    impl Held {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                started: Notify::new(),
                release: Notify::new(),
            })
        }

        /// A handler answering `status` once released.
        ///
        /// Ordering the tests rely on: `release.notify_waiters()` wakes only handlers already
        /// waiting. The handler signals `started` and reaches `release.notified().await` without
        /// yielding, and `#[tokio::test]` runs on the current-thread runtime, so the test task
        /// resumes after `started(..)` only once the handler is parked on `release`. A
        /// multi-thread runtime would let `notify_waiters` run before the handler waits and
        /// lose the wake-up.
        async fn handle(self: Arc<Self>, status: StatusCode) -> StatusCode {
            self.started.notify_one();
            self.release.notified().await;
            status
        }
    }

    /// An app whose gRPC-style and HTTP routes both hold their request until released.
    fn app_holding(held: &Arc<Held>, status: StatusCode) -> (Router, Arc<InFlightRequests>) {
        let requests = Arc::new(InFlightRequests::default());
        let (grpc, http, draining) = (held.clone(), held.clone(), held.clone());
        let app = Router::new()
            .route(GRPC_METHOD, post(move || grpc.clone().handle(status)))
            .route(HTTP_ROUTE, get(move || http.clone().handle(status)))
            .route(
                BEGIN_SHUTDOWN,
                post(move || draining.clone().handle(status)),
            );
        (count_in_flight_requests(app, requests.clone()), requests)
    }

    fn request(method: Method, path: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    }

    async fn started(held: &Held) {
        tokio::time::timeout(HANG_GUARD, held.started.notified())
            .await
            .expect("the handler did not start");
    }

    #[tokio::test]
    async fn a_grpc_and_an_http_request_are_both_counted_while_their_handlers_run() {
        let held = Held::new();
        let (app, requests) = app_holding(&held, StatusCode::OK);

        let grpc = tokio::spawn(app.clone().oneshot(request(Method::POST, GRPC_METHOD)));
        started(&held).await;
        assert_eq!(requests.count(), 1, "one gRPC request");
        let http = tokio::spawn(app.oneshot(request(Method::GET, HTTP_ROUTE)));
        started(&held).await;
        assert_eq!(requests.count(), 2, "plus one HTTP request");

        held.release.notify_waiters();
        assert_eq!(grpc.await.unwrap().unwrap().status(), StatusCode::OK);
        assert_eq!(http.await.unwrap().unwrap().status(), StatusCode::OK);
        assert_eq!(requests.count(), 0);
    }

    #[tokio::test]
    async fn a_failed_request_is_uncounted() {
        let held = Held::new();
        let (app, requests) = app_holding(&held, StatusCode::INTERNAL_SERVER_ERROR);

        let failing = tokio::spawn(app.oneshot(request(Method::GET, HTTP_ROUTE)));
        started(&held).await;
        assert_eq!(requests.count(), 1);

        held.release.notify_waiters();
        let response = failing.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(requests.count(), 0);
    }

    #[tokio::test]
    async fn a_cancelled_request_is_uncounted() {
        let held = Held::new();
        let (app, requests) = app_holding(&held, StatusCode::OK);

        let abandoned = tokio::spawn(app.oneshot(request(Method::POST, GRPC_METHOD)));
        started(&held).await;
        assert_eq!(requests.count(), 1);

        // What hyper does when the client disconnects: it drops the response future.
        abandoned.abort();
        assert!(abandoned.await.unwrap_err().is_cancelled());
        assert_eq!(requests.count(), 0);
    }

    #[tokio::test]
    async fn the_methods_that_drain_the_node_themselves_are_not_counted() {
        let held = Held::new();
        let (app, requests) = app_holding(&held, StatusCode::OK);

        let shutdown = tokio::spawn(app.oneshot(request(Method::POST, BEGIN_SHUTDOWN)));
        started(&held).await;
        assert_eq!(requests.count(), 0, "it would wait for itself");

        held.release.notify_waiters();
        shutdown.await.unwrap().unwrap();
    }

    /// The real `Health/Watch` through the real tonic router: its response is a stream that
    /// stays open, and the request must not stay counted.
    #[tokio::test]
    async fn an_open_health_watch_stream_is_not_in_flight() {
        let reporter = Arc::new(PlexSpacesHealthReporter::new().0);
        let grpc = tonic::service::Routes::new(HealthServer::new(StandardHealthServiceImpl::new(
            reporter.clone(),
        )))
        .into_axum_router();
        let requests = reporter.in_flight_requests();
        let app = count_in_flight_requests(grpc, requests.clone());

        let watch = Request::builder()
            .method(Method::POST)
            .uri("/grpc.health.v1.Health/Watch")
            .header(header::CONTENT_TYPE, "application/grpc")
            .header("te", "trailers")
            // One gRPC frame: not compressed, length 0 (an empty `HealthCheckRequest`).
            .body(Body::from(vec![0u8; 5]))
            .unwrap();
        let mut response = app.oneshot(watch).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // The first frame is the current status: the stream is up and stays open after it.
        let first = tokio::time::timeout(HANG_GUARD, response.body_mut().frame())
            .await
            .expect("the watch sent nothing")
            .expect("the watch ended")
            .unwrap();
        assert!(first.is_data());
        assert_eq!(requests.count(), 0, "a stream does not hold the drain");
        assert_eq!(reporter.get_state().await.in_flight_requests, 0);
    }
}
