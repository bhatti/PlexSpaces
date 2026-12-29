// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Conversion from YAML intermediate representation to proto ReleaseSpec

use super::yaml::{JwtConfigYaml, MtlsConfigYaml, *};
use plexspaces_common::config_manager::{
    config_then_env, ENV_MTLS_CA_CERT, ENV_MTLS_CERT_DIR, ENV_MTLS_SERVER_CERT, ENV_MTLS_SERVER_KEY,
};
use plexspaces_common::release_config::{normalize_shutdown_config, MAX_SHUTDOWN_TIMEOUT_SECONDS};
use plexspaces_proto::application::v1::{ApplicationServiceLinkRequirement, ApplicationSpec};
use plexspaces_proto::channel::v1::ChannelProvider;
use plexspaces_proto::node::v1::{
    BootstrapAdmin, GatewayConfig, ServiceProfile, ServicesConfig, GrpcCompressionAlgorithm, GrpcCompressionConfig, GrpcCompressionMode, GrpcConfig,
    GrpcRateLimitConfig, GrpcTracingConfig, HealthConfig, NodeConfig, OutboundTransport,
    ReleaseSpec, RuntimeConfig, SecurityConfig, ServiceLinkConfig, ShutdownConfig,
};
use plexspaces_proto::security::v1::{
    InboundTlsMode, JwtConfig, MtlsConfig, NamespaceList, OidcConfig, ServiceIdentity,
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
        node: Some(convert_node_config(yaml.node)?),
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

/// Largest value a limit of `node.supervision_limits` / `node.scheduling_limits` may take; the
/// tenant-facing bounds stay finite even when an operator mistypes one.
const MAX_TREE_DEPTH_LIMIT: u32 = 64;
const MAX_TREE_CHILDREN_LIMIT: u32 = 1_000_000;
const MAX_ATTEMPTS_LIMIT: u32 = 1000;
const MAX_SWEEP_LIMIT: u32 = 10_000;

/// `value` when it is at most `max`; otherwise an error naming the key.
fn within_limit(key: &str, value: u32, max: u32) -> Result<u32, String> {
    if value > max {
        return Err(format!("node.{key} is {value}, above the maximum {max}"));
    }
    Ok(value)
}

fn convert_node_config(yaml: NodeConfigYaml) -> Result<NodeConfig, String> {
    let supervision_limits = yaml
        .supervision_limits
        .map(|limits| {
            Ok::<_, String>(plexspaces_proto::node::v1::SupervisionLimits {
                max_tree_depth: within_limit(
                    "supervision_limits.max_tree_depth",
                    limits.max_tree_depth,
                    MAX_TREE_DEPTH_LIMIT,
                )?,
                max_tree_children: within_limit(
                    "supervision_limits.max_tree_children",
                    limits.max_tree_children,
                    MAX_TREE_CHILDREN_LIMIT,
                )?,
            })
        })
        .transpose()?;
    let scheduling_limits = yaml
        .scheduling_limits
        .map(|limits| {
            Ok::<_, String>(plexspaces_proto::node::v1::SchedulingLimits {
                max_attempts: within_limit(
                    "scheduling_limits.max_attempts",
                    limits.max_attempts,
                    MAX_ATTEMPTS_LIMIT,
                )?,
                sweep_limit: within_limit(
                    "scheduling_limits.sweep_limit",
                    limits.sweep_limit,
                    MAX_SWEEP_LIMIT,
                )?,
            })
        })
        .transpose()?;
    Ok(NodeConfig {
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
        max_thin_sessions_per_tenant: yaml.max_thin_sessions_per_tenant,
        max_thin_sessions: yaml.max_thin_sessions,
        actor_quota: yaml
            .actor_quota
            .map(|quota| plexspaces_proto::node::v1::ActorQuota {
                default_max_actors: quota.default_max_actors,
                tenant_overrides: quota.tenant_overrides,
            }),
        supervision_limits,
        scheduling_limits,
    })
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
                max_map_concurrency: runner.max_map_concurrency,
                max_map_items: runner.max_map_items,
                max_parallel_branches: runner.max_parallel_branches,
            }
        }),
        pools: convert_pool_templates(yaml.pools)?,
        pool_quota: yaml
            .pool_quota
            .map(|quota| plexspaces_proto::node::v1::PoolQuotaConfig {
                max_pools: quota.max_pools,
                max_workers: quota.max_workers,
            }),
        secrets: yaml.secrets.map(convert_secrets).transpose()?,
        outbox: yaml
            .outbox
            .map(|outbox| plexspaces_proto::node::v1::OutboxRuntimeConfig {
                enabled: outbox.enabled,
                poll_interval_ms: outbox.poll_interval_ms,
                idle_ceiling_ms: outbox.idle_ceiling_ms,
                batch_size: outbox.batch_size,
                max_destinations: outbox.max_destinations,
                ..Default::default()
            }),
        tasks: yaml
            .tasks
            .into_iter()
            .map(|queue| plexspaces_proto::node::v1::TaskQueueConfig {
                name: queue.name,
                pool_name: queue.pool_name,
                max_concurrency: queue.max_concurrency,
                durable: queue.durable,
                result_ttl_seconds: queue.result_ttl_seconds,
                visibility_timeout_seconds: queue.visibility_timeout_seconds,
                retry_policy: Some(plexspaces_proto::common::v1::RetryPolicy {
                    max_attempts: queue.max_attempts,
                    ..Default::default()
                }),
            })
            .collect(),
        task_quota: yaml
            .task_quota
            .map(|quota| plexspaces_proto::node::v1::TaskQuotaConfig {
                max_queues: quota.max_queues,
                max_pending: quota.max_pending,
            }),
        gateway: yaml.gateway.map(convert_gateway_config).transpose()?,
        services: yaml.services.map(convert_services_config).transpose()?,
        channel_provider: parse_channel_provider("channel_provider", &yaml.channel_provider)?,
        mailbox_provider: parse_channel_provider("mailbox_provider", &yaml.mailbox_provider)?,
        framework_info: None,                          // Set at runtime
        base_dir: yaml.base_dir,                       // Set by config_manager::initialize if empty
        wasm_apps_directory: yaml.wasm_apps_directory, // Set by config_manager::initialize if empty
        save_wasm_apps: false,                         // Default: disabled (only for testing)
        default_virtual_actor_config: None, // Defaults applied in code when None (5m, pool 10,000, lazy)
        service_links: yaml
            .service_links
            .into_iter()
            .map(convert_service_link_config)
            .collect::<Result<Vec<_>, _>>()?,
        default_outbound_client_policy: None,
        outbound_policy_templates: std::collections::HashMap::new(),
        static_dirs: vec![], // Set by config_manager::initialize from PLEXSPACES_STATIC_DIRS
        metrics: plexspaces_common::metrics_config::convert_metrics_config(
            yaml.metrics.quantiles,
            yaml.metrics.external_recorder,
        )?,
    })
}

