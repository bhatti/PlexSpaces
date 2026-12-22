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

//! The fuel limit is a budget per message, not per actor lifetime: a long-lived actor that
//! handles many messages must not run out of fuel because the calls add up, and a message that
//! does exceed the budget fails with the trap reason in its error.

#[cfg(all(test, feature = "component-model"))]
mod tests {
    use std::sync::Arc;

    use plexspaces_actor::{wasm_init_payload, ActorId};
    use plexspaces_proto::actor::v1::ActorSpawnSpec;
    use plexspaces_proto::common::v1::ActorIdentity;
    use plexspaces_test_utils::fixtures::dispatch_test_wasm_bytes;
    use plexspaces_test_utils::wait::HANG_GUARD;
    use plexspaces_wasm_runtime::{ResourceLimits, WasmConfig, WasmInstance, WasmRuntime};
    use tokio::time::timeout;

    use crate::suite::calculator_support::calculator::test_config;

    /// Enough for the Python fixture to start (16 to 32 million units under wasmtime 48; under 2
    /// million under wasmtime 25: the fuel accounting changed between them) and answer a small message, far less
    /// than the messages of the first test cost together and than the 8 MB echo needs.
    const FUEL_PER_MESSAGE: u64 = 64_000_000;

    fn limited_config() -> WasmConfig {
        let mut config = test_config();
        config.limits = ResourceLimits {
            max_fuel: FUEL_PER_MESSAGE,
            // The Python runtime needs more memory than the default test limit.
            max_memory_bytes: 256 * 1024 * 1024,
            ..config.limits
        };
        config
    }

    /// Starts the fixture actor `class` (named like the class's handler role) under
    /// [`limited_config`].
    async fn start(class: &str) -> Arc<WasmInstance> {
        start_with(class, limited_config()).await
    }

    /// Starts the fixture actor `class` under `config`.
    async fn start_with(class: &str, config: WasmConfig) -> Arc<WasmInstance> {
        let runtime = WasmRuntime::with_config(config.clone())
            .await
            .expect("runtime");
        let module = timeout(
            HANG_GUARD,
            runtime.load_module("fuel-fixture", "1.0.0", dispatch_test_wasm_bytes()),
        )
        .await
        .expect("module load timed out")
        .expect("the committed fixture compiles");
        let spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: class.to_string(),
                actor_type: class.to_string(),
            }),
            role: class.to_string(),
            ..Default::default()
        };
        let actor_id = ActorId::new(class, class, "fuel-ns", "test-node").unwrap();
        let init = wasm_init_payload(&spec, &actor_id);
        let instance = timeout(
            HANG_GUARD,
            runtime.instantiate(
                module, actor_id, &init, config, None, None, None, None, None, None, None, None,
                None, None, None,
            ),
        )
        .await
        .expect("instantiation timed out")
        .expect("instantiation");
        Arc::new(instance)
    }

    /// A long-lived actor handles many messages, each within the per-message fuel budget; the
    /// budget is not used up by the earlier messages. Each 256 KiB echo costs several million
    /// units (a 1 MiB echo already exceeds the budget, as does the 8 MiB echo of the next test),
    /// so twenty of them need more than one budget in total and pass only because the budget is
    /// refilled per message.
    #[tokio::test]
    async fn every_message_of_a_long_lived_actor_gets_the_whole_fuel_budget() {
        let instance = start("EchoActor").await;
        let payload = serde_json::json!({"op": "echo", "message": "x".repeat(256 * 1024)})
            .to_string()
            .into_bytes();
        for n in 1..=20 {
            let call = instance.handle_message("sender", "call", payload.clone());
            let reply = timeout(HANG_GUARD, call)
                .await
                .expect("echo timed out")
                .unwrap_or_else(|e| panic!("echo {n} failed: {e}"));
            assert!(
                reply.len() >= 256 * 1024,
                "echo {n} returned {} bytes",
                reply.len()
            );
        }
    }

    /// A message that needs more than the budget fails, and the error names the trap (out of
    /// fuel), not only the backtrace.
    #[tokio::test]
    async fn a_message_over_the_budget_fails_with_the_trap_reason() {
        let instance = start("EchoActor").await;
        let text = "x".repeat(8 * 1024 * 1024);
        let payload = serde_json::json!({"op": "echo", "message": text}).to_string();
        let call = instance.handle_message("sender", "call", payload.into_bytes());
        let error = timeout(HANG_GUARD, call)
            .await
            .expect("echo timed out")
            .expect_err("an 8 MB message cannot be handled within the fuel budget");
        assert!(
            error.to_string().contains("all fuel consumed"),
            "the error must carry the trap reason: {error}"
        );
    }

    /// A wall-clock limit that a message stays within does not change its result: the limit is
    /// carried through the runtime into every guest call (init and handle) and only a call that
    /// overruns it fails. (A guest blocked in a host call is covered by the `within_limit` unit
    /// tests in `instance.rs`: no committed fixture blocks in a host call.)
    #[tokio::test]
    async fn a_message_within_the_wall_clock_limit_is_answered() {
        let mut config = limited_config();
        config.limits.max_execution_time = Some(prost_types::Duration {
            seconds: 60,
            nanos: 0,
        });
        let instance = start_with("EchoActor", config).await;
        let payload = serde_json::json!({"op": "echo", "message": "hello"}).to_string();
        let reply = timeout(
            HANG_GUARD,
            instance.handle_message("sender", "call", payload.into_bytes()),
        )
        .await
        .expect("echo timed out")
        .expect("a message within the limit succeeds");
        assert!(String::from_utf8_lossy(&reply).contains("hello"));
    }
}
