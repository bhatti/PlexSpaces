// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Per-actor footprint and per-message cost of component actors (Rust and Python fixtures, or any
//! built load-test `perf_actor.wasm`).
//!
//! The criterion suite in `wasm_benchmarks.rs` measures core modules; this one drives the
//! component path that real guests use, where each actor owns a component instance and a
//! message is a call into it. It reports, per guest kind:
//!
//! - spawn latency (first, then mean over the rest),
//! - resident memory added per live actor (process RSS delta over `WASM_FOOTPRINT_ACTORS`;
//!   under cgroup v2 also the cgroup's charge, which counts shared copy-on-write pages once),
//! - warm message latency (p50, p99) on one actor.
//!
//! Run: `cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint`
//! Tune: `WASM_FOOTPRINT_ACTORS` (default 20), `WASM_FOOTPRINT_MESSAGES` (default 500),
//! `WASM_FOOTPRINT_GUEST` (`rust` or `python`; default both).
//! `WASM_FOOTPRINT_MODULE=<path to perf_actor.wasm>` measures a load-test guest of any language
//! instead (label it with `WASM_FOOTPRINT_LABEL`, default `module`); build it with
//! `load-test/build.sh go|typescript|python|rust-wasm`.
//! Results and their reading are recorded in docs/wasm-performance.md.

use std::sync::Arc;
use std::time::{Duration, Instant};

use plexspaces_actor::{wasm_init_payload, ActorId};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_test_utils::fixtures::{calculator_wasm_bytes, dispatch_test_wasm_bytes};
use plexspaces_wasm_runtime::{ResourceLimits, WasmConfig, WasmInstance, WasmModule, WasmRuntime};

/// A guest under test: the module bytes, how to start one actor and which message to send.
struct Guest {
    label: &'static str,
    module_bytes: &'static [u8],
    /// Actor type and class used for spawn; the Python fixture dispatches on it.
    class: &'static str,
    msg_type: &'static str,
    payload: &'static str,
}

fn config() -> WasmConfig {
    WasmConfig {
        limits: ResourceLimits {
            // The Python runtime needs more than the default test limit.
            max_memory_bytes: 256 * 1024 * 1024,
            max_stack_bytes: 512 * 1024,
            max_fuel: 10_000_000_000,
            max_execution_time: None,
            max_table_elements: 10_000,
        },
        grant: Default::default(),
        profile_name: "default".to_string(),
        durability_enabled: false,
        max_concurrent_instantiations: None,
        shared_timer_pool: None,
        tenant_id: "bench-tenant".to_string(),
        default_namespace: String::new(),
        node_id: String::new(),
        node_grpc_address: String::new(),
        reminder_wake: None,
    }
}

/// Resident set size of this process in KiB, read through `ps` so the harness needs no
/// platform-specific dependency; precise enough for per-actor deltas of megabytes.
fn rss_kib() -> u64 {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("ps runs");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("ps prints a number")
}