/// Converts `runtime.secrets`, refusing what could never serve a secret: no provider or two, a
/// blank directory path, a tenant granted twice or a name the providers would not map.
fn convert_secrets(
    secrets: SecretsYaml,
) -> Result<plexspaces_proto::node::v1::SecretsConfig, String> {
    use plexspaces_proto::node::v1::{
        secrets_config::Provider, DirectorySecrets, EnvSecrets, SecretGrant,
    };
    let provider = match (secrets.env, secrets.directory) {
        (Some(env), None) => Provider::Env(EnvSecrets { prefix: env.prefix }),
        (None, Some(dir)) if !dir.path.trim().is_empty() => {
            Provider::Directory(DirectorySecrets { path: dir.path })
        }
        (None, Some(_)) => return Err("runtime.secrets.directory.path is required".into()),
        _ => return Err("runtime.secrets needs exactly one of env and directory".into()),
    };
    let mut tenants = std::collections::HashSet::new();
    let mut grants = Vec::new();
    for grant in secrets.grants {
        if grant.tenant_id.trim().is_empty() || !tenants.insert(grant.tenant_id.clone()) {
            return Err(format!(
                "runtime.secrets.grants tenant {:?} is blank or repeated",
                grant.tenant_id
            ));
        }
        let valid = plexspaces_common::secrets::is_valid_secret_name;
        if let Some(name) = grant.names.iter().find(|name| !valid(name)) {
            return Err(format!(
                "runtime.secrets.grants {}: name {name:?} must be 1..128 characters of \
                 [A-Za-z0-9._-] and not start with '.'",
                grant.tenant_id
            ));
        }
        grants.push(SecretGrant {
            tenant_id: grant.tenant_id,
            names: grant.names,
        });
    }
    Ok(plexspaces_proto::node::v1::SecretsConfig {
        provider: Some(provider),
        grants,
    })
}

