// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Cost of reaching a scope's outbox state, per dispatch or status call and per new scope.
//!
//! - `held`: an actor that already holds its scope (the path every call takes).
//! - `registry`: the lookup an actor without a held scope would pay on every call.
//! - `create_and_drop`: a scope's whole life, including the sweep of dead entries.
//!
//! Run: `cargo bench -p plexspaces-wasm-runtime --bench outbox_scopes`
//! Results and their reading are recorded in docs/performance.md.

use std::sync::Arc;

use criterion::{criterion_group, criterion_main, Criterion};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_wasm_runtime::host_functions::HostFunctions;
use plexspaces_wasm_runtime::outbox_scopes::OutboxScopes;

/// Scopes held by other actors while the lookups are measured.
const OTHER_SCOPES: usize = 1_000;

fn bench(c: &mut Criterion) {
    let scopes = Arc::new(OutboxScopes::new());
    let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
    let host = HostFunctions::new()
        .with_tenant("tenant".into(), "ns".into())
        .with_outbox_scopes(Arc::clone(&scopes));
    let _others: Vec<_> = (0..OTHER_SCOPES)
        .map(|i| {
            let other = RequestContext::new_without_auth("tenant".into(), format!("other-{i}"));
            scopes.outbox_for(&other).expect("scope")
        })
        .collect();
    let _held = host.outbox_scope().expect("scope");

    c.bench_function("outbox_scope/held", |b| b.iter(|| host.outbox_scope().unwrap()));
    c.bench_function("outbox_scope/registry", |b| b.iter(|| scopes.outbox_for(&ctx).unwrap()));

    let mut next = 0u64;
    c.bench_function("outbox_scope/create_and_drop", |b| {
        b.iter(|| {
            next += 1;
            let fresh = RequestContext::new_without_auth("temp".into(), format!("ns-{next}"));
            drop(scopes.outbox_for(&fresh).unwrap());
        })
    });
}

criterion_group!(benches, bench);
criterion_main!(benches);
