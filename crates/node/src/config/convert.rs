// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Conversion from YAML intermediate representation to proto ReleaseSpec

use super::yaml::{JwtConfigYaml, MtlsConfigYaml, *};
use plexspaces_common::config_manager::{
    config_then_env, ENV_MTLS_CA_CERT, ENV_MTLS_CERT_DIR, ENV_MTLS_SERVER_CERT,
    ENV_MTLS_SERVER_KEY,
};
use plexspaces_common::release_config::{normalize_shutdown_config, MAX_SHUTDOWN_TIMEOUT_SECONDS};
use plexspaces_proto::application::v1::{ApplicationServiceLinkRequirement, ApplicationSpec};
use plexspaces_proto::channel::v1::ChannelProvider;
use plexspaces_proto::node::v1::{
    GrpcCompressionAlgorithm, GrpcCompressionConfig, GrpcCompressionMode, GrpcConfig, HealthConfig,
    MiddlewareConfig, NodeConfig, OutboundTransport, ReleaseSpec,
    RuntimeConfig, SecurityConfig, ServiceLinkConfig, ShutdownConfig,
};
use plexspaces_proto::security::v1::{
    JwtConfig, MtlsConfig, NamespaceList, OidcConfig, ServiceIdentity,
};
use plexspaces_proto::storage::v1::{
    BlobConfig, RedisBackendConfig, SharedDbConfig, SqliteBackendConfig, StorageProvider,
    StorageProviderConfig,
};
use std::collections::HashMap;

/// Convert YAML representation to proto ReleaseSpec
pub fn convert_yaml_to_proto(yaml: ReleaseYaml) -> Result<ReleaseSpec, String> {
    Ok(ReleaseSpec {
        name: yaml.name,
        version: yaml.version,
        description: yaml.description,
        node: Some(convert_node_config(yaml.node)),
        runtime: Some(convert_runtime_config(yaml.runtime)?),
        system_applications: yaml.system_applications,
        applications: yaml
            .applications
            .into_iter()
            .map(convert_application_config)
            .collect::<Result<_, _>>()?,
        env: yaml.env,
        shutdown: Some(convert_shutdown_config(yaml.shutdown)?),
    })
}

fn convert_node_config(yaml: NodeConfigYaml) -> NodeConfig {
    NodeConfig {
        id: yaml.id,
        listen_addr: yaml.listen_addr,
        cluster_seed_nodes: yaml.cluster_seed_nodes,
        cluster_name: String::new(), // Will be set from config if available
        max_connections: 100,
        heartbeat_interval_ms: 5000,
        clustering_enabled: true,
        grpc_connection_pool_size: 2,
        metadata: HashMap::new(),
        node_registry: None,
        grpc_address: String::new(),
        blob_http_port: yaml.blob_http_port,
    }
}

fn convert_runtime_config(yaml: RuntimeConfigYaml) -> Result<RuntimeConfig, String> {
    let storage_provider = |provider: Option<StorageProviderConfigYaml>| {
        provider.map(convert_storage_provider).transpose()
    };
    Ok(RuntimeConfig {
        grpc: Some(convert_grpc_config(yaml.grpc)?),
        health: Some(convert_health_config(yaml.health)),
        security: Some(convert_security_config(yaml.security)?),
        blob: yaml.blob.map(convert_blob_config),
        db: yaml.db.map(convert_shared_db_config),
        locks_provider: storage_provider(yaml.locks_provider)?,
        tuplespace_provider: storage_provider(yaml.tuplespace_provider)?,
        keyvalue_provider: storage_provider(yaml.keyvalue_provider)?,
        workflow_provider: storage_provider(yaml.workflow_provider)?,
        // Defaults (0 = unset) are filled and the values validated where the runner is built
        // (`plexspaces_workflow::RunnerConfig::from_proto`), so a YAML file and a programmatic
        // `RuntimeConfig` get the same treatment
        workflow_runner: yaml.workflow_runner.map(|runner| {
            plexspaces_proto::node::v1::WorkflowRunnerConfig {
                stale_threshold_seconds: runner.stale_threshold_seconds,
                scan_interval_seconds: runner.scan_interval_seconds,
                heartbeat_interval_seconds: runner.heartbeat_interval_seconds,
                max_concurrent_runs: runner.max_concurrent_runs,
                max_concurrent_resumes: runner.max_concurrent_resumes,
                drain_seconds: runner.drain_seconds,
                max_resume_attempts: runner.max_resume_attempts,
                resume_backoff_initial_seconds: runner.resume_backoff_initial_seconds,
                resume_backoff_max_seconds: runner.resume_backoff_max_seconds,
            }
        }),
        channel_provider: parse_channel_provider(&yaml.channel_provider),
        mailbox_provider: parse_channel_provider(&yaml.mailbox_provider),
        framework_info: None,       // Set at runtime
        base_dir: yaml.base_dir, // Set by config_manager::initialize if empty
        wasm_apps_directory: yaml.wasm_apps_directory, // Set by config_manager::initialize if empty
        save_wasm_apps: false, // Default: disabled (only for testing)
        default_virtual_actor_config: None, // Defaults applied in code when None (5m, pool 100, lazy)
        service_links: yaml
            .service_links
            .into_iter()
            .map(convert_service_link_config)
            .collect::<Result<Vec<_>, _>>()?,
        default_outbound_client_policy: None,
        outbound_policy_templates: std::collections::HashMap::new(),
        static_dirs: vec![], // Set by config_manager::initialize from PLEXSPACES_STATIC_DIRS
        metrics: plexspaces_common::metrics_config::convert_metrics_quantiles(
            yaml.metrics.quantiles,
        )?,
    })
}

/// Parse channel provider string to ChannelProvider enum value (as i32)
fn parse_channel_provider(provider: &Option<String>) -> i32 {
    let provider_str = match provider {
        Some(s) if !s.is_empty() => s.as_str(),
        _ => return ChannelProvider::ChannelProviderInMemory as i32,
    };

    match provider_str.to_uppercase().as_str() {
        "IN_MEMORY" | "MEMORY" => ChannelProvider::ChannelProviderInMemory as i32,
        "REDIS" => ChannelProvider::ChannelProviderRedis as i32,
        "KAFKA" => ChannelProvider::ChannelProviderKafka as i32,
        "NATS" => ChannelProvider::ChannelProviderNats as i32,
        "SQLITE" => ChannelProvider::ChannelProviderSqlite as i32,
        "POSTGRES" | "POSTGRESQL" => ChannelProvider::ChannelProviderPostgres as i32,
        "SQS" => ChannelProvider::ChannelProviderSqs as i32,
        "UDP" => ChannelProvider::ChannelProviderUdp as i32,
        "PROCESS_GROUP" => ChannelProvider::ChannelProviderProcessGroup as i32,
        _ => ChannelProvider::ChannelProviderInMemory as i32,
    }
}

