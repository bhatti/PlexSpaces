// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Intermediate YAML structures for parsing ReleaseSpec from YAML
//
// Fields are read through Serde deserialization, not direct field access.
//
// Design decision: every struct rejects unknown keys, so a misspelled or removed option (for
// example a stale `locks_backend`) fails the load naming the key. Serde ignores unknown keys by
// default, which let whole `*_backend` blocks sit in a shipped file for releases without
// doing anything, and would let a removed security option (an HS256 `secret`) look honoured.
// Rejected alternative: warning on unknown keys; nobody reads startup warnings for a config
// that appears to work. Consequence: renaming or removing a key here breaks existing files,
// which is the point; update the shipped YAML and docs in the same change.
//
// Design decision: a key belongs here only if conversion reads it. `authz_config`,
// `api_keys` and `service_identity.public_key` were parsed and dropped (authorization is the
// built-in policy table; API tokens are signed JWTs), and a blanket `allow(dead_code)` hid it.
// They now fail the load as unknown keys. Rejected alternative: keeping them for "forward
// compatibility", which is the silent-no-op trap the unknown-field rule exists to prevent.

use plexspaces_common::release_config::{
    DEFAULT_SHUTDOWN_GLOBAL_TIMEOUT_SECONDS, DEFAULT_SHUTDOWN_GRACE_PERIOD_SECONDS,
    DEFAULT_SHUTDOWN_GRPC_DRAIN_TIMEOUT_SECONDS,
};
use serde::Deserialize;
use std::collections::HashMap;

/// Intermediate YAML representation for ReleaseSpec
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseYaml {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub node: NodeConfigYaml,
    pub runtime: RuntimeConfigYaml,
    #[serde(default)]
    pub system_applications: Vec<String>,
    #[serde(default)]
    pub applications: Vec<ApplicationSpecYaml>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub shutdown: ShutdownConfigYaml,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfigYaml {
    pub id: String,
    #[serde(rename = "listen_address", alias = "listen_addr")]
    pub listen_addr: String,
    #[serde(default)]
    pub cluster_seed_nodes: Vec<String>,
    /// Port for blob HTTP (REST API or embedded rustfs). 0 = derive as listen_addr port + 100.
    #[serde(default)]
    pub blob_http_port: u32,
    /// Concurrent /ws (thin node) sessions one tenant may hold on this node. 0 = default (256).
    #[serde(default)]
    pub max_thin_sessions_per_tenant: u32,
    /// Concurrent /ws (thin node) sessions on this node across all tenants. 0 = default (4096).
    #[serde(default)]
    pub max_thin_sessions: u32,
    /// Per-tenant cap on registered actors; absent = the built-in finite default.
    #[serde(default)]
    pub actor_quota: Option<ActorQuotaYaml>,
    /// Bounds on the shape of a deployable supervision tree; absent = the built-in defaults.
    #[serde(default)]
    pub supervision_limits: Option<SupervisionLimitsYaml>,
    /// Bounds of the background scheduler; absent = the built-in defaults.
    #[serde(default)]
    pub scheduling_limits: Option<SchedulingLimitsYaml>,
}

/// `node.scheduling_limits`: 0 or absent keeps the built-in default of that bound.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulingLimitsYaml {
    /// Failed claims of one request before it ends FAILED (default 5, at most 1000; more is refused).
    #[serde(default)]
    pub max_attempts: u32,
    /// Requests loaded per sweep (default 100, at most 10000; more is refused).
    #[serde(default)]
    pub sweep_limit: u32,
}

/// `node.supervision_limits`: 0 or absent keeps the built-in default of that bound.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisionLimitsYaml {
    /// Deepest nesting of supervisors below the root (default 8, at most 64; more is refused).
    #[serde(default)]
    pub max_tree_depth: u32,
    /// Most children in one tree (default 10000, at most 1000000; more is refused).
    #[serde(default)]
    pub max_tree_children: u32,
}