/// Converts `runtime.pools`, refusing what could never create a pool: a blank or repeated name,
/// a blank behavior class or sizes that do not nest (`min <= initial <= max`, `max >= 1`).
fn convert_pool_templates(
    pools: Vec<PoolTemplateYaml>,
) -> Result<Vec<plexspaces_proto::node::v1::PoolTemplate>, String> {
    let mut seen = std::collections::HashSet::new();
    pools
        .into_iter()
        .map(|pool| {
            if pool.name.trim().is_empty() || !seen.insert(pool.name.clone()) {
                return Err(format!(
                    "runtime.pools name {:?} is blank or repeated",
                    pool.name
                ));
            }
            if pool.actor_type.trim().is_empty() {
                return Err(format!(
                    "runtime.pools {}: actor_type is required",
                    pool.name
                ));
            }
            let initial = pool.initial_size.unwrap_or(pool.min_size);
            if pool.max_size == 0 || pool.min_size > initial || initial > pool.max_size {
                return Err(format!(
                    "runtime.pools {}: sizes must satisfy min_size <= initial_size <= max_size \
                     and max_size >= 1",
                    pool.name
                ));
            }
            let seconds = |value: u32| {
                (value > 0).then(|| plexspaces_proto::prost_types::Duration {
                    seconds: i64::from(value),
                    nanos: 0,
                })
            };
            Ok(plexspaces_proto::node::v1::PoolTemplate {
                pool: Some(plexspaces_proto::pool::v1::PoolConfig {
                    name: pool.name,
                    min_size: pool.min_size,
                    max_size: pool.max_size,
                    initial_size: initial,
                    checkout_timeout: seconds(pool.checkout_timeout_seconds),
                    actor_config: Some(plexspaces_proto::pool::v1::ActorConfig {
                        actor_type: pool.actor_type,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            })
        })
        .collect()
}

/// Parse channel provider string to ChannelProvider enum value (as i32). An unset or empty
/// value is the in-memory provider; an unknown name is a config error (a typo must not silently
/// select a non-durable provider).
fn parse_channel_provider(key: &str, provider: &Option<String>) -> Result<i32, String> {
    let provider_str = match provider {
        Some(s) if !s.is_empty() => s.as_str(),
        _ => return Ok(ChannelProvider::ChannelProviderInMemory as i32),
    };

    let parsed = match provider_str.to_uppercase().as_str() {
        "IN_MEMORY" | "MEMORY" => ChannelProvider::ChannelProviderInMemory,
        "REDIS" => ChannelProvider::ChannelProviderRedis,
        "KAFKA" => ChannelProvider::ChannelProviderKafka,
        "NATS" => ChannelProvider::ChannelProviderNats,
        "SQLITE" => ChannelProvider::ChannelProviderSqlite,
        "POSTGRES" | "POSTGRESQL" => ChannelProvider::ChannelProviderPostgres,
        "SQS" => ChannelProvider::ChannelProviderSqs,
        "UDP" => ChannelProvider::ChannelProviderUdp,
        "PROCESS_GROUP" => ChannelProvider::ChannelProviderProcessGroup,
        other => {
            return Err(format!(
                "runtime.{key} '{other}' is not one of in_memory, redis, kafka, nats, sqlite, postgres, sqs, udp, process_group"
            ))
        }
    };
    Ok(parsed as i32)
}

fn convert_grpc_config(yaml: GrpcConfigYaml) -> Result<GrpcConfig, String> {
    Ok(GrpcConfig {
        enabled: yaml.enabled,
        address: yaml.address,
        max_connections: yaml.max_connections,
        keepalive_interval_seconds: yaml.keepalive_interval_seconds,
        rate_limit: yaml.rate_limit.map(convert_grpc_rate_limit).transpose()?,
        compression: yaml.compression.map(convert_grpc_compression).transpose()?,
        cors_allowed_origins: yaml.cors_allowed_origins,
        served_hosts: convert_served_hosts(yaml.served_hosts)?,
        tcp_backlog: yaml.tcp_backlog,
        tracing: yaml.tracing.map(convert_grpc_tracing).transpose()?,
    })
}

// A served host is compared with the `Host` header, so an entry with a scheme, path or blank
// would never match and would silently leave the operator's page refused: refuse at load.
fn convert_served_hosts(hosts: Vec<String>) -> Result<Vec<String>, String> {
    hosts
        .into_iter()
        .map(|host| {
            let invalid =
                |why: &str| format!("runtime.grpc.served_hosts entry {host:?} is invalid: {why}");
            if host.is_empty() {
                Err(invalid("empty"))
            } else if host.contains(char::is_whitespace) {
                Err(invalid("contains whitespace"))
            } else if host.contains("://") {
                Err(invalid("remove the scheme, use host[:port]"))
            } else if host.contains(['/', '?', '#', '@']) {
                Err(invalid("must be host[:port] without a path or user info"))
            } else {
                Ok(host.to_ascii_lowercase())
            }
        })
        .collect()
}

// A limit that admits nothing, or never refills, would lock every tenant out: refuse at load.
fn convert_grpc_rate_limit(yaml: GrpcRateLimitYaml) -> Result<GrpcRateLimitConfig, String> {
    if !yaml.requests_per_second.is_finite() || yaml.requests_per_second <= 0.0 {
        return Err("runtime.grpc.rate_limit.requests_per_second must be greater than 0".into());
    }
    if yaml.burst < 1 {
        return Err("runtime.grpc.rate_limit.burst must be at least 1".into());
    }
    Ok(GrpcRateLimitConfig {
        requests_per_second: yaml.requests_per_second,
        burst: yaml.burst,
        max_tenants: yaml.max_tenants,
    })
}

fn convert_grpc_tracing(yaml: GrpcTracingYaml) -> Result<GrpcTracingConfig, String> {
    if yaml.otlp_endpoint.trim().is_empty() {
        return Err("runtime.grpc.tracing.otlp_endpoint is required".into());
    }
    if !(0.0..=1.0).contains(&yaml.sampling_rate) {
        return Err("runtime.grpc.tracing.sampling_rate must be between 0.0 and 1.0".into());
    }
    Ok(GrpcTracingConfig {
        otlp_endpoint: yaml.otlp_endpoint,
        service_name: yaml.service_name,
        sampling_rate: yaml.sampling_rate,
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
        optional_credential: yaml.optional_credential,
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
        trusted_proxies: yaml.trusted_proxies,
        application_seed_node_allowlist: yaml.application_seed_node_allowlist,
        bootstrap_admin: yaml.bootstrap_admin.map(|admin| BootstrapAdmin {
            email: admin.email,
            tenant_id: admin.tenant_id,
        }),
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
        plexspaces_common::validate_namespace_entries(&namespaces)
            .map_err(|e| format!("runtime.security.oidc.group_namespaces[{group:?}]: {e}"))?;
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
    let discovery_url = or_env(yaml.discovery_url, "PLEXSPACES_OIDC_DISCOVERY_URL");
    let client_id = or_env(yaml.client_id, "PLEXSPACES_OIDC_CLIENT_ID");
    // An enabled login that cannot work must stop the start, like every other typed block: a
    // node that quietly comes up without SSO leaves users locked out with nothing to read.
    if yaml.enabled && (discovery_url.is_empty() || client_id.is_empty()) {
        return Err(
            "runtime.security.oidc is enabled but discovery_url or client_id is empty (set them \
             in the file or in PLEXSPACES_OIDC_DISCOVERY_URL / PLEXSPACES_OIDC_CLIENT_ID)"
                .to_string(),
        );
    }
    Ok(OidcConfig {
        enabled: yaml.enabled,
        discovery_url,
        client_id,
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
    let inbound_tls_mode = match yaml.inbound_tls {
        InboundTlsYaml::Off => InboundTlsMode::InboundTlsModeOff,
        InboundTlsYaml::Tls => InboundTlsMode::InboundTlsModeTls,
        InboundTlsYaml::Mtls => InboundTlsMode::InboundTlsModeMtls,
    };
    MtlsConfig {
        enable_mtls: yaml.enable_mtls,
        ca_certificate_path: config_then_env(&yaml.ca_certificate, ENV_MTLS_CA_CERT),
        server_certificate_path: config_then_env(&yaml.client_certificate, ENV_MTLS_SERVER_CERT),
        server_key_path: config_then_env(&yaml.client_private_key, ENV_MTLS_SERVER_KEY),
        auto_generate: yaml.auto_generate_certs,
        cert_dir,
        certificate_rotation_interval: (yaml.inbound_tls_reload_interval_seconds > 0).then(|| {
            prost_types::Duration {
                seconds: i64::from(yaml.inbound_tls_reload_interval_seconds),
                nanos: 0,
            }
        }),
        trusted_services: vec![],
        inbound_tls_mode: inbound_tls_mode as i32,
        crl_paths: yaml.inbound_tls_crl_paths,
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

    // system-scope: a release-file application is operator-owned, so any namespace of its tenant
    // may be named; only the syntax is checked here.
    plexspaces_common::validate_explicit_namespaces(&yaml.allowed_namespaces)
        .map_err(|e| format!("application '{}': allowed_namespaces: {e}", yaml.name))?;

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
        allowed_namespaces: yaml.allowed_namespaces,
        static_mount: String::new(),
        start_timeout,
        // Out-of-range seconds are refused where the manager registers the application.
        restart_policy: yaml.restart_policy.map(|policy| {
            let seconds = |s: u64| {
                Some(prost_types::Duration {
                    seconds: s as i64,
                    nanos: 0,
                })
            };
            plexspaces_proto::application::v1::ApplicationRestartPolicy {
                max_restarts: policy.max_restarts,
                window: seconds(policy.window_seconds),
                backoff: seconds(policy.backoff_seconds),
            }
        }),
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
        expiry_sweep_interval_seconds: yaml.expiry_sweep_interval_seconds,
        expiry_sweep_batch_size: yaml.expiry_sweep_batch_size,
        expiry_sweep_jitter_percent: yaml.expiry_sweep_jitter_percent,
    }
}

fn convert_shared_db_config(yaml: SharedRelationalDbConfigYaml) -> SharedDbConfig {
    SharedDbConfig {
        connection_string: yaml.connection_string,
        pool_size: yaml.pool_size,
        auto_migrate: yaml.auto_migrate,
        migration_paths: yaml.migration_paths,
        schema: yaml.schema,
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
        .or_else(|| {
            yaml.postgres
                .map(|db| Config::Postgres(convert_shared_db_config(db)))
        })
        .or_else(|| {
            yaml.sqlite
                .map(|db| Config::Sqlite(convert_sqlite_config(db)))
        })
        .or_else(|| {
            yaml.dynamodb
                .map(|db| Config::Dynamodb(convert_dynamodb_config(db)))
        });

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

fn convert_gateway_config(yaml: GatewayYaml) -> Result<GatewayConfig, String> {
    let delay = |name: &str, text: Option<String>| {
        text.as_deref()
            .map(parse_duration)
            .transpose()
            .map_err(|e| format!("gateway.{name}: {e}"))
    };
    Ok(GatewayConfig {
        ws_url: yaml.ws_url,
        jwt_token_file: yaml.jwt_token_file,
        tenant_id: yaml.tenant_id,
        reconnect_initial_delay: delay("reconnect_initial_delay", yaml.reconnect_initial_delay)?,
        reconnect_max_delay: delay("reconnect_max_delay", yaml.reconnect_max_delay)?,
        metrics_report_interval: delay("metrics_report_interval", yaml.metrics_report_interval)?,
    })
}

fn convert_services_config(yaml: ServicesYaml) -> Result<ServicesConfig, String> {
    let profile = match yaml.profile.as_deref() {
        None | Some("full") => ServiceProfile::ServiceProfileFull,
        Some("thin_worker") => ServiceProfile::ServiceProfileThinWorker,
        Some(other) => {
            return Err(format!(
                "services.profile: '{other}' is not 'full' or 'thin_worker'"
            ))
        }
    };
    Ok(ServicesConfig {
        profile: profile as i32,
        listener: yaml.listener,
        swim: yaml.swim,
        blob: yaml.blob,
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
                max_thin_sessions_per_tenant: 0,
                max_thin_sessions: 0,
                actor_quota: None,
                supervision_limits: None,
                scheduling_limits: None,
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
                pools: vec![],
                pool_quota: None,
                outbox: None,
                tasks: vec![],
                task_quota: None,
                gateway: None,
                services: None,
                secrets: None,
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
                    optional_credential: false,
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
                allowed_namespaces: vec!["shared".to_string()],
                restart_policy: None,
            }],
            env: HashMap::new(),
            shutdown: ShutdownConfigYaml::default(),
        };

        let release = convert_yaml_to_proto(release_yaml).expect("convert release");
        assert_eq!(
            release.applications[0].allowed_namespaces,
            vec!["shared".to_string()]
        );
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
        assert_eq!(
            runtime.service_links[0].allowed_tenants,
            vec!["acme".to_string()]
        );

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
            optional_credential: false,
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
            assert!(
                error.starts_with("runtime.service_links[\"payments\"].base_url:"),
                "{error}"
            );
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
        assert_eq!(
            spec.runtime.unwrap().metrics.unwrap().quantiles,
            vec![0.5, 0.99]
        );
    }

    #[test]
    fn actor_quota_yaml_maps_the_default_and_the_overrides_and_is_absent_by_default() {
        let release = |quota: &str| {
            let yaml = format!("name: q\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\n{quota}runtime:\n  grpc:\n    enabled: true\n");
            convert_yaml_to_proto(serde_yaml::from_str(&yaml).expect("valid release yaml"))
                .unwrap()
                .node
                .unwrap()
        };

        let quota = release(
            "  actor_quota:\n    default_max_actors: 50\n    tenant_overrides:\n      big: 500\n",
        )
        .actor_quota
        .expect("a quota");

        assert_eq!(quota.default_max_actors, 50);
        assert_eq!(quota.tenant_overrides.get("big"), Some(&500));
        assert!(release("").actor_quota.is_none());
    }

    #[test]
    fn supervision_limits_yaml_maps_both_bounds_and_is_absent_by_default() {
        let release = |limits: &str| {
            let yaml = format!("name: q\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\n{limits}runtime:\n  grpc:\n    enabled: true\n");
            convert_yaml_to_proto(serde_yaml::from_str(&yaml).expect("valid release yaml"))
                .unwrap()
                .node
                .unwrap()
        };

        let limits =
            release("  supervision_limits:\n    max_tree_depth: 3\n    max_tree_children: 40\n")
                .supervision_limits
                .expect("limits");

        assert_eq!((limits.max_tree_depth, limits.max_tree_children), (3, 40));
        assert!(release("").supervision_limits.is_none());
    }

    #[test]
    fn a_limit_above_its_maximum_is_a_configuration_error_and_the_maximum_is_accepted() {
        let release = |limits: &str| {
            let yaml = format!("name: q\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\n{limits}runtime:\n  grpc:\n    enabled: true\n");
            convert_yaml_to_proto(serde_yaml::from_str(&yaml).expect("valid release yaml"))
        };
        for (block, key, max) in [
            ("supervision_limits", "max_tree_depth", 64),
            ("supervision_limits", "max_tree_children", 1_000_000),
            ("scheduling_limits", "max_attempts", 1000),
            ("scheduling_limits", "sweep_limit", 10_000),
        ] {
            let at_max = format!("  {block}:\n    {key}: {max}\n");
            assert!(release(&at_max).is_ok(), "{key} = {max} is the maximum");
            let above = format!("  {block}:\n    {key}: {}\n", max + 1);
            let message = release(&above).expect_err("above the maximum must be refused");
            assert!(
                message.contains(&format!("node.{block}.{key}")),
                "{message}"
            );
            assert!(message.contains(&format!("maximum {max}")), "{message}");
        }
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
        assert!(
            release("    allow_unauthenticated_public_bind: true\n")
                .allow_unauthenticated_public_bind
        );
    }

    #[test]
    fn security_yaml_maps_trusted_proxies_and_defaults_them_empty() {
        let none = security_of("    disable_auth: true\n");
        assert!(none.trusted_proxies.is_empty());
        let some = security_of("    trusted_proxies: ['10.0.0.0/8', '192.0.2.7']\n");
        assert_eq!(some.trusted_proxies, vec!["10.0.0.0/8", "192.0.2.7"]);
    }

    #[test]
    fn security_yaml_maps_the_seed_node_allowlist_and_defaults_it_empty() {
        assert!(security_of("    disable_auth: true\n")
            .application_seed_node_allowlist
            .is_empty());
        let some = security_of("    application_seed_node_allowlist: ['localhost:8091']\n");
        assert_eq!(some.application_seed_node_allowlist, vec!["localhost:8091"]);
    }

    #[test]
    fn security_yaml_maps_the_bootstrap_admin_and_refuses_unknown_keys() {
        assert!(security_of("    disable_auth: true\n").bootstrap_admin.is_none());
        let admin = security_of("    bootstrap_admin:\n      email: ops@example.com\n      tenant_id: acme\n")
            .bootstrap_admin
            .unwrap();
        assert_eq!((admin.email.as_str(), admin.tenant_id.as_str()), ("ops@example.com", "acme"));
        let typo = "    bootstrap_admin:\n      email: ops@example.com\n      tenant: acme\n";
        let yaml = format!(
            "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n{typo}"
        );
        assert!(serde_yaml::from_str::<ReleaseYaml>(&yaml).is_err());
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

        let nested_pem =
            jwt_of("    authn_config:\n      jwt_config:\n        private_key_pem: inline-pem\n");
        assert_eq!(nested_pem.private_key_pem, "inline-pem");
        let nested_file =
            jwt_of("    authn_config:\n      jwt_config:\n        private_key_file: /keys/a.pem\n");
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
        assert_eq!(
            via_authn.allowed_audiences,
            vec!["plexspaces-api".to_string()]
        );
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
        let blank_yaml = security_of(&nested("mtls", "enable_mtls: true\n", 4))
            .mtls
            .unwrap();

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

        let mtls = security_of(&nested("mtls", "enable_mtls: true\n", 4))
            .mtls
            .unwrap();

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
        assert_eq!(
            (oidc.client_id.as_str(), oidc.client_secret.as_str()),
            ("id", "shh")
        );
        assert_eq!(oidc.redirect_uri, "/api/v1/auth/oidc/callback");
        assert_eq!(oidc.scopes, vec!["openid".to_string()]);
        assert_eq!(oidc.tenant_claim, "org");
        assert_eq!(oidc.admin_groups, vec!["ops".to_string()]);
        assert_eq!(oidc.default_tenant_id, "acme");
        assert!(oidc.group_namespaces.is_empty());
    }

    #[test]
    #[serial]
    fn an_enabled_oidc_login_without_discovery_url_or_client_id_fails_the_config_load() {
        let _env = clean_security_env();
        for block in [
            "    oidc:\n      enabled: true\n",
            "    oidc:\n      enabled: true\n      discovery_url: https://idp.example.com\n",
            "    oidc:\n      enabled: true\n      client_id: id\n",
        ] {
            let yaml = format!(
                "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n{block}"
            );
            let err = convert_yaml_to_proto(serde_yaml::from_str(&yaml).unwrap()).unwrap_err();
            assert!(err.contains("discovery_url or client_id"), "{block}: {err}");
        }
        // Disabled stays valid without them.
        security_of("    oidc:\n      enabled: false\n");
    }

    const OIDC_HEAD: &str = "    oidc:\n      enabled: true\n      discovery_url: https://idp.example.com\n      client_id: id\n      group_namespaces:\n";

    #[test]
    #[serial]
    fn oidc_group_namespaces_are_mapped() {
        let _env = clean_security_env();
        let oidc = security_of(&format!(
            "{OIDC_HEAD}        devs: [a, b]\n        ops: ['*']\n"
        ))
        .oidc
        .unwrap();

        assert_eq!(
            oidc.group_namespaces["devs"].namespaces,
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            oidc.group_namespaces["ops"].namespaces,
            vec!["*".to_string()]
        );
    }

    #[test]
    #[serial]
    fn oidc_group_namespaces_are_stored_normalized() {
        let _env = clean_security_env();
        let oidc = security_of(&format!(
            "{OIDC_HEAD}        devs: [b, a, b]\n        ops: [x, '*']\n"
        ))
        .oidc
        .unwrap();

        assert_eq!(
            oidc.group_namespaces["devs"].namespaces,
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            oidc.group_namespaces["ops"].namespaces,
            vec!["*".to_string()]
        );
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
    fn an_application_with_a_wildcard_or_bad_extra_namespace_fails_the_config_load() {
        for bad in ["['*']", "['']", "['a/b']"] {
            let yaml = format!(
                "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime: {{}}\napplications:\n  - name: app\n    version: 1.0.0\n    allowed_namespaces: {bad}\n"
            );
            let err = convert_yaml_to_proto(serde_yaml::from_str(&yaml).unwrap()).unwrap_err();
            assert!(err.contains("allowed_namespaces"), "{bad}: {err}");
        }
    }

    #[test]
    fn jwt_yaml_rejects_unknown_keys() {
        for key in [
            "secret: s3cret",
            "algorithm: ES256",
            "disable_auth_for_testing: true",
        ] {
            let yaml = format!(
                "name: s\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  security:\n    jwt:\n      {key}\n"
            );
            let err = serde_yaml::from_str::<ReleaseYaml>(&yaml)
                .unwrap_err()
                .to_string();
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
            let err = serde_yaml::from_str::<ReleaseYaml>(&yaml)
                .unwrap_err()
                .to_string();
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
        assert!(
            err.contains("unknown storage provider type 'SQLTE'"),
            "{err}"
        );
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
                max_thin_sessions_per_tenant: 0,
                max_thin_sessions: 0,
                actor_quota: None,
                supervision_limits: None,
                scheduling_limits: None,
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
                pools: vec![],
                pool_quota: None,
                outbox: None,
                tasks: vec![],
                task_quota: None,
                gateway: None,
                services: None,
                secrets: None,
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
                    optional_credential: false,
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
        for (bad, reason) in [
            ("5", "needs a unit"),
            ("s", "does not start with a whole number"),
            ("5 parsecs", "unknown unit"),
            ("-3s", "does not start with a whole number"),
            ("", "needs a unit"),
        ] {
            let error = parse_duration(bad).unwrap_err();
            assert!(error.contains(reason), "{bad}: {error}");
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
        let yaml = "  workflow_runner:\n    stale_threshold_seconds: 90\n    heartbeat_interval_seconds: 20\n    max_concurrent_resumes: 4\n    max_resume_attempts: 3\n    resume_backoff_initial_seconds: 30\n    resume_backoff_max_seconds: 600\n    max_map_items: 50\n    max_parallel_branches: 8\n";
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
            (
                runner.max_resume_attempts,
                runner.resume_backoff_initial_seconds,
                runner.resume_backoff_max_seconds
            ),
            (3, 30, 600)
        );
        assert_eq!(
            (runner.max_map_items, runner.max_parallel_branches),
            (50, 8)
        );
        // A key left out stays 0 = "use the default"
        assert_eq!(runner.max_map_concurrency, 0);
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
        let config =
            grpc_compression_of("    compression:\n      mode: enabled\n      algorithm: ZSTD\n")
                .unwrap()
                .unwrap();
        assert_eq!(
            config.mode(),
            GrpcCompressionMode::GrpcCompressionModeEnabled
        );
        assert_eq!(
            config.algorithm(),
            GrpcCompressionAlgorithm::GrpcCompressionAlgorithmZstd
        );
        let config = grpc_compression_of("    compression:\n      mode: accept_only\n")
            .unwrap()
            .unwrap();
        assert_eq!(
            config.mode(),
            GrpcCompressionMode::GrpcCompressionModeAcceptOnly
        );
        assert_eq!(
            config.algorithm(),
            GrpcCompressionAlgorithm::GrpcCompressionAlgorithmGzip
        );
        let config = grpc_compression_of("    compression: {}\n")
            .unwrap()
            .unwrap();
        assert_eq!(config.mode(), GrpcCompressionMode::GrpcCompressionModeOff);
    }

    fn grpc_of(block: &str) -> Result<GrpcConfig, String> {
        Ok(convert_yaml_to_proto(release_yaml_with_metrics(block))?
            .runtime
            .unwrap()
            .grpc
            .unwrap())
    }

    #[test]
    fn convert_yaml_to_proto_maps_grpc_rate_limit_and_tracing() {
        let unset = grpc_of("").unwrap();
        assert_eq!((unset.rate_limit, unset.tracing), (None, None));
        let grpc = grpc_of(
            "    rate_limit:\n      requests_per_second: 50.5\n      burst: 100\n      max_tenants: 7\n\
             \x20   tracing:\n      otlp_endpoint: http://otel:4317\n      sampling_rate: 0.25\n",
        )
        .unwrap();
        let limit = grpc.rate_limit.unwrap();
        assert_eq!(
            (limit.requests_per_second, limit.burst, limit.max_tenants),
            (50.5, 100, 7)
        );
        let tracing = grpc.tracing.unwrap();
        assert_eq!(tracing.otlp_endpoint, "http://otel:4317");
        assert_eq!(
            (tracing.service_name.as_str(), tracing.sampling_rate),
            ("", 0.25)
        );
    }

    #[test]
    fn convert_yaml_to_proto_rejects_unusable_rate_limits_and_tracing() {
        for (block, expected) in [
            ("    rate_limit:\n      burst: 5\n", "requests_per_second"),
            ("    rate_limit:\n      requests_per_second: 5\n", "burst"),
            ("    tracing:\n      sampling_rate: 0.5\n", "otlp_endpoint"),
            (
                "    tracing:\n      otlp_endpoint: http://o:4317\n      sampling_rate: 1.5\n",
                "sampling_rate",
            ),
        ] {
            let error = grpc_of(block).unwrap_err();
            assert!(error.contains(expected), "{block}: {error}");
        }
    }

    #[test]
    fn a_middleware_list_is_no_longer_accepted() {
        let error = serde_yaml::from_str::<GrpcConfigYaml>("middleware: []").unwrap_err();
        assert!(
            error.to_string().contains("unknown field `middleware`"),
            "{error}"
        );
    }

    #[test]
    fn convert_yaml_to_proto_rejects_an_unknown_channel_provider() {
        let yaml = |provider: &str| {
            format!(
                "name: m\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  channel_provider: {provider}\n  grpc:\n    enabled: true\n"
            )
        };
        let convert = |provider: &str| {
            convert_yaml_to_proto(serde_yaml::from_str(&yaml(provider)).expect("valid yaml"))
        };
        let error = convert("kafkaa").unwrap_err();
        assert!(
            error.contains("runtime.channel_provider 'KAFKAA'"),
            "{error}"
        );
        assert!(convert("kafka").is_ok());
        assert!(convert("memory").is_ok());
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
    fn convert_yaml_to_proto_maps_served_hosts_lowercased_and_tcp_backlog() {
        let unset = grpc_of("").unwrap();
        assert!(unset.served_hosts.is_empty());
        assert_eq!(unset.tcp_backlog, 0);
        let grpc = grpc_of(
            "    served_hosts:\n      - Node1.Example.com:8000\n      - \"[::1]:8000\"\n\
             \x20   tcp_backlog: 4096\n",
        )
        .unwrap();
        assert_eq!(
            grpc.served_hosts,
            vec!["node1.example.com:8000", "[::1]:8000"]
        );
        assert_eq!(grpc.tcp_backlog, 4096);
    }

    #[test]
    fn convert_yaml_to_proto_maps_inbound_tls_crl_paths_and_reload_interval() {
        let block = "  security:\n    mtls:\n      inbound_tls: mtls\n      \
                     inbound_tls_crl_paths: [/c/a.crl, /c/b.crl]\n      \
                     inbound_tls_reload_interval_seconds: 45\n";
        let spec = convert_yaml_to_proto(release_yaml_with_metrics(block)).unwrap();
        let mtls = spec.runtime.unwrap().security.unwrap().mtls.unwrap();
        assert_eq!(mtls.crl_paths, vec!["/c/a.crl", "/c/b.crl"]);
        assert_eq!(mtls.certificate_rotation_interval.unwrap().seconds, 45);

        let unset = "  security:\n    mtls:\n      inbound_tls: mtls\n";
        let spec = convert_yaml_to_proto(release_yaml_with_metrics(unset)).unwrap();
        let mtls = spec.runtime.unwrap().security.unwrap().mtls.unwrap();
        assert!(mtls.crl_paths.is_empty());
        assert!(mtls.certificate_rotation_interval.is_none());
    }

    #[test]
    fn convert_yaml_to_proto_maps_inbound_tls_and_the_parser_refuses_an_unknown_mode() {
        let mode_of = |value: &str| {
            let block = format!("  security:\n    mtls:\n      inbound_tls: {value}\n");
            let spec = convert_yaml_to_proto(release_yaml_with_metrics(&block)).unwrap();
            spec.runtime
                .unwrap()
                .security
                .unwrap()
                .mtls
                .unwrap()
                .inbound_tls_mode
        };
        assert_eq!(mode_of("off"), InboundTlsMode::InboundTlsModeOff as i32);
        assert_eq!(mode_of("tls"), InboundTlsMode::InboundTlsModeTls as i32);
        assert_eq!(mode_of("mtls"), InboundTlsMode::InboundTlsModeMtls as i32);
        let error = serde_yaml::from_str::<MtlsConfigYaml>("inbound_tls: plain").unwrap_err();
        assert!(error.to_string().contains("plain"), "{error}");
    }

    #[test]
    fn convert_yaml_to_proto_maps_the_connection_limits_with_their_defaults() {
        let unset = grpc_of("").unwrap();
        assert_eq!(
            (unset.max_connections, unset.keepalive_interval_seconds),
            (10_000, 30)
        );
        let set = grpc_of("    max_connections: 7\n    keepalive_interval_seconds: 5\n").unwrap();
        assert_eq!(
            (set.max_connections, set.keepalive_interval_seconds),
            (7, 5)
        );
    }

    fn runtime_of(block: &str) -> Result<plexspaces_proto::node::v1::RuntimeConfig, String> {
        Ok(convert_yaml_to_proto(release_yaml_with_metrics(block))?
            .runtime
            .unwrap())
    }

    #[test]
    fn convert_yaml_to_proto_maps_secrets_and_refuses_what_could_never_serve() {
        use plexspaces_proto::node::v1::secrets_config::Provider;
        let ok = runtime_of(
            "  secrets:\n    env:\n      prefix: APP_\n    grants:\n      - tenant_id: acme\n\
             \x20       names: [db-password, api.key]\n",
        )
        .unwrap()
        .secrets
        .unwrap();
        assert!(matches!(ok.provider, Some(Provider::Env(ref e)) if e.prefix == "APP_"));
        assert_eq!(
            (ok.grants[0].tenant_id.as_str(), ok.grants[0].names.len()),
            ("acme", 2)
        );
        assert!(runtime_of("").unwrap().secrets.is_none());

        let dir = runtime_of("  secrets:\n    directory:\n      path: /etc/secrets\n").unwrap();
        assert!(matches!(
            dir.secrets.unwrap().provider,
            Some(Provider::Directory(_))
        ));

        for (block, wanted) in [
            ("  secrets:\n    grants: []\n", "exactly one"),
            ("  secrets:\n    env: {}\n    directory:\n      path: /x\n", "exactly one"),
            ("  secrets:\n    directory:\n      path: ' '\n", "path is required"),
            (
                "  secrets:\n    env: {}\n    grants:\n      - tenant_id: a\n      - tenant_id: a\n",
                "blank or repeated",
            ),
            (
                "  secrets:\n    env: {}\n    grants:\n      - tenant_id: a\n\
                 \x20       names: ['../x']\n",
                "must be 1..128",
            ),
        ] {
            let error = runtime_of(block).unwrap_err();
            assert!(error.contains(wanted), "{block}: {error}");
        }
    }

    #[test]
    fn convert_yaml_to_proto_maps_pool_templates_and_quota() {
        let runtime = runtime_of(
            "  pools:\n    - name: workers\n      actor_type: Worker\n      min_size: 1\n\
             \x20     max_size: 4\n      checkout_timeout_seconds: 5\n  pool_quota:\n    max_pools: 3\n",
        )
        .unwrap();
        let pool = runtime.pools[0].pool.as_ref().unwrap();
        assert_eq!(
            (
                pool.name.as_str(),
                pool.min_size,
                pool.initial_size,
                pool.max_size
            ),
            ("workers", 1, 1, 4)
        );
        assert_eq!(pool.actor_config.as_ref().unwrap().actor_type, "Worker");
        assert_eq!(pool.checkout_timeout.as_ref().unwrap().seconds, 5);
        assert_eq!(runtime.pool_quota.unwrap().max_pools, 3);
        assert!(runtime_of("").unwrap().pools.is_empty());
    }

    #[test]
    fn convert_yaml_to_proto_maps_the_services_profile_and_overrides() {
        let services = runtime_of(
            "  services:\n    profile: thin_worker\n    blob: false\n",
        )
        .unwrap()
        .services
        .unwrap();
        assert_eq!(services.profile, ServiceProfile::ServiceProfileThinWorker as i32);
        assert_eq!((services.listener, services.swim, services.blob), (None, None, Some(false)));
        assert!(runtime_of("").unwrap().services.is_none());
        let bad = runtime_of("  services:\n    profile: tiny\n");
        assert!(bad.unwrap_err().contains("services.profile"));
    }

    #[test]
    fn convert_yaml_to_proto_maps_the_gateway_of_a_thin_node() {
        let runtime = runtime_of(
            "  gateway:\n    ws_url: wss://leader:8001/ws\n    jwt_token_file: /run/token\n\
             \x20   tenant_id: acme\n    reconnect_initial_delay: 500ms\n    reconnect_max_delay: 1m\n",
        )
        .unwrap();
        let gateway = runtime.gateway.unwrap();
        assert_eq!(
            (gateway.ws_url.as_str(), gateway.jwt_token_file.as_str(), gateway.tenant_id.as_str()),
            ("wss://leader:8001/ws", "/run/token", "acme")
        );
        assert_eq!(gateway.reconnect_initial_delay.unwrap().nanos, 500_000_000);
        assert_eq!(gateway.reconnect_max_delay.unwrap().seconds, 60);
        assert!(runtime_of("").unwrap().gateway.is_none());
        let bad = runtime_of("  gateway:\n    ws_url: ws://l/ws\n    reconnect_max_delay: soon\n");
        assert!(bad.unwrap_err().contains("gateway.reconnect_max_delay"));
    }

    #[test]
    fn convert_yaml_to_proto_maps_outbox_and_task_queues() {
        let runtime = runtime_of(
            "  outbox:\n    enabled: true\n    max_destinations: 7\n    poll_interval_ms: 250\n\
             \x20 tasks:\n    - name: jobs\n      pool_name: workers\n      durable: true\n\
             \x20     max_attempts: 4\n      visibility_timeout_seconds: 120\n\
             \x20 task_quota:\n    max_pending: 50\n",
        )
        .unwrap();
        let outbox = runtime.outbox.unwrap();
        assert_eq!(
            (
                outbox.enabled,
                outbox.max_destinations,
                outbox.poll_interval_ms
            ),
            (true, 7, 250)
        );
        let queue = &runtime.tasks[0];
        assert_eq!(
            (queue.name.as_str(), queue.pool_name.as_str(), queue.durable),
            ("jobs", "workers", true)
        );
        assert_eq!(queue.retry_policy.as_ref().unwrap().max_attempts, 4);
        assert_eq!(queue.visibility_timeout_seconds, 120);
        assert_eq!(runtime.task_quota.unwrap().max_pending, 50);
        let none = runtime_of("").unwrap();
        assert!(none.outbox.is_none() && none.tasks.is_empty() && none.task_quota.is_none());
    }

    #[test]
    fn convert_yaml_to_proto_rejects_pools_that_could_never_be_created() {
        for (bad, why) in [
            ("    - name: \" \"\n      actor_type: W\n      max_size: 1\n", "name"),
            ("    - name: a\n      actor_type: \"\"\n      max_size: 1\n", "actor_type"),
            ("    - name: a\n      actor_type: W\n      max_size: 0\n", "sizes"),
            ("    - name: a\n      actor_type: W\n      min_size: 3\n      max_size: 2\n", "sizes"),
            ("    - name: a\n      actor_type: W\n      max_size: 1\n    - name: a\n      actor_type: W\n      max_size: 1\n", "repeated"),
        ] {
            let error = runtime_of(&format!("  pools:\n{bad}")).unwrap_err();
            assert!(error.contains("runtime.pools"), "{why}: {error}");
        }
    }

    #[test]
    fn convert_yaml_to_proto_rejects_invalid_served_hosts() {
        for bad in [
            "\"\"",
            "\"   \"",
            "https://node.example",
            "node.example/path",
            "node example",
            "user@node.example",
            "node.example?x=1",
        ] {
            let error = grpc_of(&format!("    served_hosts:\n      - {bad}\n")).unwrap_err();
            assert!(
                error.contains("runtime.grpc.served_hosts"),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn convert_yaml_to_proto_rejects_a_negative_or_text_tcp_backlog() {
        for bad in ["-1", "many"] {
            let yaml = format!(
                "name: m\nversion: 1.0.0\nnode:\n  id: n1\n  listen_addr: 0.0.0.0:8091\nruntime:\n  grpc:\n    enabled: true\n    tcp_backlog: {bad}\n"
            );
            let error = serde_yaml::from_str::<ReleaseYaml>(&yaml).unwrap_err();
            assert!(error.to_string().contains("tcp_backlog"), "{bad}: {error}");
        }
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
        assert_eq!(
            shutdown_limits(&release_with_tail("").unwrap()),
            (30, 25, 10)
        );
        assert_eq!(
            shutdown_limits(
                &release_with_tail("shutdown:\n  global_timeout_seconds: 40\n").unwrap()
            ),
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
        assert_eq!(
            shutdown_limits(&release_with_tail(block).unwrap()),
            (60, 45, 5)
        );
        let zeros = "shutdown:\n  global_timeout_seconds: 0\n  grace_period_seconds: 0\n  grpc_drain_timeout_seconds: 0\n";
        assert_eq!(
            shutdown_limits(&release_with_tail(zeros).unwrap()),
            (30, 25, 10)
        );
    }

    #[test]
    fn invalid_shutdown_values_are_rejected_naming_the_keys() {
        let inverted = release_with_tail(
            "shutdown:\n  global_timeout_seconds: 20\n  grace_period_seconds: 21\n",
        )
        .unwrap_err();
        assert!(
            inverted.contains("grace_period_seconds")
                && inverted.contains("global_timeout_seconds"),
            "{inverted}"
        );
        let drain =
            release_with_tail("shutdown:\n  global_timeout_seconds: 20\n  grace_period_seconds: 5\n  grpc_drain_timeout_seconds: 30\n")
                .unwrap_err();
        assert!(drain.contains("grpc_drain_timeout_seconds"), "{drain}");
        let huge = release_with_tail("shutdown:\n  global_timeout_seconds: 7200\n").unwrap_err();
        assert!(
            huge.contains("global_timeout_seconds") && huge.contains("3600"),
            "{huge}"
        );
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
        assert!(
            error.contains("slow") && error.contains("shutdown_timeout_seconds"),
            "{error}"
        );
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
    fn an_application_restart_policy_is_converted_and_absent_stays_unset() {
        let apps = "applications:\n  - name: plain\n    version: 1.0.0\n  - name: sturdy\n    version: 1.0.0\n    restart_policy:\n      max_restarts: 3\n      window_seconds: 120\n      backoff_seconds: 2\n";
        let set = release_with_tail(apps).unwrap();

        assert!(set.applications[0].restart_policy.is_none());
        let policy = set.applications[1]
            .restart_policy
            .as_ref()
            .expect("declared");
        assert_eq!(
            (
                policy.max_restarts,
                policy.window.as_ref().map(|d| d.seconds),
                policy.backoff.as_ref().map(|d| d.seconds)
            ),
            (3, Some(120), Some(2))
        );
    }

    #[test]
    fn an_application_start_timeout_above_the_maximum_is_rejected() {
        let apps =
            "applications:\n  - name: slow\n    version: 1.0.0\n    start_timeout_seconds: 3601\n";
        let error = release_with_tail(apps).unwrap_err();
        assert!(
            error.contains("slow") && error.contains("start_timeout_seconds"),
            "{error}"
        );
    }
}
