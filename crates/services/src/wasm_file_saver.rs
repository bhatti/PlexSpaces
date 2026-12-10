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

//! Atomic WASM File Saver
//!
//! ## Purpose
//! Provides atomic file operations for saving WASM applications to disk.
//! Uses temp file + atomic move pattern to prevent half-completed files.
//!
//! ## Design
//! - Writes to temp file first (e.g., app.wasm.tmp)
//! - Atomically moves temp file to final location (e.g., app.wasm)
//! - Creates directory structure if needed
//! - Saves both WASM file and ApplicationSpec config
//! - Only saves if save_wasm_apps is enabled
//!
//! ## File Structure
//! ```text
//! wasm_apps_dir/
//!   <tenant>/
//!     <application_id>/
//!       app.wasm              # WASM module
//!       application-spec.toml  # ApplicationSpec config, including tenant_id
//! ```

use plexspaces_proto::application::v1::ApplicationSpec;
use plexspaces_proto::supervision::v1::{ChildSpec, RestartPolicy, SupervisionStrategy};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

/// Save WASM module and ApplicationSpec to apps directory atomically
///
/// ## Arguments
/// * `wasm_apps_dir` - Base directory for WASM apps (e.g., "/app/data/apps")
/// * `tenant_id` - Owning tenant (first directory level, and the persisted `tenant_id`)
/// * `app_name` - Application id (second directory level)
/// * `wasm_bytes` - WASM module bytes
/// * `application_spec` - ApplicationSpec to save as TOML config
/// * `save_wasm_apps` - Whether to save (from RuntimeConfig.save_wasm_apps)
///
/// ## Returns
/// Ok(()) if saved successfully, Err if save failed (non-fatal - deployment continues)
///
/// ## File Structure
/// ```text
/// wasm_apps_dir/
///   <tenant>/<application_id>/
///     app.wasm              # WASM file (atomically moved from app.wasm.tmp)
///     application-spec.toml # ApplicationSpec config (atomically moved from application-spec.toml.tmp)
/// ```
pub fn save_wasm_app_atomically(
    wasm_apps_dir: &str,
    tenant_id: &str,
    app_name: &str,
    wasm_bytes: &[u8],
    application_spec: &ApplicationSpec,
    save_wasm_apps: bool,
) -> Result<(), String> {
    // Only save if enabled
    if !save_wasm_apps {
        return Ok(());
    }

    if wasm_apps_dir.is_empty() {
        return Err("wasm_apps_directory is empty".to_string());
    }

    // Serialize first: nothing is created on disk for a spec that cannot be persisted.
    let spec_toml = serialize_application_spec_to_toml(tenant_id, application_spec)?;
    let app_dir = create_app_dir(Path::new(wasm_apps_dir), tenant_id, app_name)?;

    // Save WASM file atomically
    let wasm_temp = app_dir.join("app.wasm.tmp");
    let wasm_final = app_dir.join("app.wasm");

    write_atomically(
        &wasm_temp,
        &wasm_final,
        wasm_bytes,
        &AtomicWriteLabels {
            temp_file: "WASM temp file",
            write: "WASM bytes",
            final_file: "WASM file",
        },
    )?;

    // Save ApplicationSpec as TOML atomically
    let spec_temp = app_dir.join("application-spec.toml.tmp");
    let spec_final = app_dir.join("application-spec.toml");

    write_atomically(
        &spec_temp,
        &spec_final,
        spec_toml.as_bytes(),
        &AtomicWriteLabels {
            temp_file: "config temp file",
            write: "config TOML",
            final_file: "config file",
        },
    )?;

    tracing::info!(
        app_name = %app_name,
        wasm_size = wasm_bytes.len(),
        app_dir = %app_dir.display(),
        "Atomically saved WASM application and config to disk"
    );

    Ok(())
}

