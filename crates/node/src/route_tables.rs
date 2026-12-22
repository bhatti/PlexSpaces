// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Cross-checks of the route tables (`plexspaces_common::RouteDecl`) of the crates that register
//! HTTP routes against their live routers and the gateway's default deny.
//!
//! Each crate tests its own table against its own source (`dashboard`, `blob`,
//! `grpc-middleware`). This module holds what needs the node: the live routers, the gateway
//! middleware and the whole source tree.
//!
//! Decision: the guarantee is the live-router test (a `Public` row answers without a token, any
//! other row answers 401); the source scans only keep the tables complete (docs/security.md,
//! "Route tables").

use std::collections::BTreeSet;

use plexspaces_test_utils::route_scan::{RegistrationKind, RouteScan};
use plexspaces_test_utils::source_scan::{crates_dir, rust_files_under};

/// The registrations a file may make without a route table row, by path prefix relative to
/// `crates/`: the node registers its routes with the constants of `http_routes::policy_gate`
/// (its tests keep those complete) and merges the routers of the other crates; the gRPC HTTP
/// server merges them and serves gRPC through its one `fallback_service`; the `merge(other)` of
/// the tuplespace CRDT and lattice types has the arity of `Router::merge`. Any other registration, of any kind, must
/// be a row of a crate table.
const ALLOWED_WITHOUT_ROW: [(&str, &[RegistrationKind]); 4] = [
    ("tuplespace/src/crdt.rs", &[RegistrationKind::Merge]),
    (
        "tuplespace/src/lattice_space.rs",
        &[RegistrationKind::Merge],
    ),
    ("node/", &[RegistrationKind::Route, RegistrationKind::Merge]),
    (
        "grpc-middleware/src/http_server.rs",
        &[RegistrationKind::Merge, RegistrationKind::FallbackService],
    ),
];

fn allowed_without_row(relative: &str) -> &'static [RegistrationKind] {
    ALLOWED_WITHOUT_ROW
        .iter()
        .find(|(prefix, _)| relative.starts_with(prefix))
        .map_or(&[], |(_, kinds)| kinds)
}

/// The crates with a route table and the source files their rows name.
fn tabled_sources() -> Vec<(&'static str, BTreeSet<&'static str>)> {
    let mut tabled = vec![(
        "blob",
        plexspaces_blob::BLOB_HTTP_ROUTES
            .iter()
            .map(|route| route.source)
            .collect(),
    )];
    #[cfg(feature = "dashboard")]
    tabled.push((
        "dashboard",
        plexspaces_dashboard::DASHBOARD_HTTP_ROUTES
            .iter()
            .map(|route| route.source)
            .collect(),
    ));
    tabled
}

/// The files of `crates/*/src` that register anything beyond `ALLOWED_WITHOUT_ROW` in production
/// code, by crate, relative to `crates/`. A macro that registers a route but cannot be read fails the test.
fn route_files() -> Vec<(String, String)> {
    let crates = crates_dir();
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("crates directory is readable") {
        let src = entry.expect("crate entry is readable").path().join("src");
        if !src.is_dir() {
            continue;
        }
        for file in rust_files_under(&src) {
            let scan = RouteScan::of_path(&file);
            let relative = file.strip_prefix(&crates).expect("under crates");
            let relative = relative.to_string_lossy().replace('\\', "/");
            assert!(
                scan.unreadable_macros.is_empty(),
                "{relative}: a macro registers a route the scan cannot read"
            );
            if scan
                .outside(allowed_without_row(&relative))
                .next()
                .is_some()
            {
                let krate = relative
                    .split('/')
                    .next()
                    .expect("a crate directory")
                    .to_string();
                found.push((krate, relative));
            }
        }
    }
    found
}

