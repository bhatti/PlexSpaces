// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// The Go `durable_journal` example through a real node: the guest's event log and side effects
// (`host-durability`) over the WASM component ABI, with the durability facet declared.

use super::test_helpers::deployer;
use plexspaces_common::RequestContextExt;
use plexspaces_node::NodeBuilder;
use plexspaces_proto::actor::v1::{
    actor_service_server::ActorService as ActorServiceTrait, AskReplyRequest,
};
use plexspaces_proto::application::v1::{
    application_deploy_service_server::ApplicationDeployService, DeployApplicationRequest,
};
use plexspaces_proto::wasm::v1::WasmModule;
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::application_service::ApplicationServiceImpl;
use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use tonic::metadata::MetadataValue;
use tonic::Request;

const APP_ID: &str = "durable-journal-it";
const LEDGER: &str = "ledger:durable_journal_wasm";

fn repo_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn build_wasm() -> Vec<u8> {
    let root = repo_root();
    let example_dir = root.join("examples/go/apps/durable_journal");
    let output_path = root.join("target/examples/go/durable_journal/ledger_actor.wasm");

    if !output_path.exists() {
        let status = Command::new("bash")
            .arg("build.sh")
            .current_dir(&example_dir)
            .env("GOCACHE", "/tmp/plexspaces-go-cache")
            .status()
            .expect("durable_journal build.sh should start");
        assert!(status.success(), "durable_journal build.sh should succeed");
    }
    std::fs::read(&output_path)
        .unwrap_or_else(|e| panic!("built wasm {}: {e}", output_path.display()))
}

fn load_app_spec(
    config_path: &std::path::Path,
    app_id: &str,
) -> plexspaces_proto::application::v1::ApplicationSpec {
    let config_text = std::fs::read_to_string(config_path)
        .unwrap_or_else(|e| panic!("Failed to read config {}: {}", config_path.display(), e));
    plexspaces_node::wasm_apps_loader::parse_app_config_toml(&config_text, app_id)
        .unwrap_or_else(|e| panic!("Failed to parse config {}: {}", config_path.display(), e))
}

fn app_request<T: Send>(body: T, tenant_id: &str, namespace: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("x-tenant-id", MetadataValue::try_from(tenant_id).unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", MetadataValue::try_from(namespace).unwrap());
    // An API request is one the auth layer processed; this test's node runs without
    // authentication, which is what the marker says.
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(false));
    request
}

async fn actor_ask(
    actor_service: &ActorServiceImpl,
    tenant_id: &str,
    namespace: &str,
    actor_type_and_name: &str,
    payload: serde_json::Value,
) -> serde_json::Value {
    let request = AskReplyRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: namespace.to_string(),
        actor_type: actor_type_and_name.to_string(),
        actor_name: String::new(),
        http_method: "POST".to_string(),
        payload: serde_json::to_vec(&payload).expect("payload should serialize"),
        headers: HashMap::new(),
        query_params: HashMap::new(),
        path: format!("/api/v1/actors/{}/{}/ask", namespace, actor_type_and_name),
        subpath: String::new(),
        sender_id: String::new(),
        message_type: "call".to_string(),
        correlation_id: String::new(),
        reply_to: String::new(),
        message_id: String::new(),
        timeout: None,
    };

    let response =
        ActorServiceTrait::ask_reply(actor_service, app_request(request, tenant_id, namespace))
            .await
            .expect("actor ask should succeed")
            .into_inner();

    assert!(
        response.success,
        "actor ask should succeed for {}, got: {}",
        actor_type_and_name, response.error_message
    );

    serde_json::from_slice(&response.payload)
        .unwrap_or_else(|e| panic!("payload should be JSON for {}: {}", actor_type_and_name, e))
}

async fn deploy(service: &ApplicationServiceImpl, wasm_bytes: Vec<u8>) {
    let config_path = repo_root().join("examples/go/apps/durable_journal/app-config.toml");
    let deploy_request = DeployApplicationRequest {
        request_id: ulid::Ulid::new().to_string(),
        application_id: APP_ID.to_string(),
        version: "1.0.0".to_string(),
        wasm_module: Some(WasmModule {
            name: APP_ID.to_string(),
            version: "1.0.0".to_string(),
            module_bytes: wasm_bytes,
            module_hash: String::new(),
            ..Default::default()
        }),
        config: Some(load_app_spec(&config_path, APP_ID)),
        initial_state: vec![],
    };
    let response = deployer(service)
        .deploy_application(app_request(deploy_request, "", APP_ID))
        .await
        .expect("deployment should succeed")
        .into_inner();
    assert!(response.success, "deployment should succeed");
}