/// Creates `<base_path>/<tenant_id>/<app_name>` from validated names, returning it.
fn create_app_dir(
    base_path: &Path,
    tenant_id: &str,
    app_name: &str,
) -> Result<std::path::PathBuf, String> {
    let app_dir = plexspaces_common::app_storage_dir(base_path, tenant_id, app_name).map_err(|e| {
        format!("Refusing to save application '{app_name}' of tenant '{tenant_id}': {e}")
    })?;

    if let Err(e) = fs::create_dir_all(base_path) {
        return Err(format!(
            "Failed to create apps directory {}: {}",
            base_path.display(),
            e
        ));
    }

    if let Err(e) = fs::create_dir_all(&app_dir) {
        return Err(format!(
            "Failed to create app directory {}: {}",
            app_dir.display(),
            e
        ));
    }
    Ok(app_dir)
}

/// What an atomic write names in its error messages.
struct AtomicWriteLabels {
    temp_file: &'static str,
    write: &'static str,
    final_file: &'static str,
}

/// Writes and fsyncs `bytes` to `temp`, then renames it over `final_path`, so readers never see
/// a half-written file.
fn write_atomically(
    temp: &Path,
    final_path: &Path,
    bytes: &[u8],
    labels: &AtomicWriteLabels,
) -> Result<(), String> {
    {
        let mut file = fs::File::create(temp).map_err(|e| {
            format!(
                "Failed to create {} {}: {}",
                labels.temp_file,
                temp.display(),
                e
            )
        })?;

        file.write_all(bytes)
            .map_err(|e| format!("Failed to write {}: {}", labels.write, e))?;

        file.sync_all()
            .map_err(|e| format!("Failed to sync {}: {}", labels.temp_file, e))?;
    }

    fs::rename(temp, final_path).map_err(|e| {
        format!(
            "Failed to atomically move {} {} to {}: {}",
            labels.final_file,
            temp.display(),
            final_path.display(),
            e
        )
    })
}

/// The persisted shape of an `ApplicationSpec`, matching what `parse_app_config_toml` reads.
/// Scalars precede tables in every struct, which TOML requires.
#[derive(Serialize)]
struct SpecToml<'a> {
    version: &'a str,
    tenant_id: &'a str,
    // Without these three a restarted node would reload an API-deployed app without its
    // description, its own shutdown limit and its environment (read by the application's
    // start path and status). Key names are the ones `APP_KEYS` of the loader accepts.
    #[serde(skip_serializing_if = "str::is_empty")]
    description: &'a str,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    seed_nodes: &'a [String],
    // Without them a restarted node would start the app without waiting for what it needs.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    dependencies: &'a [String],
    // The limit for one start (`start_timeout_seconds` in app-config.toml).
    #[serde(skip_serializing_if = "Option::is_none")]
    start_timeout_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    shutdown_timeout_seconds: Option<i64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supervisor: Option<SupervisorToml<'a>>,
    // Without the declared links a restarted node would reload the app unable to use any link.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    required_service_links: Vec<ServiceLinkToml<'a>>,
    // Without them a restarted node would confine the app to its own namespace.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    allowed_namespaces: &'a [String],
}
// Design decision: `spec.static_mount` is not persisted. The mount is a directory path of the
// node that deployed the app; the API deploy stores the static files under the app directory
// (`static/`) and ignores the mount, and the key is documented as ignored by the HTTP route.
// Persisting it would carry a path that means nothing after the restart. Rejected alternative:
// writing the `static` table for symmetry with the loader.

#[derive(Serialize)]
struct SupervisorToml<'a> {
    strategy: &'static str,
    max_restarts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_restart_window_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<ChildToml<'a>>,
}

#[derive(Serialize)]
struct ChildToml<'a> {
    name: &'a str,
    actor_type: &'a str,
    role: &'a str,
    restart: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    shutdown_timeout_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    behavior_kind: Option<&'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    args: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    facets: Vec<FacetToml<'a>>,
}

#[derive(Serialize)]
struct FacetToml<'a> {
    r#type: &'a str,
    priority: i32,
    config: BTreeMap<&'a str, &'a str>,
}