/// `node.actor_quota`: every cap must be positive (there is no "unlimited").
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorQuotaYaml {
    /// Cap of every tenant without an override.
    pub default_max_actors: u32,
    /// Cap per tenant id.
    #[serde(default)]
    pub tenant_overrides: HashMap<String, u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfigYaml {
    #[serde(default)]
    pub grpc: GrpcConfigYaml,
    #[serde(default)]
    pub health: HealthConfigYaml,
    #[serde(default)]
    pub security: SecurityConfigYaml,
    #[serde(default)]
    pub blob: Option<BlobConfigYaml>,
    /// Shared database config
    #[serde(default, alias = "shared_database")]
    pub db: Option<SharedRelationalDbConfigYaml>,
    #[serde(default)]
    pub locks_provider: Option<StorageProviderConfigYaml>,
    /// TupleSpace storage provider; unset means in-memory spaces
    #[serde(default)]
    pub tuplespace_provider: Option<StorageProviderConfigYaml>,
    /// Key-value storage provider; unset means the shared database
    #[serde(default)]
    pub keyvalue_provider: Option<StorageProviderConfigYaml>,
    /// Workflow storage provider (sqlite, postgres or dynamodb; Redis is refused when the
    /// storage is opened); unset means the shared database
    #[serde(default)]
    pub workflow_provider: Option<StorageProviderConfigYaml>,
    /// Workflow runner settings (stale threshold, scan and heartbeat intervals, concurrency,
    /// drain); unset means every default
    #[serde(default)]
    pub workflow_runner: Option<WorkflowRunnerConfigYaml>,
    /// Worker pool templates; a pool of one is created per (tenant, namespace) on first checkout
    #[serde(default)]
    pub pools: Vec<PoolTemplateYaml>,
    /// Per-scope limits on pools; unset means the defaults
    #[serde(default)]
    pub pool_quota: Option<PoolQuotaYaml>,
    /// The node outbox; unset means disabled
    #[serde(default)]
    pub outbox: Option<OutboxYaml>,
    /// Background task queues, drained by the workers of the named pool templates
    #[serde(default)]
    pub tasks: Vec<TaskQueueYaml>,
    /// Per-scope limits on task queues; unset means the defaults
    #[serde(default)]
    pub task_quota: Option<TaskQuotaYaml>,
    /// Leader this thin node dials out to; unset means the node is not a thin worker
    #[serde(default)]
    pub gateway: Option<GatewayYaml>,
    /// Which services the node starts; unset means the FULL profile
    #[serde(default)]
    pub services: Option<ServicesYaml>,
    /// Where the SECRETS facet reads from and who may read what; unset means the node has none
    #[serde(default)]
    pub secrets: Option<SecretsYaml>,
    /// Channel provider type (e.g., "in_memory", "redis", "kafka", "postgres")
    #[serde(default)]
    pub channel_provider: Option<String>,
    /// Mailbox provider type (e.g., "in_memory", "redis", "sqlite", "postgres")
    #[serde(default)]
    pub mailbox_provider: Option<String>,
    /// Base directory for PlexSpaces data (default: $HOME/plexspaces)
    #[serde(default)]
    pub base_dir: String,
    /// Directory containing WASM applications to auto-deploy on startup
    #[serde(default)]
    pub wasm_apps_directory: String,
    /// Named outbound service links available through ServiceLocator.
    #[serde(default)]
    pub service_links: Vec<ServiceLinkConfigYaml>,
    /// Histogram quantiles; empty uses the recorder defaults (p50/p90).
    #[serde(default)]
    pub metrics: MetricsConfigYaml,
}

/// One entry of `runtime.pools`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolTemplateYaml {
    /// Name guests check out
    pub name: String,
    /// Behavior class every worker is spawned from
    pub actor_type: String,
    #[serde(default)]
    pub min_size: u32,
    pub max_size: u32,
    /// Workers at creation; defaults to `min_size`
    #[serde(default)]
    pub initial_size: Option<u32>,
    /// Longest a checkout waits for a worker, whatever the caller asks (0 = the caller's value)
    #[serde(default)]
    pub checkout_timeout_seconds: u32,
}

/// `runtime.pool_quota`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolQuotaYaml {
    #[serde(default)]
    pub max_pools: u32,
    #[serde(default)]
    pub max_workers: u32,
}

/// `runtime.outbox`: durable store-and-forward to other nodes. Zero or unset values take the
/// defaults of `OutboxRuntimeConfig`; AIMD concurrency and the retry policy use their defaults.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutboxYaml {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub poll_interval_ms: u64,
    #[serde(default)]
    pub idle_ceiling_ms: u64,
    #[serde(default)]
    pub batch_size: u32,
    #[serde(default)]
    pub max_destinations: u32,
}