/// Memory the container's cgroup charges (anonymous plus shared file pages, each counted once),
/// when running under cgroup v2; `None` elsewhere. Unlike RSS it does not count a page again for
/// every instance that maps the same copy-on-write image, so it is the physical per-actor cost.
fn cgroup_kib() -> Option<u64> {
    let bytes = std::fs::read_to_string("/sys/fs/cgroup/memory.current").ok()?;
    Some(bytes.trim().parse::<u64>().ok()? / 1024)
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

async fn spawn(
    runtime: &WasmRuntime,
    module: WasmModule,
    guest: &Guest,
    index: usize,
) -> WasmInstance {
    let name = format!("{}-{index}", guest.class);
    let actor_id = ActorId::new(&name, guest.class, "bench-ns", "bench-node").unwrap();
    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: name.clone(),
            actor_type: guest.class.to_string(),
        }),
        role: guest.class.to_string(),
        ..Default::default()
    };
    let init = wasm_init_payload(&spec, &actor_id);
    runtime
        .instantiate(
            module,
            actor_id,
            &init,
            config(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("instantiating actor {index} failed: {e}"))
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

async fn measure(guest: &Guest, actors: usize, messages: usize) {
    let runtime = WasmRuntime::with_config(config()).await.expect("runtime");
    let compile_start = Instant::now();
    let module = runtime
        .load_module(guest.label, "1.0.0", guest.module_bytes)
        .await
        .expect("fixture compiles");
    let compile = compile_start.elapsed();

    let rss_before = rss_kib();
    let cgroup_before = cgroup_kib();
    let mut live: Vec<Arc<WasmInstance>> = Vec::with_capacity(actors);
    let mut spawn_times = Vec::with_capacity(actors);
    for i in 0..actors {
        let start = Instant::now();
        live.push(Arc::new(spawn(&runtime, module.clone(), guest, i).await));
        spawn_times.push(start.elapsed());
    }
    let rss_after = rss_kib();
    let cgroup_after = cgroup_kib();

    let actor = &live[0];
    let mut latencies = Vec::with_capacity(messages);
    for _ in 0..messages {
        let start = Instant::now();
        actor
            .handle_message("bench", guest.msg_type, guest.payload.as_bytes().to_vec())
            .await
            .expect("message handled");
        latencies.push(start.elapsed());
    }
    latencies.sort_unstable();

    let rest = &spawn_times[1..];
    let mean_spawn = rest.iter().sum::<Duration>() / rest.len().max(1) as u32;
    let physical = match (cgroup_before, cgroup_after) {
        (Some(before), Some(after)) => {
            format!(
                " cgroup_per_actor={}KiB",
                after.saturating_sub(before) / actors as u64
            )
        }
        _ => String::new(),
    };
    println!(
        "{:<8} actors={actors} module={}KiB compile={:.0}ms first_spawn={:.1}ms mean_spawn={:.1}ms rss_per_actor={}KiB \
         msg_p50={:.0}us msg_p99={:.0}us{physical}",
        guest.label,
        guest.module_bytes.len() / 1024,
        compile.as_secs_f64() * 1e3,
        spawn_times[0].as_secs_f64() * 1e3,
        mean_spawn.as_secs_f64() * 1e3,
        (rss_after.saturating_sub(rss_before)) / actors as u64,
        percentile(&latencies, 0.5).as_secs_f64() * 1e6,
        percentile(&latencies, 0.99).as_secs_f64() * 1e6,
    );
}

fn main() {
    let actors = env_usize("WASM_FOOTPRINT_ACTORS", 20);
    let messages = env_usize("WASM_FOOTPRINT_MESSAGES", 500);
    let guests = [
        Guest {
            label: "rust",
            module_bytes: calculator_wasm_bytes(),
            class: "calculator",
            msg_type: "calculate",
            payload: r#"{"operation":"add","operands":[1,2]}"#,
        },
        Guest {
            label: "python",
            module_bytes: dispatch_test_wasm_bytes(),
            class: "PingActor",
            msg_type: "call",
            payload: r#"{"op":"ping"}"#,
        },
    ];
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    assert!(actors > 0, "WASM_FOOTPRINT_ACTORS must be at least 1");
    if let Ok(path) = std::env::var("WASM_FOOTPRINT_MODULE") {
        // A load-test guest: every language's `perf_actor` answers `{"op":"echo"}` on class `PerfActor`.
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"));
        let label = std::env::var("WASM_FOOTPRINT_LABEL").unwrap_or_else(|_| "module".to_string());
        let guest = Guest {
            label: Box::leak(label.into_boxed_str()),
            module_bytes: Box::leak(bytes.into_boxed_slice()),
            class: "PerfActor",
            msg_type: "call",
            payload: r#"{"op":"echo","payload":{"n":1}}"#,
        };
        runtime.block_on(measure(&guest, actors, messages));
        return;
    }
    let only = std::env::var("WASM_FOOTPRINT_GUEST").ok();
    assert!(
        only.as_deref()
            .is_none_or(|o| guests.iter().any(|g| g.label == o)),
        "WASM_FOOTPRINT_GUEST must be `rust` or `python`"
    );
    for guest in guests
        .iter()
        .filter(|g| only.as_deref().is_none_or(|o| o == g.label))
    {
        runtime.block_on(measure(guest, actors, messages));
    }
}