fn convert_grpc_config(yaml: GrpcConfigYaml) -> Result<GrpcConfig, String> {
    Ok(GrpcConfig {
        enabled: yaml.enabled,
        address: yaml.address,
        max_connections: yaml.max_connections,
        keepalive_interval_seconds: yaml.keepalive_interval_seconds,
        middleware: yaml
            .middleware
            .into_iter()
            .map(|m| MiddlewareConfig {
                r#type: m.type_,
                enabled: m.enabled,
                config: m.config,
            })
            .collect(),
        compression: yaml.compression.map(convert_grpc_compression).transpose()?,
        cors_allowed_origins: yaml.cors_allowed_origins,
    })
}

fn convert_grpc_compression(yaml: GrpcCompressionYaml) -> Result<GrpcCompressionConfig, String> {
    let mode = match yaml.mode.trim().to_lowercase().as_str() {
        "" | "off" => GrpcCompressionMode::GrpcCompressionModeOff,
        "accept_only" => GrpcCompressionMode::GrpcCompressionModeAcceptOnly,
        "enabled" => GrpcCompressionMode::GrpcCompressionModeEnabled,
        other => {
            return Err(format!(
                "runtime.grpc.compression.mode '{other}' is not one of off, accept_only, enabled"
            ))
        }
    };
    let algorithm = match yaml.algorithm.trim().to_lowercase().as_str() {
        "" | "gzip" => GrpcCompressionAlgorithm::GrpcCompressionAlgorithmGzip,
        "zstd" => GrpcCompressionAlgorithm::GrpcCompressionAlgorithmZstd,
        other => {
            return Err(format!(
                "runtime.grpc.compression.algorithm '{other}' is not one of gzip, zstd"
            ))
        }
    };
    Ok(GrpcCompressionConfig {
        mode: mode as i32,
        algorithm: algorithm as i32,
    })
}

fn convert_health_config(yaml: HealthConfigYaml) -> HealthConfig {
    HealthConfig {
        heartbeat_interval_seconds: yaml.heartbeat_interval_seconds,
        heartbeat_timeout_seconds: yaml.heartbeat_timeout_seconds,
        registry_url: yaml.registry_url,
    }
}

fn convert_service_link_config(yaml: ServiceLinkConfigYaml) -> Result<ServiceLinkConfig, String> {
    let transport = match yaml.transport.trim().to_uppercase().as_str() {
        "" | "HTTP" | "OUTBOUND_TRANSPORT_HTTP" => OutboundTransport::OutboundTransportHttp as i32,
        "GRPC" | "OUTBOUND_TRANSPORT_GRPC" => OutboundTransport::OutboundTransportGrpc as i32,
        "CHANNEL" | "OUTBOUND_TRANSPORT_CHANNEL" => {
            OutboundTransport::OutboundTransportChannel as i32
        }
        "UNSPECIFIED" | "OUTBOUND_TRANSPORT_UNSPECIFIED" => {
            OutboundTransport::OutboundTransportUnspecified as i32
        }
        other => {
            return Err(format!(
                "runtime.service_links: unknown transport {other:?} (use HTTP, GRPC, or CHANNEL)"
            ));
        }
    };

    // A base_url is shown to tenant admins, so it holds no credential (see `service_link_url`).
    // The link is stored in its canonical form (see `canonical_service_link_base_url`).
    let base_url = plexspaces_common::canonical_service_link_base_url(&yaml.base_url)
        .map_err(|e| format!("runtime.service_links[{:?}].base_url: {e}", yaml.name))?;

    Ok(ServiceLinkConfig {
        name: yaml.name,
        transport,
        base_url,
        publish_to_registry: yaml.publish_to_registry,
        default_headers: yaml.default_headers,
        api_key_header_name: yaml.api_key_header_name,
        api_key_env_var: yaml.api_key_env_var,
        bearer_token_env_var: yaml.bearer_token_env_var,
        policy_template: yaml.policy_template,
        allowed_tenants: yaml.allowed_tenants,
    })
}

fn convert_security_config(yaml: SecurityConfigYaml) -> Result<SecurityConfig, String> {
    // JWT and mTLS may be given directly or under authn_config; the direct form wins. Both go
    // through the same conversion so the two locations cannot drift (a field-by-field copy of
    // the nested form is where defaults such as `auto_generate_key` diverge).
    let authn = yaml.authn_config.unwrap_or_default();
    let jwt = yaml.jwt.or(authn.jwt_config).map(convert_jwt_config);
    let mtls = yaml.mtls.or(authn.mtls_config).map(convert_mtls_config);

    Ok(SecurityConfig {
        service_identity: yaml.service_identity.map(convert_service_identity),
        mtls,
        jwt,
        disable_auth: yaml.disable_auth,
        oidc: yaml.oidc.map(convert_oidc_config).transpose()?,
        allow_insecure_node_transport: yaml.allow_insecure_node_transport,
        allow_unauthenticated_public_bind: yaml.allow_unauthenticated_public_bind,
    })
}

/// Empty client id, secret, discovery URL and redirect URI fall back to the
/// `PLEXSPACES_OIDC_*` environment variables, so secrets can stay out of the file.
///
/// Every `group_namespaces` list goes through the shared namespace-list validator, so a
/// malformed entry stops startup here instead of surfacing at the first login. Groups are
/// visited in sorted order so the error names the same group on every start, and the stored
/// lists are normalized.
fn convert_oidc_config(yaml: OidcConfigYaml) -> Result<OidcConfig, String> {
    let mut mappings: Vec<_> = yaml.group_namespaces.into_iter().collect();
    mappings.sort_by(|a, b| a.0.cmp(&b.0));
    let mut group_namespaces = HashMap::new();
    for (group, namespaces) in mappings {
        plexspaces_common::validate_namespace_entries(&namespaces).map_err(|e| {
            format!("runtime.security.oidc.group_namespaces[{group:?}]: {e}")
        })?;
        let namespaces = plexspaces_common::normalize_namespace_entries(&namespaces);
        group_namespaces.insert(group, NamespaceList { namespaces });
    }
    let or_env = |value: String, var: &str| {
        if value.is_empty() {
            std::env::var(var).unwrap_or_default()
        } else {
            value
        }
    };
    let redirect_uri = if yaml.redirect_uri.is_empty() {
        std::env::var("PLEXSPACES_OIDC_REDIRECT_URI")
            .unwrap_or_else(|_| "/api/v1/auth/oidc/callback".to_string())
    } else {
        yaml.redirect_uri
    };
    Ok(OidcConfig {
        enabled: yaml.enabled,
        discovery_url: or_env(yaml.discovery_url, "PLEXSPACES_OIDC_DISCOVERY_URL"),
        client_id: or_env(yaml.client_id, "PLEXSPACES_OIDC_CLIENT_ID"),
        client_secret: or_env(yaml.client_secret, "PLEXSPACES_OIDC_CLIENT_SECRET"),
        redirect_uri,
        scopes: yaml.scopes,
        tenant_claim: yaml.tenant_claim,
        admin_groups: yaml.admin_groups,
        default_tenant_id: yaml.default_tenant_id,
        group_namespaces,
    })
}