#[test]
fn every_route_registering_file_belongs_to_a_table_or_the_composition_allowlist() {
    let tabled = tabled_sources();
    let files = route_files();
    assert!(!files.is_empty(), "the scan found no registered route");
    for (krate, relative) in &files {
        // The dashboard's routes are mounted, and tabled, only when the feature is built.
        if krate == "dashboard" && !cfg!(feature = "dashboard") {
            continue;
        }
        let table = tabled
            .iter()
            .find(|(name, _)| name == krate)
            .unwrap_or_else(|| {
                panic!("{relative} registers an HTTP route but crate {krate} has no route table")
            });
        assert!(
            table.1.contains(relative.as_str()),
            "{relative} registers an HTTP route that no row of the {krate} table names as source"
        );
    }
    for (krate, sources) in &tabled {
        for source in sources {
            assert!(
                files.iter().any(|(_, relative)| relative == source),
                "a row of the {krate} table names {source}, which registers no route"
            );
        }
    }
}

#[test]
fn a_non_public_row_is_under_api_or_is_metrics_or_the_websocket() {
    let mut rows: Vec<&plexspaces_common::RouteDecl> =
        plexspaces_blob::BLOB_HTTP_ROUTES.iter().collect();
    #[cfg(feature = "dashboard")]
    rows.extend(plexspaces_dashboard::DASHBOARD_HTTP_ROUTES.iter());
    for route in rows.into_iter().filter(|route| route.requires_token()) {
        let allowed = route.path.starts_with("/api/")
            || route.path == crate::http_routes::policy_gate::METRICS.path
            || route.path == crate::http_routes::ws_routes::WS_UPGRADE_PATH;
        assert!(
            allowed,
            "{} {} needs a token but is outside /api/",
            route.method, route.path
        );
    }
}

#[test]
fn the_node_rows_are_public_and_unique() {
    plexspaces_common::assert_unique(&crate::http_gateway::NODE_PUBLIC_ROUTES);
    for route in &crate::http_gateway::NODE_PUBLIC_ROUTES {
        assert!(
            !route.requires_token(),
            "{} {} is a node row of the public table",
            route.method,
            route.path
        );
    }
}

#[cfg(feature = "dashboard")]
mod dashboard {
    use axum::http::StatusCode;
    use plexspaces_dashboard::{create_dashboard_router, DASHBOARD_HTTP_ROUTES};
    use tower::ServiceExt;

    use crate::http_gateway::test_support::{behind_auth, gateway_state, request, test_key};

    /// A request path that matches the route `pattern`.
    fn concrete(pattern: &str) -> String {
        pattern
            .split('/')
            .map(|s| if s.starts_with('{') { "x" } else { s })
            .collect::<Vec<_>>()
            .join("/")
    }

    async fn status(router: &axum::Router, method: &str, uri: &str) -> StatusCode {
        router
            .clone()
            .oneshot(request(method, uri, None, None))
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn every_dashboard_row_is_a_route_of_the_live_router() {
        let router = create_dashboard_router().with_state(gateway_state(None, Ok(false)));
        for route in &DASHBOARD_HTTP_ROUTES {
            let got = status(&router, route.method.as_str(), &concrete(route.path)).await;
            assert!(
                ![StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED].contains(&got),
                "{} {} is not registered: {got}",
                route.method,
                route.path
            );
        }
    }

    #[tokio::test]
    async fn the_gateway_serves_a_public_row_without_a_token_and_refuses_every_other_row() {
        let state = gateway_state(Some(test_key()), Ok(false));
        let router = behind_auth(create_dashboard_router().with_state(state.clone()), state);
        for route in &DASHBOARD_HTTP_ROUTES {
            let got = status(&router, route.method.as_str(), &concrete(route.path)).await;
            if route.requires_token() {
                assert_eq!(
                    got,
                    StatusCode::UNAUTHORIZED,
                    "{} {}",
                    route.method,
                    route.path
                );
            } else {
                assert_ne!(
                    got,
                    StatusCode::UNAUTHORIZED,
                    "{} {} is public",
                    route.method,
                    route.path
                );
            }
        }
    }

    #[test]
    fn the_gateway_reads_every_public_dashboard_row_and_no_other() {
        let public: Vec<_> = crate::http_gateway::public_routes()
            .filter(|route| {
                DASHBOARD_HTTP_ROUTES
                    .iter()
                    .any(|row| std::ptr::eq(row, *route))
            })
            .collect();
        let expected = DASHBOARD_HTTP_ROUTES
            .iter()
            .filter(|row| !row.requires_token())
            .count();
        assert_eq!(public.len(), expected);
    }
}