async fn ask(actor_service: &ActorServiceImpl, payload: serde_json::Value) -> serde_json::Value {
    actor_ask(actor_service, "", APP_ID, LEDGER, payload).await
}

#[tokio::test]
async fn the_guest_journals_charges_reads_them_back_and_compacts_through_the_host() {
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_listen_addr("127.0.0.1:0")
            .with_in_memory_backends()
            .with_auth_disabled()
            .build()
            .await,
    );
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    let service = ApplicationServiceImpl::new(
        node.service_locator().clone(),
        None,
        node.configured_shutdown_grace().await,
        std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
    )
    .with_application_manager(node.application_manager())
    .with_wasm_runtime(node.ensure_wasm_runtime().await.unwrap())
    .with_durability(plexspaces_application::GuestDurability {
        journal_storage: node.service_locator().get_journal_storage().await,
        reminder_wake: node.service_locator().get_reminder_wake_handle().await,
    });
    let actor_service =
        ActorServiceImpl::new(node.service_locator(), node.id().as_str().to_string());
    deploy(&service, build_wasm()).await;

    for (i, order) in ["order-1", "order-2"].into_iter().enumerate() {
        let charged = ask(
            &actor_service,
            serde_json::json!({"op": "charge", "order_id": order, "cents": 500}),
        )
        .await;
        assert_eq!(charged["ok"], true, "{charged}");
        assert_eq!(charged["sequence"], i as u64 + 1, "{charged}");
        assert_eq!(
            charged["receipt"]["charge_id"],
            format!("ch-{order}"),
            "{charged}"
        );
    }

    // The side effect reached the facet's journal (the recorder is the durable one), and the
    // guest's own events did not: the facet journal holds only its own entries.
    let storage = node
        .service_locator()
        .get_journal_storage()
        .await
        .expect("journal storage");
    let scope = plexspaces_common::RequestContext::new_without_auth(
        "default".to_string(),
        APP_ID.to_string(),
    );
    let actor_id = format!("ledger//durable_journal_wasm::{APP_ID}@test-node");
    let entries = storage
        .replay_from(&scope, &actor_id, 0)
        .await
        .expect("replay");
    let effects: Vec<&str> = entries
        .iter()
        .filter_map(|e| match &e.entry {
            Some(plexspaces_proto::v1::journaling::journal_entry::Entry::SideEffectExecuted(x)) => {
                Some(x.effect_id.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(effects, ["gateway-charge", "gateway-charge"], "{entries:?}");

    let history = ask(
        &actor_service,
        serde_json::json!({"op": "history", "from": 0}),
    )
    .await;
    let events = history["events"].as_array().expect("events");
    let kinds: Vec<(&str, u64)> = events
        .iter()
        .map(|e| {
            (
                e["event_type"].as_str().unwrap(),
                e["sequence"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(kinds, [("charged", 1), ("charged", 2)], "{history}");
    assert!(
        events[1]["data"].as_str().unwrap().contains("ch-order-2"),
        "{history}"
    );
    assert_eq!(history["next_sequence"], 0, "{history}");

    let status = ask(&actor_service, serde_json::json!({"op": "status"})).await;
    assert_eq!(
        (
            status["last_sequence"].clone(),
            status["is_replaying"].clone()
        ),
        (2.into(), false.into()),
        "{status}"
    );

    let compacted = ask(
        &actor_service,
        serde_json::json!({"op": "compact", "through": 1}),
    )
    .await;
    assert_eq!(compacted["deleted"], 1, "{compacted}");
    let refused = ask(
        &actor_service,
        serde_json::json!({"op": "compact", "through": 2}),
    )
    .await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid-argument"),
        "{refused}"
    );
    let rest = ask(
        &actor_service,
        serde_json::json!({"op": "history", "from": 0}),
    )
    .await;
    assert_eq!(rest["events"].as_array().unwrap().len(), 1, "{rest}");
}