fn convert_service_identity(yaml: ServiceIdentityYaml) -> ServiceIdentity {
    ServiceIdentity {
        service_id: yaml.service_id,
        certificate: yaml.certificate.into_bytes(),
        private_key: yaml.private_key.into_bytes(),
        expires_at: None,
        allowed_services: vec![],
    }
}

fn convert_mtls_config(yaml: MtlsConfigYaml) -> MtlsConfig {
    // Design decision: the release file wins and the environment fills only what the file
    // leaves blank, exactly like the JWT key (`resolve_jwt_key_source`). Rejected alternative:
    // environment first, where a stale variable in the shell or image silently replaced the
    // paths a reviewed release file names.
    let cert_dir = match config_then_env(&yaml.cert_dir, ENV_MTLS_CERT_DIR) {
        dir if dir.is_empty() => "/app/certs".to_string(),
        dir => dir,
    };
    MtlsConfig {
        enable_mtls: yaml.enable_mtls,
        ca_certificate_path: config_then_env(&yaml.ca_certificate, ENV_MTLS_CA_CERT),
        server_certificate_path: config_then_env(&yaml.client_certificate, ENV_MTLS_SERVER_CERT),
        server_key_path: config_then_env(&yaml.client_private_key, ENV_MTLS_SERVER_KEY),
        auto_generate: yaml.auto_generate_certs,
        cert_dir,
        certificate_rotation_interval: None,
        trusted_services: vec![],
    }
}

fn convert_jwt_config(yaml: JwtConfigYaml) -> JwtConfig {
    let (private_key_pem, private_key_file) =
        plexspaces_common::resolve_jwt_key_source(&yaml.private_key_pem, &yaml.private_key_file);

    JwtConfig {
        enable_jwt: yaml.enable_jwt,
        issuer: yaml.issuer,
        jwks_url: yaml.jwks_url,
        allowed_audiences: yaml.allowed_audiences,
        private_key_pem,
        private_key_file,
        auto_generate_key: yaml.auto_generate_key,
    }
}

fn convert_application_config(yaml: ApplicationSpecYaml) -> Result<ApplicationSpec, String> {
    // Design decision: an unset (0) key stays unset in the spec instead of becoming a made-up
    // limit such as 30 s: the node then gives the application the rest of its grace period, so
    // the node's `grace_period_seconds` is the one knob unless an application needs less.
    // Rejected alternative: a per-application default, which silently overrode a longer grace.
    let shutdown_timeout = match yaml.shutdown_timeout_seconds {
        0 => None,
        seconds if seconds > MAX_SHUTDOWN_TIMEOUT_SECONDS => {
            return Err(format!(
                "application '{}': shutdown_timeout_seconds ({seconds}) exceeds the maximum of {MAX_SHUTDOWN_TIMEOUT_SECONDS} seconds",
                yaml.name
            ))
        }
        seconds => Some(prost_types::Duration {
            seconds: seconds as i64,
            nanos: 0,
        }),
    };

    // An unset (0) start timeout stays unset: the manager applies its default.
    let max_start = plexspaces_application::application_manager::MAX_START_TIMEOUT.as_secs();
    let start_timeout = match yaml.start_timeout_seconds {
        0 => None,
        seconds if seconds > max_start => {
            return Err(format!(
                "application '{}': start_timeout_seconds ({seconds}) exceeds the maximum of {max_start} seconds",
                yaml.name
            ))
        }
        seconds => Some(prost_types::Duration { seconds: seconds as i64, nanos: 0 }),
    };

    Ok(ApplicationSpec {
        name: yaml.name.clone(),
        tenant_id: String::new(),
        version: yaml.version,
        description: yaml.description,
        r#type: 0, // Default type
        dependencies: yaml.dependencies,
        env: std::collections::HashMap::new(),
        supervisor: None,
        enabled: yaml.enabled,
        auto_start: yaml.auto_start,
        shutdown_timeout,
        metadata: None,
        seed_nodes: vec![],
        required_service_links: yaml
            .required_service_links
            .into_iter()
            .map(|link| ApplicationServiceLinkRequirement {
                link_name: link.link_name,
                policy_template: link.policy_template,
            })
            .collect(),
        static_mount: String::new(),
        start_timeout,
    })
}

/// A zero is the default, an inconsistent block is a load error (see
/// [`normalize_shutdown_config`]); the spec the node receives is always normalised.
fn convert_shutdown_config(yaml: ShutdownConfigYaml) -> Result<ShutdownConfig, String> {
    normalize_shutdown_config(&ShutdownConfig {
        global_timeout_seconds: yaml.global_timeout_seconds,
        grace_period_seconds: yaml.grace_period_seconds,
        grpc_drain_timeout_seconds: yaml.grpc_drain_timeout_seconds,
    })
}

fn convert_blob_config(yaml: BlobConfigYaml) -> BlobConfig {
    BlobConfig {
        backend: yaml.backend,
        bucket: yaml.bucket,
        endpoint: yaml.endpoint,
        region: yaml.region,
        access_key_id: yaml.access_key_id,
        secret_access_key: yaml.secret_access_key,
        use_ssl: yaml.use_ssl,
        prefix: yaml.prefix,
        gcp_service_account_json: String::new(), // Not in YAML, set via env var
        azure_account_name: String::new(),       // Not in YAML, set via env var
        azure_account_key: String::new(),        // Not in YAML, set via env var
    }
}

fn convert_shared_db_config(yaml: SharedRelationalDbConfigYaml) -> SharedDbConfig {
    SharedDbConfig {
        connection_string: yaml.connection_string,
        pool_size: yaml.pool_size,
        auto_migrate: yaml.auto_migrate,
        migration_paths: yaml.migration_paths,
    }
}

fn convert_storage_provider(
    yaml: StorageProviderConfigYaml,
) -> Result<StorageProviderConfig, String> {
    use plexspaces_proto::storage::v1::storage_provider_config::Config;

    let provider = parse_storage_provider_type(&yaml.provider_type)?;
    let config = yaml
        .redis
        .map(|redis| convert_redis_config(redis).map(Config::Redis))
        .transpose()?
        .or_else(|| yaml.postgres.map(|db| Config::Postgres(convert_shared_db_config(db))))
        .or_else(|| yaml.sqlite.map(|db| Config::Sqlite(convert_sqlite_config(db))))
        .or_else(|| yaml.dynamodb.map(|db| Config::Dynamodb(convert_dynamodb_config(db))));

    Ok(StorageProviderConfig {
        provider: provider as i32,
        config,
    })
}