#[derive(Serialize)]
struct ServiceLinkToml<'a> {
    link_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy_template: Option<&'a str>,
}

/// Serializes the deployment-relevant part of `spec` (version, tenant, seed nodes, supervisor
/// tree, declared service links) to the TOML `parse_app_config_toml` reads.
///
/// `tenant_id` is the directory's tenant, not `spec.tenant_id`, so the file and its location can
/// never disagree. Every value goes through the TOML serializer, so no string can break out of
/// its value; a version with control characters is refused outright rather than escaped.
fn serialize_application_spec_to_toml(
    tenant_id: &str,
    spec: &ApplicationSpec,
) -> Result<String, String> {
    if spec.version.chars().any(char::is_control) {
        return Err("application version contains control characters".to_string());
    }
    let document = SpecToml {
        version: &spec.version,
        tenant_id,
        description: &spec.description,
        seed_nodes: &spec.seed_nodes,
        dependencies: &spec.dependencies,
        start_timeout_seconds: spec.start_timeout.as_ref().map(|limit| limit.seconds),
        shutdown_timeout_seconds: spec.shutdown_timeout.as_ref().map(|limit| limit.seconds),
        env: spec
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect(),
        supervisor: spec.supervisor.as_ref().map(|supervisor| SupervisorToml {
            strategy: match SupervisionStrategy::try_from(supervisor.strategy) {
                Ok(SupervisionStrategy::SupervisionStrategyOneForAll) => "one_for_all",
                Ok(SupervisionStrategy::SupervisionStrategyRestForOne) => "rest_for_one",
                _ => "one_for_one",
            },
            max_restarts: supervisor.max_restarts,
            max_restart_window_seconds: supervisor.max_restart_window.as_ref().map(|d| d.seconds),
            children: supervisor.children.iter().map(child_toml).collect(),
        }),
        required_service_links: spec
            .required_service_links
            .iter()
            .map(|requirement| ServiceLinkToml {
                link_name: &requirement.link_name,
                policy_template: requirement.policy_template.as_deref(),
            })
            .collect(),
        allowed_namespaces: &spec.allowed_namespaces,
    };
    toml::to_string(&document).map_err(|e| format!("Failed to serialize application spec: {e}"))
}