/// One `runtime.tasks` queue. Zero or unset values take the defaults of `TaskQueueConfig`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskQueueYaml {
    pub name: String,
    pub pool_name: String,
    #[serde(default)]
    pub max_concurrency: u32,
    #[serde(default)]
    pub durable: bool,
    #[serde(default)]
    pub result_ttl_seconds: u64,
    /// Longest a task may run (the queue's claim lease)
    #[serde(default)]
    pub visibility_timeout_seconds: u32,
    /// Attempts per task, including the first; 0 or 1 means no retry
    #[serde(default)]
    pub max_attempts: u32,
}

/// `runtime.gateway`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayYaml {
    /// `ws://` or `wss://` URL of the leader's `/ws`
    pub ws_url: String,
    /// File holding the leader JWT, read on every reconnect
    #[serde(default)]
    pub jwt_token_file: String,
    /// Tenant of the session when the leader runs without authentication
    #[serde(default)]
    pub tenant_id: String,
    /// First reconnect wait, e.g. `1s`
    #[serde(default)]
    pub reconnect_initial_delay: Option<String>,
    /// Longest reconnect wait, e.g. `30s`
    #[serde(default)]
    pub reconnect_max_delay: Option<String>,
    /// How often metrics go to the leader, e.g. `15s`
    #[serde(default)]
    pub metrics_report_interval: Option<String>,
}

/// `runtime.services`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicesYaml {
    /// `full` (default) or `thin_worker`
    #[serde(default)]
    pub profile: Option<String>,
    /// The single listening port; unset takes the profile's choice
    #[serde(default)]
    pub listener: Option<bool>,
    /// Cluster membership probing and seed connections; unset takes the profile's choice
    #[serde(default)]
    pub swim: Option<bool>,
    /// The object store service; unset takes the profile's choice
    #[serde(default)]
    pub blob: Option<bool>,
}

/// `runtime.task_quota`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskQuotaYaml {
    #[serde(default)]
    pub max_queues: u32,
    #[serde(default)]
    pub max_pending: u32,
}

/// `runtime.secrets`: exactly one of `env` and `directory`, plus the grants
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsYaml {
    /// Environment variables `<prefix><TENANT>__<NAME>`
    #[serde(default)]
    pub env: Option<SecretsEnvYaml>,
    /// A mounted directory `<path>/<tenant>/<name>`
    #[serde(default)]
    pub directory: Option<SecretsDirectoryYaml>,
    /// Names each tenant may read
    #[serde(default)]
    pub grants: Vec<SecretGrantYaml>,
}

/// `runtime.secrets.env`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsEnvYaml {
    /// Variable-name prefix; empty takes `PLEXSPACES_SECRET_`
    #[serde(default)]
    pub prefix: String,
}

/// `runtime.secrets.directory`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsDirectoryYaml {
    pub path: String,
}

/// One entry of `runtime.secrets.grants`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretGrantYaml {
    pub tenant_id: String,
    #[serde(default)]
    pub names: Vec<String>,
}