/// An omitted type means "unspecified" (the config block, if any, decides); an unrecognized
/// one is an error rather than a silent fallback.
fn parse_storage_provider_type(s: &str) -> Result<StorageProvider, String> {
    match s.to_uppercase().as_str() {
        "" => Ok(StorageProvider::StorageProviderUnspecified),
        "STORAGE_PROVIDER_SQLITE" | "SQLITE" => Ok(StorageProvider::StorageProviderSqlite),
        "STORAGE_PROVIDER_POSTGRES" | "POSTGRES" => Ok(StorageProvider::StorageProviderPostgres),
        "STORAGE_PROVIDER_REDIS" | "REDIS" => Ok(StorageProvider::StorageProviderRedis),
        "STORAGE_PROVIDER_DYNAMODB" | "DYNAMODB" => Ok(StorageProvider::StorageProviderDynamodb),
        other => Err(format!(
            "unknown storage provider type '{other}' (use sqlite, postgres, redis or dynamodb)"
        )),
    }
}

fn convert_redis_config(yaml: RedisBackendConfigYaml) -> Result<RedisBackendConfig, String> {
    let connect_timeout = yaml
        .connect_timeout
        .as_deref()
        .map(parse_duration)
        .transpose()
        .map_err(|e| format!("redis.connect_timeout: {e}"))?;
    Ok(RedisBackendConfig {
        url: yaml.url,
        pool_size: yaml.pool_size,
        key_prefix: yaml.key_prefix,
        connect_timeout,
        cluster_mode: yaml.cluster_mode,
    })
}

/// Parses `"500ms"`, `"5s"`, `"2m"` or `"1h"` into a proto duration.
fn parse_duration(text: &str) -> Result<prost_types::Duration, String> {
    let parsed = plexspaces_common::parse_duration(text)?;
    Ok(prost_types::Duration {
        seconds: i64::try_from(parsed.as_secs()).map_err(|_| format!("'{text}' is too large"))?,
        // subsec_nanos is always below 1_000_000_000, so it fits in i32.
        nanos: parsed.subsec_nanos() as i32,
    })
}

fn convert_sqlite_config(yaml: SqliteBackendConfigYaml) -> SqliteBackendConfig {
    SqliteBackendConfig {
        database_path: yaml.database_path,
        wal_mode: yaml.wal_mode,
        synchronous: "NORMAL".to_string(), // Default synchronous mode
    }
}