fn child_toml(child: &ChildSpec) -> ChildToml<'_> {
    let (name, actor_type) = child
        .actor_identity
        .as_ref()
        .map(|identity| (identity.name.as_str(), identity.actor_type.as_str()))
        .unwrap_or_default();
    ChildToml {
        name,
        actor_type,
        role: &child.role,
        restart: match RestartPolicy::try_from(child.restart) {
            Ok(RestartPolicy::RestartPolicyTransient) => "transient",
            Ok(RestartPolicy::RestartPolicyTemporary) => "temporary",
            _ => "permanent",
        },
        shutdown_timeout_seconds: child.shutdown_timeout.as_ref().map(|d| d.seconds),
        behavior_kind: child
            .behavior_kind
            .as_deref()
            .filter(|behavior_kind| !behavior_kind.is_empty()),
        args: child
            .args
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect(),
        facets: child
            .facets
            .iter()
            .map(|facet| FacetToml {
                r#type: &facet.r#type,
                priority: facet.priority,
                config: facet
                    .config
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str()))
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::application::v1::ApplicationSpec;
    use plexspaces_proto::common::v1::{ActorIdentity, Facet};
    use plexspaces_proto::supervision::v1::{
        ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
    };
    use tempfile::TempDir;

    fn create_test_spec() -> ApplicationSpec {
        ApplicationSpec {
            name: "test-app".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn test_save_wasm_app_atomically_disabled() {
        let temp_dir = TempDir::new().unwrap();
        let wasm_bytes = b"\0asm\x01\0\0\0"; // Minimal WASM file
        let spec = create_test_spec();

        // Should succeed but not save when disabled
        let result = save_wasm_app_atomically(
            temp_dir.path().to_str().unwrap(),
            "acme",
            "test-app",
            wasm_bytes,
            &spec,
            false, // save_wasm_apps = false
        );
        assert!(result.is_ok());

        // Directory should not exist
        assert!(!temp_dir.path().join("acme").exists());
    }

    #[test]
    fn test_save_wasm_app_atomically_enabled() {
        let temp_dir = TempDir::new().unwrap();
        let wasm_bytes = b"\0asm\x01\0\0\0"; // Minimal WASM file
        let spec = create_test_spec();

        // Should save when enabled
        let result = save_wasm_app_atomically(
            temp_dir.path().to_str().unwrap(),
            "acme",
            "test-app",
            wasm_bytes,
            &spec,
            true, // save_wasm_apps = true
        );
        assert!(result.is_ok());

        // App directory is per tenant
        let app_dir = temp_dir.path().join("acme").join("test-app");
        assert!(app_dir.exists(), "App directory should exist");

        // WASM file should exist in subdirectory
        let wasm_file = app_dir.join("app.wasm");
        assert!(wasm_file.exists(), "WASM file should exist");

        // Config file should exist
        let config_file = app_dir.join("application-spec.toml");
        assert!(config_file.exists(), "Config file should exist");

        // Temp files should not exist (moved atomically)
        let wasm_temp = app_dir.join("app.wasm.tmp");
        let config_temp = app_dir.join("application-spec.toml.tmp");
        assert!(
            !wasm_temp.exists(),
            "WASM temp file should not exist after atomic move"
        );
        assert!(
            !config_temp.exists(),
            "Config temp file should not exist after atomic move"
        );

        // Verify WASM file contents
        let saved_bytes = fs::read(&wasm_file).unwrap();
        assert_eq!(saved_bytes, wasm_bytes);

        // Verify config file contents
        let config_str = fs::read_to_string(&config_file).unwrap();
        assert!(config_str.contains("version = \"1.0.0\""));
        assert!(config_str.contains("tenant_id = \"acme\""));
    }

    #[test]
    fn test_save_wasm_app_atomically_empty_dir() {
        let wasm_bytes = b"\0asm\x01\0\0\0";
        let spec = create_test_spec();

        // Should fail gracefully when directory is empty
        let result = save_wasm_app_atomically("", "acme", "test-app", wasm_bytes, &spec, true);
        assert!(result.unwrap_err().contains("wasm_apps_directory is empty"));
    }

    #[test]
    fn saving_refuses_names_that_would_leave_the_tenant_directory() {
        let temp_dir = TempDir::new().unwrap();
        let base = temp_dir.path().join("apps");
        let spec = create_test_spec();

        for (tenant, app) in [("acme", "../victim"), ("acme", "/etc"), ("..", "app"), ("", "app")] {
            let result = save_wasm_app_atomically(
                base.to_str().unwrap(),
                tenant,
                app,
                b"\0asm\x01\0\0\0",
                &spec,
                true,
            );
            let error = result.expect_err(&format!("{tenant:?}/{app:?} must be refused"));
            assert!(
                error.starts_with(&format!(
                    "Refusing to save application '{app}' of tenant '{tenant}': "
                )),
                "{tenant:?}/{app:?}: {error}"
            );
        }
        assert!(!base.exists(), "a refused save creates nothing");
    }

    #[test]
    fn saving_refuses_a_version_with_control_characters() {
        let temp_dir = TempDir::new().unwrap();
        let spec = ApplicationSpec {
            version: "1.0\n[evil]".to_string(),
            ..create_test_spec()
        };
        let result = save_wasm_app_atomically(
            temp_dir.path().to_str().unwrap(),
            "acme",
            "app",
            b"\0asm\x01\0\0\0",
            &spec,
            true,
        );
        assert!(result.unwrap_err().contains("control characters"));
        assert!(!temp_dir.path().join("acme").exists());
    }

    /// A permanent child whose name, type and role are `role`, with the matching `role` arg.
    fn role_child(role: &str) -> ChildSpec {
        ChildSpec {
            actor_identity: Some(ActorIdentity {
                name: role.to_string(),
                actor_type: role.to_string(),
            }),
            role: role.to_string(),
            restart: RestartPolicy::RestartPolicyPermanent as i32,
            shutdown_timeout: Some(prost_types::Duration { seconds: 10, nanos: 0 }),
            args: std::collections::HashMap::from([("role".to_string(), role.to_string())]),
            ..Default::default()
        }
    }

    #[test]
    fn test_serialize_application_spec_round_trips_seed_nodes_and_child_args() {
        let spec = ApplicationSpec {
            name: "heat-diffusion-rust".to_string(),
            version: "1.0.0".to_string(),
            seed_nodes: vec!["localhost:8091".to_string(), "localhost:8093".to_string()],
            supervisor: Some(SupervisorSpec {
                strategy: SupervisionStrategy::SupervisionStrategyOneForOne as i32,
                max_restarts: 10,
                max_restart_window: Some(prost_types::Duration {
                    seconds: 60,
                    nanos: 0,
                }),
                children: vec![role_child("leader"), role_child("worker")],
                ..Default::default()
            }),
            ..Default::default()
        };

        let toml = serialize_application_spec_to_toml("acme", &spec).unwrap();

        let reparsed =
            plexspaces_node::wasm_apps_loader::parse_app_config_toml(&toml, "heat-diffusion-rust")
                .unwrap();
        assert_eq!(reparsed.seed_nodes, spec.seed_nodes);
        let supervisor = reparsed.supervisor.expect("supervisor");
        assert_eq!(
            supervisor.children[0].args.get("role"),
            Some(&"leader".to_string())
        );
        assert_eq!(
            supervisor.children[1].args.get("role"),
            Some(&"worker".to_string())
        );
    }

    #[test]
    fn declared_dependencies_and_start_timeout_survive_save_and_reload() {
        let spec = ApplicationSpec {
            dependencies: vec!["db".to_string(), "cache".to_string()],
            start_timeout: Some(prost_types::Duration { seconds: 120, nanos: 0 }),
            ..Default::default()
        };

        let toml = serialize_application_spec_to_toml("acme", &spec).unwrap();
        let reparsed =
            plexspaces_node::wasm_apps_loader::parse_app_config_toml(&toml, "web").unwrap();

        assert_eq!(reparsed.dependencies, ["db", "cache"]);
        assert_eq!(reparsed.start_timeout.map(|limit| limit.seconds), Some(120));
        let unset = serialize_application_spec_to_toml("acme", &ApplicationSpec::default()).unwrap();
        assert!(!unset.contains("start_timeout"), "{unset}");
    }

    #[test]
    fn description_shutdown_timeout_and_env_survive_save_and_reload() {
        let spec = ApplicationSpec {
            description: "Shop \"front\"\nend".to_string(),
            shutdown_timeout: Some(prost_types::Duration { seconds: 30, nanos: 0 }),
            env: std::collections::HashMap::from([
                ("REGION".to_string(), "eu-1".to_string()),
                ("EMPTY".to_string(), String::new()),
            ]),
            static_mount: "/tmp/not-persisted".to_string(),
            supervisor: Some(SupervisorSpec::default()),
            ..create_test_spec()
        };

        let toml = serialize_application_spec_to_toml("acme", &spec).unwrap();
        let reparsed =
            plexspaces_node::wasm_apps_loader::parse_app_config_toml(&toml, "web").unwrap();

        assert_eq!(reparsed.description, spec.description);
        assert_eq!(reparsed.shutdown_timeout.map(|limit| limit.seconds), Some(30));
        assert_eq!(reparsed.env, spec.env);
        assert_eq!(reparsed.static_mount, "", "the mount is deliberately not persisted");

        let unset = serialize_application_spec_to_toml("acme", &create_test_spec()).unwrap();
        for key in ["description", "shutdown_timeout", "env"] {
            assert!(!unset.contains(key), "{key} must be omitted when unset: {unset}");
        }
    }

    #[test]
    fn declared_service_links_survive_save_and_reload() {
        use plexspaces_proto::application::v1::ApplicationServiceLinkRequirement;
        let spec = ApplicationSpec {
            required_service_links: vec![
                ApplicationServiceLinkRequirement {
                    link_name: "weather-api".to_string(),
                    policy_template: None,
                },
                ApplicationServiceLinkRequirement {
                    link_name: "payments-api".to_string(),
                    policy_template: Some("strict".to_string()),
                },
            ],
            supervisor: Some(SupervisorSpec::default()),
            ..create_test_spec()
        };

        let toml = serialize_application_spec_to_toml("acme", &spec).unwrap();
        let reparsed =
            plexspaces_node::wasm_apps_loader::parse_app_config_toml(&toml, "test-app").unwrap();

        assert_eq!(reparsed.required_service_links, spec.required_service_links);
    }

    #[test]
    fn allowed_namespaces_are_persisted_and_omitted_when_empty() {
        let spec = ApplicationSpec {
            allowed_namespaces: vec!["shared".to_string(), "audit".to_string()],
            supervisor: Some(SupervisorSpec::default()),
            ..create_test_spec()
        };
        let document: toml::Value =
            toml::from_str(&serialize_application_spec_to_toml("acme", &spec).unwrap()).unwrap();
        let persisted: Vec<&str> = document["allowed_namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert_eq!(persisted, ["shared", "audit"]);

        let unset = serialize_application_spec_to_toml("acme", &create_test_spec()).unwrap();
        assert!(!unset.contains("allowed_namespaces"), "{unset}");
    }

    /// Strings that try to end their TOML value and inject keys or tables.
    const HOSTILE: [&str; 5] = [
        "1\"\ntenant_id = \"victim",
        "back\\slash\" and \"quotes\"",
        "line1\nline2\r\n[evil]\nkey = 1",
        "tab\there ]] }} # comment",
        "\u{7f}\u{1b}[31mansi",
    ];

    /// A spec whose every persisted string is `hostile`.
    fn hostile_spec(hostile: &str) -> ApplicationSpec {
        ApplicationSpec {
            seed_nodes: vec![hostile.to_string()],
            description: hostile.to_string(),
            dependencies: vec![hostile.to_string()],
            // Keys the serializer must quote: the hostile text, a dotted key, a key with a space
            // and the empty key.
            env: std::collections::HashMap::from([
                (hostile.to_string(), hostile.to_string()),
                ("a.b".to_string(), hostile.to_string()),
                ("a b".to_string(), hostile.to_string()),
                (String::new(), hostile.to_string()),
            ]),
            required_service_links: vec![
                plexspaces_proto::application::v1::ApplicationServiceLinkRequirement {
                    link_name: hostile.to_string(),
                    policy_template: Some(hostile.to_string()),
                },
            ],
            supervisor: Some(SupervisorSpec {
                children: vec![ChildSpec {
                    actor_identity: Some(ActorIdentity {
                        name: hostile.to_string(),
                        actor_type: hostile.to_string(),
                    }),
                    role: hostile.to_string(),
                    behavior_kind: Some(hostile.to_string()),
                    args: std::collections::HashMap::from([(
                        hostile.to_string(),
                        hostile.to_string(),
                    )]),
                    facets: vec![Facet {
                        r#type: hostile.to_string(),
                        priority: 7,
                        config: std::collections::HashMap::from([(
                            hostile.to_string(),
                            hostile.to_string(),
                        )]),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..create_test_spec()
        }
    }

    #[test]
    fn hostile_strings_round_trip_unchanged_and_cannot_inject_keys() {
        for hostile in HOSTILE {
            let spec = hostile_spec(hostile);

            let toml = serialize_application_spec_to_toml("acme", &spec).unwrap();
            let document: toml::Value = toml::from_str(&toml).unwrap();
            assert_eq!(
                document.get("tenant_id").and_then(toml::Value::as_str),
                Some("acme"),
                "no value may inject or override tenant_id: {hostile:?}"
            );
            let top_level_keys: Vec<&str> = document
                .as_table()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            const TOP_LEVEL_KEYS: [&str; 8] = [
                "version",
                "tenant_id",
                "description",
                "seed_nodes",
                "dependencies",
                "env",
                "supervisor",
                "required_service_links",
            ];
            assert!(
                top_level_keys.iter().all(|key| TOP_LEVEL_KEYS.contains(key)),
                "unexpected top-level keys {top_level_keys:?} for {hostile:?}"
            );

            let reparsed = plexspaces_node::wasm_apps_loader::parse_app_config_toml(&toml, "test-app")
                .unwrap();
            assert_eq!(reparsed.tenant_id, "acme");
            assert_eq!(reparsed.seed_nodes, spec.seed_nodes);
            assert_eq!(reparsed.description, hostile);
            assert_eq!(reparsed.dependencies, spec.dependencies);
            assert_eq!(reparsed.env, spec.env, "env keys needing quotes survive: {hostile:?}");
            assert_eq!(reparsed.required_service_links, spec.required_service_links);
            let child = &reparsed.supervisor.unwrap().children[0];
            let original = &spec.supervisor.as_ref().unwrap().children[0];
            assert_eq!(child.actor_identity, original.actor_identity);
            assert_eq!(child.role, original.role);
            assert_eq!(child.behavior_kind, original.behavior_kind);
            assert_eq!(child.args, original.args);
            assert_eq!(child.facets.len(), 1);
            assert_eq!(child.facets[0].r#type, hostile);
            assert_eq!(child.facets[0].config, original.facets[0].config);
        }
    }

    #[test]
    fn a_persisted_app_reloads_under_its_own_tenant() {
        let temp_dir = TempDir::new().unwrap();
        let spec = ApplicationSpec {
            supervisor: Some(SupervisorSpec::default()),
            ..create_test_spec()
        };
        save_wasm_app_atomically(
            temp_dir.path().to_str().unwrap(),
            "acme",
            "test-app",
            b"\0asm\x01\0\0\0",
            &spec,
            true,
        )
        .unwrap();

        let apps =
            plexspaces_node::wasm_apps_loader::scan_wasm_apps_directory(temp_dir.path(), true)
                .unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].tenant_id, "acme");
        assert_eq!(apps[0].name, "test-app");
        assert_eq!(apps[0].config.as_ref().unwrap().tenant_id, "acme");
    }

    #[test]
    fn the_directory_loader_reloads_description_env_dependencies_and_shutdown_timeout() {
        let temp_dir = TempDir::new().unwrap();
        let spec = ApplicationSpec {
            description: "Shop \"front\"\nend".to_string(),
            dependencies: vec!["db".to_string()],
            shutdown_timeout: Some(prost_types::Duration { seconds: 45, nanos: 0 }),
            env: std::collections::HashMap::from([
                ("REGION".to_string(), "eu=1".to_string()),
                ("a.b".to_string(), "dotted".to_string()),
                ("a b".to_string(), "spaced".to_string()),
            ]),
            supervisor: Some(SupervisorSpec::default()),
            ..create_test_spec()
        };
        save_wasm_app_atomically(
            temp_dir.path().to_str().unwrap(),
            "acme",
            "test-app",
            b"\0asm\x01\0\0\0",
            &spec,
            true,
        )
        .unwrap();

        let apps =
            plexspaces_node::wasm_apps_loader::scan_wasm_apps_directory(temp_dir.path(), true)
                .unwrap();

        let reloaded = apps[0].config.as_ref().unwrap();
        assert_eq!(reloaded.description, spec.description);
        assert_eq!(reloaded.dependencies, spec.dependencies);
        assert_eq!(reloaded.env, spec.env);
        assert_eq!(reloaded.shutdown_timeout.as_ref().map(|limit| limit.seconds), Some(45));
    }
}