/// `runtime.workflow_runner`; a key left out (or 0) takes the default of the proto message
/// `WorkflowRunnerConfig`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRunnerConfigYaml {
    #[serde(default)]
    pub stale_threshold_seconds: u32,
    #[serde(default)]
    pub scan_interval_seconds: u32,
    #[serde(default)]
    pub heartbeat_interval_seconds: u32,
    #[serde(default)]
    pub max_concurrent_runs: u32,
    #[serde(default)]
    pub max_concurrent_resumes: u32,
    #[serde(default)]
    pub drain_seconds: u32,
    #[serde(default)]
    pub max_resume_attempts: u32,
    #[serde(default)]
    pub resume_backoff_initial_seconds: u32,
    #[serde(default)]
    pub resume_backoff_max_seconds: u32,
    #[serde(default)]
    pub max_map_concurrency: u32,
    #[serde(default)]
    pub max_map_items: u32,
    #[serde(default)]
    pub max_parallel_branches: u32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfigYaml {
    #[serde(default)]
    pub quantiles: Vec<f64>,
    /// The application installs the process-wide metrics recorder; the node installs none.
    #[serde(default)]
    pub external_recorder: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ServiceLinkConfigYaml {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_outbound_transport")]
    pub transport: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub publish_to_registry: bool,
    #[serde(default)]
    pub default_headers: HashMap<String, String>,
    #[serde(default)]
    pub api_key_header_name: Option<String>,
    #[serde(default)]
    pub api_key_env_var: Option<String>,
    #[serde(default)]
    pub bearer_token_env_var: Option<String>,
    #[serde(default)]
    pub policy_template: Option<String>,
    /// Tenants whose applications may use the link; empty allows every tenant.
    #[serde(default)]
    pub allowed_tenants: Vec<String>,
    /// Start without the credential variable set; calls on the link fail until it is.
    #[serde(default)]
    pub optional_credential: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GrpcConfigYaml {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_grpc_address")]
    pub address: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    #[serde(default = "default_keepalive_interval")]
    pub keepalive_interval_seconds: u64,
    /// Per-tenant call limit; absent means no limit.
    #[serde(default)]
    pub rate_limit: Option<GrpcRateLimitYaml>,
    /// Wire compression for node gRPC; absent means off.
    #[serde(default)]
    pub compression: Option<GrpcCompressionYaml>,
    /// Browser origins allowed cross-origin access; absent or empty means same-origin only.
    #[serde(default)]
    pub cors_allowed_origins: Vec<String>,
    /// Host names (`host[:port]`) this node is reached under; absent or empty means loopback
    /// only. Only these hosts may be the Origin of a WebSocket upgrade by being its own Host.
    #[serde(default)]
    pub served_hosts: Vec<String>,
    /// Listen backlog of the TCP socket; 0 or absent means 1024.
    #[serde(default)]
    pub tcp_backlog: u32,
    /// OTLP tracing of node gRPC; absent means no tracing.
    #[serde(default)]
    pub tracing: Option<GrpcTracingYaml>,
}

/// `runtime.grpc.compression` in release.yaml.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GrpcCompressionYaml {
    /// `off`, `accept_only` or `enabled`.
    #[serde(default)]
    pub mode: String,
    /// `gzip` (default) or `zstd`.
    #[serde(default)]
    pub algorithm: String,
}

/// `runtime.grpc.rate_limit` in release.yaml.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GrpcRateLimitYaml {
    /// Sustained calls per second per tenant.
    #[serde(default)]
    pub requests_per_second: f64,
    /// Calls a tenant may make at once after an idle period.
    #[serde(default)]
    pub burst: u32,
    /// Tenants tracked at once; 0 means the default.
    #[serde(default)]
    pub max_tenants: u32,
}