fn convert_dynamodb_config(
    yaml: DynamoDbBackendConfigYaml,
) -> plexspaces_proto::storage::v1::DynamoDbBackendConfig {
    plexspaces_proto::storage::v1::DynamoDbBackendConfig {
        region: yaml.region,
        table_prefix: yaml.table_prefix,
        endpoint_url: yaml.endpoint_url,
        access_key_id: yaml.access_key_id,
        secret_access_key: yaml.secret_access_key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_test_utils::env::EnvGuard;
    use serial_test::serial;

    #[test]
    fn convert_yaml_to_proto_preserves_service_links_and_requirements() {
        let release_yaml = ReleaseYaml {
            name: "my-cluster".to_string(),
            version: "1.0.0".to_string(),
            description: "test".to_string(),
            node: NodeConfigYaml {
                id: "node-1".to_string(),
                listen_addr: "0.0.0.0:8091".to_string(),
                cluster_seed_nodes: vec![],
                blob_http_port: 0,
            },
            runtime: RuntimeConfigYaml {
                grpc: GrpcConfigYaml::default(),
                health: HealthConfigYaml::default(),
                security: SecurityConfigYaml::default(),
                blob: None,
                db: None,
                locks_provider: None,
                tuplespace_provider: None,
                keyvalue_provider: None,
                workflow_provider: None,
                workflow_runner: None,
                channel_provider: None,
                mailbox_provider: None,
                base_dir: String::new(),
                wasm_apps_directory: String::new(),
                metrics: MetricsConfigYaml::default(),
                service_links: vec![ServiceLinkConfigYaml {
                    name: "weather-api".to_string(),
                    transport: "HTTP".to_string(),
                    base_url: "https://api.open-meteo.com".to_string(),
                    publish_to_registry: true,
                    default_headers: HashMap::new(),
                    api_key_header_name: None,
                    api_key_env_var: None,
                    bearer_token_env_var: None,
                    policy_template: None,
                    allowed_tenants: vec!["acme".to_string()],
                }],
            },
            system_applications: vec![],
            applications: vec![ApplicationSpecYaml {
                name: "weather".to_string(),
                version: "1.0.0".to_string(),
                description: "weather app".to_string(),
                enabled: true,
                auto_start: true,
                shutdown_timeout_seconds: 30,
                start_timeout_seconds: 0,
                dependencies: vec![],
                required_service_links: vec![ApplicationServiceLinkRequirementYaml {
                    link_name: "weather-api".to_string(),
                    policy_template: None,
                }],
            }],
            env: HashMap::new(),
            shutdown: ShutdownConfigYaml::default(),
        };

        let release = convert_yaml_to_proto(release_yaml).expect("convert release");
        let runtime = release.runtime.expect("runtime");

        assert_eq!(runtime.service_links.len(), 1);
        assert_eq!(runtime.service_links[0].name, "weather-api");
        assert_eq!(
            runtime.service_links[0].transport,
            OutboundTransport::OutboundTransportHttp as i32
        );
        assert_eq!(
            runtime.service_links[0].base_url,
            "https://api.open-meteo.com"
        );
        assert!(runtime.service_links[0].publish_to_registry);
        assert_eq!(runtime.service_links[0].allowed_tenants, vec!["acme".to_string()]);

        assert_eq!(release.applications.len(), 1);
        assert_eq!(release.applications[0].required_service_links.len(), 1);
        assert_eq!(
            release.applications[0].required_service_links[0].link_name,
            "weather-api"
        );
    }

    #[test]
    fn a_service_link_base_url_with_credentials_stops_the_load() {
        let link = |base_url: &str| ServiceLinkConfigYaml {
            name: "payments".to_string(),
            transport: "HTTP".to_string(),
            base_url: base_url.to_string(),
            publish_to_registry: false,
            default_headers: HashMap::new(),
            api_key_header_name: None,
            api_key_env_var: None,
            bearer_token_env_var: None,
            policy_template: None,
            allowed_tenants: vec![],
        };

        assert!(convert_service_link_config(link("https://api.example.com/v1")).is_ok());
        let secret_bearing_forms = [
            "https://user:pw@api.example.com",
            "https://api.example.com?key=1",
            "https:/u:p@h",
            "https:\\\\u:p@h",
            "//u:p@h",
            "u:p@h/x",
        ];
        for secret_bearing in secret_bearing_forms {
            let error = convert_service_link_config(link(secret_bearing)).unwrap_err();
            assert!(error.starts_with("runtime.service_links[\"payments\"].base_url:"), "{error}");
        }
    }

    fn release_yaml_with_metrics(metrics_block: &str) -> ReleaseYaml {
        let yaml = format!(
            "name: m\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  grpc:\n    enabled: true\n{metrics_block}"
        );
        serde_yaml::from_str(&yaml).expect("valid release yaml")
    }

    #[test]
    fn convert_yaml_to_proto_maps_metrics_quantiles() {
        let spec = convert_yaml_to_proto(release_yaml_with_metrics(
            "  metrics:\n    quantiles: [0.5, 0.99]\n",
        ))
        .unwrap();
        assert_eq!(spec.runtime.unwrap().metrics.unwrap().quantiles, vec![0.5, 0.99]);
    }

    #[test]
    fn security_yaml_maps_the_public_bind_opt_in_and_defaults_it_off() {
        let release = |security: &str| {
            let yaml = format!(
                "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n    disable_auth: true\n{security}"
            );
            convert_yaml_to_proto(serde_yaml::from_str(&yaml).expect("valid release yaml"))
                .unwrap()
                .runtime
                .unwrap()
                .security
                .unwrap()
        };

        assert!(!release("").allow_unauthenticated_public_bind);
        assert!(release("    allow_unauthenticated_public_bind: true\n").allow_unauthenticated_public_bind);
    }

    /// Converts a `runtime.security` block (indented by 4 spaces) to its proto.
    fn security_of(security: &str) -> SecurityConfig {
        let yaml = format!(
            "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n{security}"
        );
        convert_yaml_to_proto(serde_yaml::from_str(&yaml).expect("valid release yaml"))
            .unwrap()
            .runtime
            .unwrap()
            .security
            .unwrap()
    }

    const JWT_BODY: &str = "enable_jwt: true\nissuer: https://auth.example.com\njwks_url: https://auth.example.com/jwks\nallowed_audiences: [plexspaces-api]\nprivate_key_file: /keys/a.pem\nauto_generate_key: true\n";

    /// `body` indented under `parent` at `indent` spaces.
    fn nested(parent: &str, body: &str, indent: usize) -> String {
        let pad = " ".repeat(indent);
        let lines: String = body.lines().map(|l| format!("{pad}  {l}\n")).collect();
        format!("{pad}{parent}:\n{lines}")
    }

    #[test]
    fn jwt_key_fields_reach_the_spec_from_both_yaml_locations() {
        let jwt_of = |security: &str| security_of(security).jwt.expect("jwt section");

        let direct_pem = jwt_of("    jwt:\n      private_key_pem: inline-pem\n");
        assert_eq!(direct_pem.private_key_pem, "inline-pem");
        let direct_file = jwt_of("    jwt:\n      private_key_file: /keys/a.pem\n");
        assert_eq!(direct_file.private_key_file, "/keys/a.pem");

        let nested_pem = jwt_of(
            "    authn_config:\n      jwt_config:\n        private_key_pem: inline-pem\n",
        );
        assert_eq!(nested_pem.private_key_pem, "inline-pem");
        let nested_file = jwt_of(
            "    authn_config:\n      jwt_config:\n        private_key_file: /keys/a.pem\n",
        );
        assert_eq!(nested_file.private_key_file, "/keys/a.pem");
    }

    /// The spec carries exactly one key source, the one `JwtKeyPair::from_config` would use.
    #[test]
    fn a_pem_and_a_key_file_in_the_same_block_keep_only_the_pem() {
        let jwt = security_of(
            "    jwt:\n      private_key_pem: inline-pem\n      private_key_file: /keys/a.pem\n",
        )
        .jwt
        .unwrap();

        assert_eq!(jwt.private_key_pem, "inline-pem");
        assert_eq!(jwt.private_key_file, "");
    }

    /// Both locations go through one conversion, so every field, including the issuer and
    /// `auto_generate_key`, comes out identical.
    #[test]
    fn authn_config_jwt_converts_exactly_like_the_direct_jwt_block() {
        let direct = security_of(&nested("jwt", JWT_BODY, 4)).jwt.unwrap();
        let via_authn = security_of(&format!(
            "    authn_config:\n{}",
            nested("jwt_config", JWT_BODY, 6)
        ))
        .jwt
        .unwrap();

        assert_eq!(direct, via_authn);
        assert!(via_authn.auto_generate_key);
        assert_eq!(via_authn.allowed_audiences, vec!["plexspaces-api".to_string()]);
    }

    #[test]
    fn auto_generate_key_defaults_off_in_both_locations() {
        let body = "private_key_file: /keys/a.pem\n";
        let direct = security_of(&nested("jwt", body, 4)).jwt.unwrap();
        let via_authn = security_of(&format!(
            "    authn_config:\n{}",
            nested("jwt_config", body, 6)
        ))
        .jwt
        .unwrap();

        assert!(!direct.auto_generate_key);
        assert!(!via_authn.auto_generate_key);
    }

    /// Unsets the variables the mTLS, OIDC and JWT conversions fall back to, so a test sees only
    /// its YAML. Tests using it are `#[serial]`.
    fn clean_security_env() -> EnvGuard {
        let mut env = EnvGuard::new();
        for var in [
            "PLEXSPACES_MTLS_CA_CERT",
            "PLEXSPACES_MTLS_SERVER_CERT",
            "PLEXSPACES_MTLS_SERVER_KEY",
            "PLEXSPACES_MTLS_CERT_DIR",
            "PLEXSPACES_OIDC_DISCOVERY_URL",
            "PLEXSPACES_OIDC_CLIENT_ID",
            "PLEXSPACES_OIDC_CLIENT_SECRET",
            "PLEXSPACES_OIDC_REDIRECT_URI",
            "PLEXSPACES_JWT_PRIVATE_KEY",
            "PLEXSPACES_JWT_PRIVATE_KEY_FILE",
        ] {
            env.unset(var);
        }
        env
    }

    #[test]
    #[serial]
    fn mtls_yaml_paths_win_over_the_environment_which_only_fills_blanks() {
        let mut env = clean_security_env();
        env.set("PLEXSPACES_MTLS_CA_CERT", "/env/ca.crt")
            .set("PLEXSPACES_MTLS_SERVER_CERT", "/env/server.crt")
            .set("PLEXSPACES_MTLS_SERVER_KEY", "/env/server.key")
            .set("PLEXSPACES_MTLS_CERT_DIR", "/env/certs");

        let from_yaml = security_of(&nested(
            "mtls",
            "ca_certificate: /yaml/ca.crt\nclient_certificate: /yaml/server.crt\nclient_private_key: /yaml/server.key\ncert_dir: /yaml/certs\n",
            4,
        ))
        .mtls
        .unwrap();
        let blank_yaml = security_of(&nested("mtls", "enable_mtls: true\n", 4)).mtls.unwrap();

        assert_eq!(from_yaml.ca_certificate_path, "/yaml/ca.crt");
        assert_eq!(from_yaml.server_certificate_path, "/yaml/server.crt");
        assert_eq!(from_yaml.server_key_path, "/yaml/server.key");
        assert_eq!(from_yaml.cert_dir, "/yaml/certs");
        assert_eq!(blank_yaml.ca_certificate_path, "/env/ca.crt");
        assert_eq!(blank_yaml.server_certificate_path, "/env/server.crt");
        assert_eq!(blank_yaml.server_key_path, "/env/server.key");
        assert_eq!(blank_yaml.cert_dir, "/env/certs");
    }

    #[test]
    #[serial]
    fn mtls_cert_dir_defaults_when_neither_yaml_nor_environment_names_one() {
        let _env = clean_security_env();

        let mtls = security_of(&nested("mtls", "enable_mtls: true\n", 4)).mtls.unwrap();

        assert_eq!(mtls.cert_dir, "/app/certs");
        assert_eq!(mtls.ca_certificate_path, "");
    }

    #[test]
    #[serial]
    fn direct_jwt_and_mtls_blocks_win_over_authn_config() {
        let _env = clean_security_env();
        let security = security_of(&format!(
            "{}{}    authn_config:\n      jwt_config:\n        issuer: from-authn\n      mtls_config:\n        cert_dir: /authn/certs\n",
            nested("jwt", "issuer: direct\nprivate_key_file: /keys/a.pem\n", 4),
            nested("mtls", "cert_dir: /direct/certs\n", 4),
        ));

        assert_eq!(security.jwt.unwrap().issuer, "direct");
        assert_eq!(security.mtls.unwrap().cert_dir, "/direct/certs");
    }

    #[test]
    fn authn_config_mtls_converts_exactly_like_the_direct_mtls_block() {
        let body = "enable_mtls: true\nca_certificate: /c/ca.crt\nclient_certificate: /c/server.crt\nclient_private_key: /c/server.key\nauto_generate_certs: true\ncert_dir: /c\n";
        let direct = security_of(&nested("mtls", body, 4)).mtls.unwrap();
        let via_authn = security_of(&format!(
            "    authn_config:\n{}",
            nested("mtls_config", body, 6)
        ))
        .mtls
        .unwrap();

        assert_eq!(direct, via_authn);
        assert!(via_authn.auto_generate);
    }

    #[test]
    #[serial]
    fn oidc_block_keeps_explicit_values_and_defaults_the_redirect_uri() {
        let _env = clean_security_env();
        let oidc = security_of(
            "    oidc:\n      enabled: true\n      discovery_url: https://idp.example.com\n      client_id: id\n      client_secret: shh\n      scopes: [openid]\n      tenant_claim: org\n      admin_groups: [ops]\n      default_tenant_id: acme\n",
        )
        .oidc
        .unwrap();

        assert!(oidc.enabled);
        assert_eq!(oidc.discovery_url, "https://idp.example.com");
        assert_eq!((oidc.client_id.as_str(), oidc.client_secret.as_str()), ("id", "shh"));
        assert_eq!(oidc.redirect_uri, "/api/v1/auth/oidc/callback");
        assert_eq!(oidc.scopes, vec!["openid".to_string()]);
        assert_eq!(oidc.tenant_claim, "org");
        assert_eq!(oidc.admin_groups, vec!["ops".to_string()]);
        assert_eq!(oidc.default_tenant_id, "acme");
        assert!(oidc.group_namespaces.is_empty());
    }

    const OIDC_HEAD: &str = "    oidc:\n      enabled: true\n      group_namespaces:\n";

    #[test]
    #[serial]
    fn oidc_group_namespaces_are_mapped() {
        let _env = clean_security_env();
        let oidc = security_of(&format!("{OIDC_HEAD}        devs: [a, b]\n        ops: ['*']\n"))
            .oidc
            .unwrap();

        assert_eq!(oidc.group_namespaces["devs"].namespaces, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(oidc.group_namespaces["ops"].namespaces, vec!["*".to_string()]);
    }

    #[test]
    #[serial]
    fn oidc_group_namespaces_are_stored_normalized() {
        let _env = clean_security_env();
        let oidc = security_of(&format!("{OIDC_HEAD}        devs: [b, a, b]\n        ops: [x, '*']\n"))
            .oidc
            .unwrap();

        assert_eq!(oidc.group_namespaces["devs"].namespaces, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(oidc.group_namespaces["ops"].namespaces, vec!["*".to_string()]);
    }

    #[test]
    #[serial]
    fn oidc_group_namespaces_with_a_bad_entry_fail_the_config_load() {
        let _env = clean_security_env();
        for bad in ["[a/b]", "['']", "[a*]"] {
            let yaml = format!(
                "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n{OIDC_HEAD}        devs: {bad}\n"
            );
            let err = convert_yaml_to_proto(serde_yaml::from_str(&yaml).unwrap()).unwrap_err();
            assert!(
                err.contains("group_namespaces") && err.contains("invalid namespace entry"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    #[serial]
    fn oidc_group_namespaces_error_names_the_first_bad_group_in_sorted_order() {
        let _env = clean_security_env();
        let yaml = format!(
            "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n{OIDC_HEAD}        zeta: [a/b]\n        alpha: [c/d]\n        mid: [e/f]\n"
        );

        let err = convert_yaml_to_proto(serde_yaml::from_str(&yaml).unwrap()).unwrap_err();

        assert!(err.contains("\"alpha\""), "{err}");
    }

    #[test]
    fn jwt_yaml_rejects_unknown_keys() {
        for key in ["secret: s3cret", "algorithm: ES256", "disable_auth_for_testing: true"] {
            let yaml = format!(
                "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n    jwt:\n      {key}\n"
            );
            let err = serde_yaml::from_str::<ReleaseYaml>(&yaml).unwrap_err().to_string();
            let name = key.split(':').next().unwrap();
            assert!(err.contains("unknown field") && err.contains(name), "{err}");
        }
    }

    /// Options that were parsed and then ignored are rejected rather than looking honoured.
    #[test]
    fn security_yaml_rejects_the_removed_unread_options() {
        let rejected = [
            ("api_keys: []", "api_keys"),
            ("authz_config: {enabled: true}", "authz_config"),
            (
                "service_identity: {service_id: s, certificate: c, private_key: k, public_key: p}",
                "public_key",
            ),
        ];
        for (block, name) in rejected {
            let yaml = format!(
                "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n    {block}\n"
            );
            let err = serde_yaml::from_str::<ReleaseYaml>(&yaml).unwrap_err().to_string();
            assert!(err.contains("unknown field") && err.contains(name), "{err}");
        }
    }

    #[test]
    fn convert_yaml_to_proto_without_metrics_leaves_defaults() {
        let spec = convert_yaml_to_proto(release_yaml_with_metrics("")).unwrap();
        assert!(spec.runtime.unwrap().metrics.is_none());
    }

    #[test]
    fn convert_yaml_to_proto_rejects_out_of_range_quantile() {
        let err = convert_yaml_to_proto(release_yaml_with_metrics(
            "  metrics:\n    quantiles: [1.5]\n",
        ))
        .unwrap_err();
        assert!(err.contains("runtime.metrics.quantiles"), "{err}");
    }

    #[test]
    fn convert_yaml_to_proto_maps_tuplespace_provider() {
        let yaml = "  tuplespace_provider:\n    provider_type: redis\n    redis:\n      url: redis://cache:6379\n";
        let spec = convert_yaml_to_proto(release_yaml_with_metrics(yaml)).unwrap();
        let provider = spec.runtime.unwrap().tuplespace_provider.unwrap();
        assert_eq!(
            provider.provider,
            plexspaces_proto::storage::v1::StorageProvider::StorageProviderRedis as i32
        );
        assert!(matches!(
            provider.config,
            Some(plexspaces_proto::storage::v1::storage_provider_config::Config::Redis(redis))
                if redis.url == "redis://cache:6379"
        ));
    }

    #[test]
    fn convert_yaml_to_proto_rejects_unknown_storage_provider_type() {
        let yaml = "  tuplespace_provider:\n    provider_type: sqlte\n";
        let err = convert_yaml_to_proto(release_yaml_with_metrics(yaml)).unwrap_err();
        assert!(err.contains("unknown storage provider type 'SQLTE'"), "{err}");
    }

    #[test]
    fn convert_yaml_to_proto_rejects_unknown_service_link_transport() {
        let release_yaml = ReleaseYaml {
            name: "my-cluster".to_string(),
            version: "1.0.0".to_string(),
            description: "test".to_string(),
            node: NodeConfigYaml {
                id: "node-1".to_string(),
                listen_addr: "0.0.0.0:8091".to_string(),
                cluster_seed_nodes: vec![],
                blob_http_port: 0,
            },
            runtime: RuntimeConfigYaml {
                grpc: GrpcConfigYaml::default(),
                health: HealthConfigYaml::default(),
                security: SecurityConfigYaml::default(),
                blob: None,
                db: None,
                locks_provider: None,
                tuplespace_provider: None,
                keyvalue_provider: None,
                workflow_provider: None,
                workflow_runner: None,
                channel_provider: None,
                mailbox_provider: None,
                base_dir: String::new(),
                wasm_apps_directory: String::new(),
                metrics: MetricsConfigYaml::default(),
                service_links: vec![ServiceLinkConfigYaml {
                    name: "weather-api".to_string(),
                    transport: "SMTP".to_string(),
                    base_url: "https://api.open-meteo.com".to_string(),
                    publish_to_registry: false,
                    default_headers: HashMap::new(),
                    api_key_header_name: None,
                    api_key_env_var: None,
                    bearer_token_env_var: None,
                    policy_template: None,
                    allowed_tenants: vec![],
                }],
            },
            system_applications: vec![],
            applications: vec![],
            env: HashMap::new(),
            shutdown: ShutdownConfigYaml::default(),
        };

        let error = convert_yaml_to_proto(release_yaml).expect_err("invalid transport");
        assert!(error.contains("unknown transport"));
    }

    #[test]
    fn durations_parse_with_units_and_reject_garbage() {
        let d = parse_duration("1500ms").unwrap();
        assert_eq!((d.seconds, d.nanos), (1, 500_000_000));
        assert_eq!(parse_duration("2m").unwrap().seconds, 120);
        assert_eq!(parse_duration("1h").unwrap().seconds, 3600);
        for bad in ["5", "s", "5 parsecs", "-3s", ""] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn convert_yaml_to_proto_maps_keyvalue_provider() {
        let yaml = "  keyvalue_provider:\n    provider_type: dynamodb\n    dynamodb:\n      region: us-east-1\n";
        let spec = convert_yaml_to_proto(release_yaml_with_metrics(yaml)).unwrap();
        let provider = spec.runtime.unwrap().keyvalue_provider.unwrap();
        assert_eq!(
            provider.provider,
            plexspaces_proto::storage::v1::StorageProvider::StorageProviderDynamodb as i32
        );
    }

    #[test]
    fn convert_yaml_to_proto_maps_workflow_provider() {
        let yaml = "  workflow_provider:\n    provider_type: dynamodb\n    dynamodb:\n      region: us-east-1\n";
        let spec = convert_yaml_to_proto(release_yaml_with_metrics(yaml)).unwrap();
        let runtime = spec.runtime.unwrap();
        assert_eq!(
            runtime.workflow_provider.unwrap().provider,
            plexspaces_proto::storage::v1::StorageProvider::StorageProviderDynamodb as i32
        );
        assert!(runtime.keyvalue_provider.is_none());

        let unset = convert_yaml_to_proto(release_yaml_with_metrics("")).unwrap();
        assert!(unset.runtime.unwrap().workflow_provider.is_none());
    }

    #[test]
    fn convert_yaml_to_proto_maps_workflow_runner_and_leaves_defaults_unfilled() {
        let yaml = "  workflow_runner:\n    stale_threshold_seconds: 90\n    heartbeat_interval_seconds: 20\n    max_concurrent_resumes: 4\n    max_resume_attempts: 3\n    resume_backoff_initial_seconds: 30\n    resume_backoff_max_seconds: 600\n";
        let runner = convert_yaml_to_proto(release_yaml_with_metrics(yaml))
            .unwrap()
            .runtime
            .unwrap()
            .workflow_runner
            .unwrap();
        assert_eq!(runner.stale_threshold_seconds, 90);
        assert_eq!(runner.heartbeat_interval_seconds, 20);
        assert_eq!(runner.max_concurrent_resumes, 4);
        assert_eq!(
            (runner.max_resume_attempts, runner.resume_backoff_initial_seconds, runner.resume_backoff_max_seconds),
            (3, 30, 600)
        );
        // A key left out stays 0 = "use the default"
        assert_eq!(runner.scan_interval_seconds, 0);
        assert_eq!(runner.drain_seconds, 0);

        let unset = convert_yaml_to_proto(release_yaml_with_metrics("")).unwrap();
        assert!(unset.runtime.unwrap().workflow_runner.is_none());
    }

    fn grpc_compression_of(block: &str) -> Result<Option<GrpcCompressionConfig>, String> {
        let spec = convert_yaml_to_proto(release_yaml_with_metrics(block))?;
        Ok(spec.runtime.unwrap().grpc.unwrap().compression)
    }

    #[test]
    fn convert_yaml_to_proto_maps_grpc_compression() {
        assert_eq!(grpc_compression_of("").unwrap(), None);
        let config = grpc_compression_of("    compression:\n      mode: enabled\n      algorithm: ZSTD\n")
            .unwrap()
            .unwrap();
        assert_eq!(config.mode(), GrpcCompressionMode::GrpcCompressionModeEnabled);
        assert_eq!(config.algorithm(), GrpcCompressionAlgorithm::GrpcCompressionAlgorithmZstd);
        let config = grpc_compression_of("    compression:\n      mode: accept_only\n")
            .unwrap()
            .unwrap();
        assert_eq!(config.mode(), GrpcCompressionMode::GrpcCompressionModeAcceptOnly);
        assert_eq!(config.algorithm(), GrpcCompressionAlgorithm::GrpcCompressionAlgorithmGzip);
        let config = grpc_compression_of("    compression: {}\n").unwrap().unwrap();
        assert_eq!(config.mode(), GrpcCompressionMode::GrpcCompressionModeOff);
    }

    #[test]
    fn convert_yaml_to_proto_maps_cors_allowed_origins() {
        let origins = |block: &str| {
            convert_yaml_to_proto(release_yaml_with_metrics(block))
                .unwrap()
                .runtime
                .unwrap()
                .grpc
                .unwrap()
                .cors_allowed_origins
        };
        assert!(origins("").is_empty());
        assert_eq!(
            origins("    cors_allowed_origins:\n      - https://console.example.com\n"),
            vec!["https://console.example.com".to_string()]
        );
    }

    #[test]
    fn convert_yaml_to_proto_rejects_unknown_grpc_compression_values() {
        let mode = grpc_compression_of("    compression:\n      mode: brotli\n").unwrap_err();
        assert!(mode.contains("compression.mode"), "{mode}");
        let algorithm =
            grpc_compression_of("    compression:\n      mode: enabled\n      algorithm: brotli\n")
                .unwrap_err();
        assert!(algorithm.contains("compression.algorithm"), "{algorithm}");
    }

    /// Converts a release whose tail (after `runtime:`) is `tail`, which may hold the
    /// `shutdown:` block and `applications:`.
    fn release_with_tail(tail: &str) -> Result<ReleaseSpec, String> {
        let yaml = format!(
            "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  grpc:\n    enabled: true\n{tail}"
        );
        convert_yaml_to_proto(serde_yaml::from_str(&yaml).expect("valid release yaml"))
    }

    fn shutdown_limits(spec: &ReleaseSpec) -> (u64, u64, u64) {
        let shutdown = spec.shutdown.as_ref().expect("shutdown config");
        (
            shutdown.global_timeout_seconds,
            shutdown.grace_period_seconds,
            shutdown.grpc_drain_timeout_seconds,
        )
    }

    #[test]
    fn a_missing_shutdown_block_or_key_yields_the_defaults() {
        assert_eq!(shutdown_limits(&release_with_tail("").unwrap()), (30, 25, 10));
        assert_eq!(
            shutdown_limits(&release_with_tail("shutdown:\n  global_timeout_seconds: 40\n").unwrap()),
            (40, 25, 10)
        );
        assert_eq!(
            shutdown_limits(&release_with_tail("shutdown: {}\n").unwrap()),
            (30, 25, 10)
        );
    }

    #[test]
    fn explicit_and_zero_shutdown_values_are_converted() {
        let block = "shutdown:\n  global_timeout_seconds: 60\n  grace_period_seconds: 45\n  grpc_drain_timeout_seconds: 5\n";
        assert_eq!(shutdown_limits(&release_with_tail(block).unwrap()), (60, 45, 5));
        let zeros = "shutdown:\n  global_timeout_seconds: 0\n  grace_period_seconds: 0\n  grpc_drain_timeout_seconds: 0\n";
        assert_eq!(shutdown_limits(&release_with_tail(zeros).unwrap()), (30, 25, 10));
    }

    #[test]
    fn invalid_shutdown_values_are_rejected_naming_the_keys() {
        let inverted =
            release_with_tail("shutdown:\n  global_timeout_seconds: 20\n  grace_period_seconds: 21\n")
                .unwrap_err();
        assert!(inverted.contains("grace_period_seconds") && inverted.contains("global_timeout_seconds"), "{inverted}");
        let drain =
            release_with_tail("shutdown:\n  global_timeout_seconds: 20\n  grace_period_seconds: 5\n  grpc_drain_timeout_seconds: 30\n")
                .unwrap_err();
        assert!(drain.contains("grpc_drain_timeout_seconds"), "{drain}");
        let huge = release_with_tail("shutdown:\n  global_timeout_seconds: 7200\n").unwrap_err();
        assert!(huge.contains("global_timeout_seconds") && huge.contains("3600"), "{huge}");
    }

    #[test]
    fn an_unset_application_shutdown_timeout_stays_unset() {
        let apps = "applications:\n  - name: unset\n    version: 1.0.0\n  - name: zero\n    version: 1.0.0\n    shutdown_timeout_seconds: 0\n  - name: own\n    version: 1.0.0\n    shutdown_timeout_seconds: 7\n";
        let spec = release_with_tail(apps).unwrap();
        let seconds: Vec<_> = spec
            .applications
            .iter()
            .map(|app| app.shutdown_timeout.as_ref().map(|d| d.seconds))
            .collect();
        assert_eq!(seconds, vec![None, None, Some(7)]);
    }

    #[test]
    fn an_application_shutdown_timeout_above_the_maximum_is_rejected() {
        let apps = "applications:\n  - name: slow\n    version: 1.0.0\n    shutdown_timeout_seconds: 3601\n";
        let error = release_with_tail(apps).unwrap_err();
        assert!(error.contains("slow") && error.contains("shutdown_timeout_seconds"), "{error}");
    }

    #[test]
    fn an_application_start_timeout_is_converted_and_zero_stays_unset() {
        let apps = "applications:\n  - name: unset\n    version: 1.0.0\n  - name: zero\n    version: 1.0.0\n    start_timeout_seconds: 0\n  - name: own\n    version: 1.0.0\n    start_timeout_seconds: 120\n    dependencies: [unset]\n";
        let set = release_with_tail(apps).unwrap();
        let limits: Vec<_> = set
            .applications
            .iter()
            .map(|app| app.start_timeout.as_ref().map(|d| d.seconds))
            .collect();
        assert_eq!(limits, [None, None, Some(120)]);
        assert_eq!(set.applications[2].dependencies, ["unset"]);
    }

    #[test]
    fn an_application_start_timeout_above_the_maximum_is_rejected() {
        let apps = "applications:\n  - name: slow\n    version: 1.0.0\n    start_timeout_seconds: 3601\n";
        let error = release_with_tail(apps).unwrap_err();
        assert!(error.contains("slow") && error.contains("start_timeout_seconds"), "{error}");
    }
}
