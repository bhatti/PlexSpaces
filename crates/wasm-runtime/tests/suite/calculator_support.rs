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

//! Shared helpers for suite tests that drive the checked-in calculator component.
//!
//! The calculator fixture is checked in, so every failure here (load, instantiate, call,
//! timeout) panics: a missing precondition is a test failure, never a skip.

#[cfg(feature = "component-model")]
pub mod calculator {
    use plexspaces_actor::ActorId;
    use plexspaces_common::RequestContext;
    use plexspaces_proto::application::v1::ApplicationMetrics;
    use plexspaces_test_utils::fixtures::calculator_wasm_bytes;
    use plexspaces_test_utils::wait::HANG_GUARD;
    use plexspaces_wasm_runtime::{
        MessageSender, ResourceLimits, WasmConfig, WasmInstance, WasmModule, WasmRuntime,
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::time::timeout;

    /// Upper bounds only (a hung call must fail, never skip); they are not performance asserts.
    const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
    const MESSAGE_TIMEOUT: Duration = Duration::from_secs(120);

    /// Standard test config for the calculator component.
    pub fn test_config(enable_pooling: bool) -> WasmConfig {
        WasmConfig {
            limits: ResourceLimits {
                max_memory_bytes: 16 * 1024 * 1024, // 16MB
                max_stack_bytes: 512 * 1024,
                max_fuel: 10_000_000_000,
                max_execution_time: None,
                max_table_elements: 10_000,
                max_pooled_instances: 10,
            },
            allowed_service_links: Default::default(),
            profile_name: "default".to_string(),
            enable_pooling,
            enable_aot: false,
            durability_enabled: false,
            use_instance_pool: false,
            max_concurrent_instantiations: None,
            shared_timer_pool: None,
            tenant_id: "test-tenant".to_string(),
            default_namespace: String::new(),
            node_id: String::new(),
            node_grpc_address: String::new(),
            reminder_wake: None,
        }
    }

    /// Host-side sender that accepts the calculator's per-operation metrics merge.
    ///
    /// The calculator fixture reports metrics through `application_metrics_add` after every
    /// successful operation; without a sender it answers `{"error": ...}`. Every other host
    /// call is outside what these tests exercise and fails loudly.
    pub struct MetricsOnlySender;

    #[async_trait::async_trait]
    impl MessageSender for MetricsOnlySender {
        async fn merge_application_metrics(
            &self,
            _ctx: &RequestContext,
            _application_id: &str,
            metrics: ApplicationMetrics,
        ) -> Result<ApplicationMetrics, String> {
            Ok(metrics)
        }

        async fn send_message(&self, _: &str, _: &str, _: &str, _: &[u8]) -> Result<(), String> {
            Err("send_message is not used by these tests".to_string())
        }

        async fn ask(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Vec<u8>,
            _: u64,
        ) -> Result<Vec<u8>, String> {
            Err("ask is not used by these tests".to_string())
        }

        async fn spawn_actor(
            &self,
            _: &str,
            _: &str,
            _: String,
            _: Vec<(String, String)>,
            _: Option<String>,
        ) -> Result<String, String> {
            Err("spawn_actor is not used by these tests".to_string())
        }

        async fn stop_actor(&self, _: &str, _: &str, _: u64) -> Result<(), String> {
            Err("stop_actor is not used by these tests".to_string())
        }

        async fn link_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err("link_actor is not used by these tests".to_string())
        }

        async fn unlink_actor(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err("unlink_actor is not used by these tests".to_string())
        }

        async fn monitor_actor(&self, _: &str, _: &str) -> Result<u64, String> {
            Err("monitor_actor is not used by these tests".to_string())
        }

        async fn demonitor_actor(&self, _: &str, _: &str, _: u64) -> Result<(), String> {
            Err("demonitor_actor is not used by these tests".to_string())
        }
    }

    /// Loads the checked-in calculator component; any failure is a test failure.
    pub async fn load_calculator(runtime: &WasmRuntime) -> WasmModule {
        timeout(
            LOAD_TIMEOUT,
            runtime.load_module("calculator", "1.0.0", calculator_wasm_bytes()),
        )
        .await
        .expect("Module loading timed out")
        .expect("Failed to load module")
    }

    /// Instantiates the calculator as actor `name`; any failure is a test failure.
    pub async fn instantiate(
        runtime: &WasmRuntime,
        module: WasmModule,
        name: &str,
        enable_pooling: bool,
    ) -> Arc<WasmInstance> {
        instantiate_with_state(runtime, module, name, enable_pooling, &[]).await
    }

    /// Like [`instantiate`], passing `initial_state` to the component's init().
    pub async fn instantiate_with_state(
        runtime: &WasmRuntime,
        module: WasmModule,
        name: &str,
        enable_pooling: bool,
        initial_state: &[u8],
    ) -> Arc<WasmInstance> {
        let actor_id = ActorId::new(name, "wasm", "default", "test-node").unwrap();
        let instance = timeout(
            HANG_GUARD,
            runtime.instantiate(
                module,
                actor_id,
                initial_state,
                test_config(enable_pooling),
                None,
                Some(Arc::new(MetricsOnlySender)),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None, // elastic_pool_service
                None, // outbound_http_client
            ),
        )
        .await
        .expect("Instantiation timed out")
        .unwrap_or_else(|e| panic!("Instantiation of {name} failed: {e}"));
        Arc::new(instance)
    }

    /// Sends `msg_type` with `payload`; errors and timeouts fail the test.
    pub async fn call(instance: &WasmInstance, msg_type: &str, payload: &str) -> String {
        let call = instance.handle_message("sender", msg_type, payload.as_bytes().to_vec());
        let response = timeout(MESSAGE_TIMEOUT, call)
            .await
            .unwrap_or_else(|_| panic!("{msg_type} timed out"))
            .unwrap_or_else(|e| panic!("{msg_type} {payload} failed: {e}"));
        String::from_utf8_lossy(&response).into_owned()
    }

    /// Sends `add(a, b)` and returns the response text; errors and timeouts fail the test.
    pub async fn add(instance: &WasmInstance, a: u64, b: u64) -> String {
        let payload = format!(r#"{{"operation":"add","operands":[{a},{b}]}}"#);
        call(instance, "calculate", &payload).await
    }

    /// Asserts the response is a success reply carrying the sum of its own operands (no lost
    /// or cross-wired reply, no error).
    pub fn assert_sum(response: &str, a: u64, b: u64) {
        let reply: serde_json::Value = serde_json::from_str(response)
            .unwrap_or_else(|e| panic!("add({a}, {b}) reply is not JSON ({e}): {response}"));
        assert!(reply.get("error").is_none(), "add({a}, {b}) answered an error: {response}");
        assert_eq!(
            reply["result"].as_f64(),
            Some((a + b) as f64),
            "add({a}, {b}) must answer its own sum, got: {response}"
        );
    }

    /// Reads the calculator state through `get_state_component()` as JSON.
    pub async fn state(instance: &WasmInstance) -> serde_json::Value {
        let bytes = timeout(HANG_GUARD, instance.get_state_component())
            .await
            .expect("get_state_component() timed out")
            .unwrap_or_else(|e| panic!("get_state_component() failed: {e}"));
        serde_json::from_slice(&bytes).expect("state must be JSON")
    }
}