/// `runtime.grpc.tracing` in release.yaml.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GrpcTracingYaml {
    /// OTLP/gRPC collector endpoint.
    #[serde(default)]
    pub otlp_endpoint: String,
    /// `service.name` of the spans; empty means `plexspaces-node`.
    #[serde(default)]
    pub service_name: String,
    /// Fraction of unsampled-parent calls that start a trace.
    #[serde(default)]
    pub sampling_rate: f64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HealthConfigYaml {
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval_seconds: u64,
    #[serde(default = "default_heartbeat_timeout")]
    pub heartbeat_timeout_seconds: u64,
    #[serde(default)]
    pub registry_url: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfigYaml {
    #[serde(default)]
    pub service_identity: Option<ServiceIdentityYaml>,
    #[serde(default)]
    pub mtls: Option<MtlsConfigYaml>,
    #[serde(default)]
    pub jwt: Option<JwtConfigYaml>,
    #[serde(default)]
    pub authn_config: Option<AuthnConfigYaml>,
    #[serde(default)]
    pub oidc: Option<OidcConfigYaml>,
    /// When true, disables JWT/mTLS auth (for local testing). Also set via PLEXSPACES_DISABLE_AUTH=1.
    #[serde(default)]
    pub disable_auth: bool,
    /// Allow the node token over plaintext node-to-node connections (development only).
    #[serde(default)]
    pub allow_insecure_node_transport: bool,
    /// Allow disabled authentication on a non-loopback bind (development networks only).
    #[serde(default)]
    pub allow_unauthenticated_public_bind: bool,
    /// Proxies (IPs or CIDRs) whose `X-Forwarded-For` the failed-auth limiter trusts.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    /// `host:port` addresses an API-deployed application may list in its `seed_nodes`.
    #[serde(default)]
    pub application_seed_node_allowlist: Vec<String>,
    /// Admin user created at start when missing (no identity provider needed).
    #[serde(default)]
    pub bootstrap_admin: Option<BootstrapAdminYaml>,
}

/// `runtime.security.bootstrap_admin`: both keys are required.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapAdminYaml {
    pub email: String,
    pub tenant_id: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct OidcConfigYaml {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub discovery_url: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub tenant_claim: String,
    #[serde(default)]
    pub admin_groups: Vec<String>,
    #[serde(default)]
    pub default_tenant_id: String,
    /// User group (as stored on the user record, not an IdP claim) -> namespaces (names or
    /// `"*"`) its members may reach; united with the user's own `allowed_namespaces` at each
    /// login.
    #[serde(default)]
    pub group_namespaces: HashMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceIdentityYaml {
    pub service_id: String,
    pub certificate: String,
    pub private_key: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MtlsConfigYaml {
    #[serde(default = "default_true")]
    pub enable_mtls: bool,
    #[serde(default)]
    pub ca_certificate: String,
    #[serde(default)]
    pub client_certificate: String,
    #[serde(default)]
    pub client_private_key: String,
    #[serde(default)]
    pub auto_generate_certs: bool,
    #[serde(default)]
    pub cert_dir: String,
    /// Whether the node's listeners terminate TLS: `off` (default), `tls` or `mtls`
    #[serde(default)]
    pub inbound_tls: InboundTlsYaml,
    /// PEM revocation lists the `mtls` client verifier enforces; reloaded with the certificate
    #[serde(default)]
    pub inbound_tls_crl_paths: Vec<String>,
    /// Seconds between re-reads of the certificate, key, CA and CRL files (0: 60)
    #[serde(default)]
    pub inbound_tls_reload_interval_seconds: u32,
}

/// `runtime.security.mtls.inbound_tls`
#[derive(Debug, Default, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InboundTlsYaml {
    /// Plain TCP
    #[default]
    Off,
    /// TLS with the server certificate only
    Tls,
    /// TLS where every client presents a certificate of the CA
    Mtls,
}

/// Unknown keys are rejected so a removed option (an HS256 `secret`, `algorithm`) fails loudly
/// instead of being silently ignored.
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct JwtConfigYaml {
    #[serde(default = "default_true")]
    pub enable_jwt: bool,
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub jwks_url: String,
    #[serde(default)]
    pub allowed_audiences: Vec<String>,
    #[serde(default)]
    pub private_key_pem: String,
    #[serde(default)]
    pub private_key_file: String,
    #[serde(default)]
    pub auto_generate_key: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AuthnConfigYaml {
    #[serde(default)]
    pub jwt_config: Option<JwtConfigYaml>,
    #[serde(default)]
    pub mtls_config: Option<MtlsConfigYaml>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationSpecYaml {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_start: bool,
    /// Own limit for stopping this application. Unset or 0 means no own limit: the application
    /// gets whatever is left of the node's grace period.
    #[serde(default)]
    pub shutdown_timeout_seconds: u64,
    /// Own limit for one start of this application. Unset or 0 means the manager's default.
    #[serde(default)]
    pub start_timeout_seconds: u64,
    /// Registered applications of the same tenant that must run first.
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub required_service_links: Vec<ApplicationServiceLinkRequirementYaml>,
    /// Extra namespaces of the application's own tenant its code may message and spawn in.
    #[serde(default)]
    pub allowed_namespaces: Vec<String>,
    /// Restarts of the whole application when its supervision tree loses a child for good.
    /// Unset: the application is marked failed and stays so.
    #[serde(default)]
    pub restart_policy: Option<ApplicationRestartPolicyYaml>,
}

/// The `restart_policy:` block of an application (`ApplicationRestartPolicy`).
#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ApplicationRestartPolicyYaml {
    /// Restarts allowed within the window; 0 means never.
    #[serde(default)]
    pub max_restarts: u32,
    /// Window the restarts are counted in; 0 or unset means 60 s.
    #[serde(default)]
    pub window_seconds: u64,
    /// Wait between the stop and the start; 0 or unset means 1 s.
    #[serde(default)]
    pub backoff_seconds: u64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ApplicationServiceLinkRequirementYaml {
    #[serde(default, alias = "name")]
    pub link_name: String,
    #[serde(default)]
    pub policy_template: Option<String>,
}

/// The `shutdown:` block. A missing block and a missing key both mean the defaults, so `Default`
/// is spelled out: a derived one would give zeros.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShutdownConfigYaml {
    #[serde(default = "default_global_timeout")]
    pub global_timeout_seconds: u64,
    #[serde(default = "default_grace_period")]
    pub grace_period_seconds: u64,
    #[serde(default = "default_grpc_drain_timeout")]
    pub grpc_drain_timeout_seconds: u64,
}

impl Default for ShutdownConfigYaml {
    fn default() -> Self {
        Self {
            global_timeout_seconds: default_global_timeout(),
            grace_period_seconds: default_grace_period(),
            grpc_drain_timeout_seconds: default_grpc_drain_timeout(),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BlobConfigYaml {
    #[serde(default = "default_blob_backend")]
    pub backend: String,
    #[serde(default = "default_blob_bucket")]
    pub bucket: String,
    #[serde(default = "default_blob_endpoint")]
    pub endpoint: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
    #[serde(default)]
    pub use_ssl: bool,
    #[serde(default)]
    pub prefix: String,
    /// Seconds between expired-blob sweeps; 0 selects the service default.
    #[serde(default)]
    pub expiry_sweep_interval_seconds: u32,
    /// Most blobs one sweep batch reclaims; 0 selects the service default.
    #[serde(default)]
    pub expiry_sweep_batch_size: u32,
    /// Spread of each sweep delay in percent of the interval; unset selects the default, 0
    /// turns the spread off.
    #[serde(default)]
    pub expiry_sweep_jitter_percent: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SharedRelationalDbConfigYaml {
    pub connection_string: String,
    #[serde(default = "default_pool_size")]
    pub pool_size: u32,
    #[serde(default = "default_true")]
    pub auto_migrate: bool,
    #[serde(default)]
    pub migration_paths: Vec<String>,
    /// PostgreSQL schema for PlexSpaces' tables; empty uses the connection's default schema.
    #[serde(default)]
    pub schema: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct StorageProviderConfigYaml {
    #[serde(default)]
    pub provider_type: String,
    #[serde(default)]
    pub sqlite: Option<SqliteBackendConfigYaml>,
    #[serde(default)]
    pub postgres: Option<SharedRelationalDbConfigYaml>,
    #[serde(default)]
    pub redis: Option<RedisBackendConfigYaml>,
    #[serde(default)]
    pub dynamodb: Option<DynamoDbBackendConfigYaml>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SqliteBackendConfigYaml {
    pub database_path: String,
    #[serde(default = "default_true")]
    pub wal_mode: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RedisBackendConfigYaml {
    pub url: String,
    #[serde(default = "default_pool_size")]
    pub pool_size: u32,
    #[serde(default = "default_key_prefix")]
    pub key_prefix: String,
    #[serde(default)]
    pub connect_timeout: Option<String>,
    #[serde(default)]
    pub cluster_mode: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DynamoDbBackendConfigYaml {
    pub region: String,
    #[serde(default)]
    pub table_prefix: String,
    #[serde(default)]
    pub endpoint_url: String,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
}

// Default value functions
fn default_true() -> bool {
    true
}

fn default_grpc_address() -> String {
    "0.0.0.0:8000".to_string()
}

fn default_max_connections() -> u32 {
    10_000
}

fn default_keepalive_interval() -> u64 {
    30
}

fn default_heartbeat_interval() -> u64 {
    10
}

fn default_heartbeat_timeout() -> u64 {
    5
}

fn default_global_timeout() -> u64 {
    DEFAULT_SHUTDOWN_GLOBAL_TIMEOUT_SECONDS
}

fn default_grace_period() -> u64 {
    DEFAULT_SHUTDOWN_GRACE_PERIOD_SECONDS
}

fn default_grpc_drain_timeout() -> u64 {
    DEFAULT_SHUTDOWN_GRPC_DRAIN_TIMEOUT_SECONDS
}

fn default_pool_size() -> u32 {
    10
}

fn default_key_prefix() -> String {
    "plexspaces:".to_string()
}

fn default_blob_backend() -> String {
    "embedded".to_string()
}

fn default_blob_bucket() -> String {
    "plexspaces".to_string()
}

fn default_blob_endpoint() -> String {
    String::new()
}

fn default_outbound_transport() -> String {
    "HTTP".to_string()
}
