# PlexSpaces Security Guide

This guide explains who can call a node, how a request is tied to a tenant, and what keeps tenants and WASM code apart.
Read the [checklist](#hardening-checklist) first if you are deploying; read the sections below to understand why each item is there.
Code: `crates/node/src/grpc_auth.rs` (gRPC policy), `crates/node/src/http_gateway.rs` (HTTP), `crates/grpc-middleware`, `crates/common` (`RequestContext`, names, secrets).

## Contents

1. [Hardening checklist](#hardening-checklist)
2. [The model in one page](#the-model-in-one-page)
3. [Authentication](#authentication): [JWT claims](#jwt-claims-http-and-grpc), [Key Management](#key-management), [API tokens](#api-tokens), [First admin without an identity provider](#first-admin-without-an-identity-provider), [OIDC](#oidcoauth-login), [Node-to-Node Authentication](#node-to-node-authentication)
4. [Tenant and namespace isolation](#tenant-and-namespace-isolation)
5. [gRPC and HTTP enforcement](#grpc-and-http-enforcement), [Embedder services and roles](#embedder-services-and-roles)
6. [Limits and abuse protection](#limits-and-abuse-protection)
7. [WASM and deployed code](#wasm-and-deployed-code)
8. [Other surfaces](#other-surfaces)
9. [Secrets](#secrets)
10. [Reference: config keys and environment variables](#reference-config-keys-and-environment-variables)

Related: [services](services.md), [websocket](websocket.md), [metrics](metrics.md), [testing](testing.md), [concepts](concepts.md), [installation](installation.md).

---

## Hardening checklist

Authentication
- [ ] Authentication on: `runtime.security.disable_auth: false` and `PLEXSPACES_DISABLE_AUTH=0`. **The bundled container image presets `PLEXSPACES_DISABLE_AUTH=1` and `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND=1`, so you must set `-e PLEXSPACES_DISABLE_AUTH=0` (and mount a key) explicitly; leaving it unset means no authentication.** The shipped compose and Kubernetes files already do this.
- [ ] A persistent ES256 key (`PLEXSPACES_JWT_PRIVATE_KEY_FILE` or `PLEXSPACES_JWT_PRIVATE_KEY`), the **same key on every node**, stored as a secret, mode `0600` (or `0440` for a mounted Secret).
- [ ] Short-lived user tokens; API tokens with explicit `namespaces` and a TTL; revoke unused tokens.

Transport
- [ ] TLS between nodes (`runtime.security.mtls.enable_mtls: true` with certificate paths), **not** `allow_insecure_node_transport` (development and isolated test clusters only).
- [ ] TLS on the public listener: set `runtime.security.mtls.inbound_tls` to `tls` or `mtls`, or terminate TLS in a proxy. Use `wss://` for WebSocket (the `?token=` query parameter appears in URLs).
- [ ] Behind a load balancer or proxy, list it in `runtime.security.trusted_proxies`, otherwise one attacker can lock out everyone sharing the proxy address.
- [ ] `allow_unauthenticated_public_bind` (`PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND`) is never set outside a throwaway network.

Tenancy and code
- [ ] Every client gets only the `namespaces` it needs; use `"*"` sparingly.
- [ ] `runtime.security.application_seed_node_allowlist` lists only vetted peers (empty by default, which refuses tenant-supplied seed nodes).
- [ ] `runtime.grpc.cors_allowed_origins` and `served_hosts` list only your own browser origins; never `"*"` in production.
- [ ] `runtime.grpc.rate_limit` set to bound per-tenant call volume; `node.actor_quota` reviewed.
- [ ] Service links carry credentials through `*_env_var` fields, never inline; `allowed_tenants` set where a link is not for everyone ([services](services.md#service-links-and-outbound-http)).
- [ ] Secrets come from `runtime.secrets`, with grants per tenant ([Secrets](#secrets)).

---

## The model in one page

```mermaid
flowchart LR
    U["User JWT / API token"] --> A["Auth layer"]
    P["Peer node token"] --> A
    A --> C["RequestContext: tenant, namespaces, user, admin"]
    C --> S["Services check namespace, then query by tenant + namespace"]
    S --> D["Storage"]
```

- **Authentication** proves who the caller is. The auth layer verifies the credential, throws away any identity headers the client sent, and stamps new ones from the verified claims.
- **Tenant** (customer boundary) comes only from the verified token. A client-sent `x-tenant-id` is never trusted when authentication is on; with it off a WebSocket upgrade may name the tenant with that header.
- **Namespace** (group inside a tenant) must be inside the token's `namespaces` claim.
- **`RequestContext`** carries tenant, namespace, user and the allowed-namespace grant through every call. Every service and storage method takes one first, and every query filters on tenant and namespace.
- **Policy per method.** Each gRPC method has one row saying who may call it (see [Method policy table](#method-policy-table)). Unlisted methods are denied.
- With authentication **off** (development only), every caller is an administrator of the constant tenant `default`.

---

## Authentication

### JWT claims (HTTP and gRPC)

Tokens are ES256 (ECDSA P-256) JWTs. HS256 secrets are not supported, and a leftover `PLEXSPACES_JWT_SECRET` stops startup when authentication is on. The payload is the proto message `plexspaces.security.v1.JwtClaims`.

| Claim | Required | Meaning |
|---|---|---|
| `sub` | yes | User id |
| `exp`, `iat` | yes | Expiry and issue time (Unix seconds) |
| `tenant_id` | yes | Tenant. Empty together with `is_admin` is the system scope |
| `roles`, `groups` | no | RBAC names. API-token scopes travel in `roles` |
| `is_admin` | no | Admin of the token's **own** tenant only |
| `jti` | API tokens | Token id, checked for revocation |
| `namespaces` | no | Namespaces it may reach: names, or `"*"` for all of its tenant. **Absent or empty means none** (fail closed). Max 64 entries |

Validation: algorithm pinned to ES256 (the header's `alg` is ignored), signature, `exp`, and a non-empty `tenant_id`. `iss` and `aud` are **not** checked: the signature proves the cluster's key issued the token, and access is scoped by tenant. The config fields `issuer`, `jwks_url` and `allowed_audiences` are accepted but have no effect. The `Authorization` header or session cookie may be at most 8 KB.

**Names.** Tenant and namespace names are `[A-Za-z0-9._-]`, at most 128 bytes, not only dots. Reserved tenant names (case-insensitive): `plexspaces-node`, `__other__`, `system`, `plexspaces`, and `default` when authentication is on. One validator (`validate_tenant_name`) serves every door.

#### Reserved tenant names

The reserved names are listed under **Names** above. A node refuses to start if a stored tenant row has a reserved or invalid name, because no token could legitimately claim it.

**Creating a token for tests** (CLI, signs with an existing key; it never generates one):

```bash
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=./certs/jwt-es256.pem
plexspaces jwt-create --tenant-id my-tenant --sub user@example.com \
  --roles "read,write" --namespaces "staging,prod" --exp-hours 24
```

`--namespaces` is a comma list or `"*"`; without it the token reaches no namespace. Flags: [CLI](cli.md).

### Key Management

One ES256 key signs user tokens, API tokens and node tokens; the public key is served at `GET /.well-known/jwks.json`. Anyone holding the private key can mint any token, so treat it as a root credential.

Key resolution (one rule shared by config loading, startup checks and the key loader):
1. If `private_key_pem` or `private_key_file` is set in the release config, the environment is **not read**.
2. Otherwise `PLEXSPACES_JWT_PRIVATE_KEY` (inline PEM) and `PLEXSPACES_JWT_PRIVATE_KEY_FILE` (path) are used. Blank values count as unset. If both a PEM and a file remain, the PEM wins and a warning is logged.
3. A configured key **file** that does not exist is generated (mode `0600`) only by a node with **no** `cluster_seed_nodes`. A node with seed nodes and authentication on refuses to start instead, because each node would generate a different key. Create the key once and distribute it (Kubernetes Secret, shared volume).
4. A key file writable by the group or touchable by others logs a warning.

With authentication on, the node needs a key at startup even if `jwt.enable_jwt` is `false`, since node tokens use it. Rotating the key invalidates every user and node token: roll all nodes together.

```bash
openssl ecparam -genkey -name prime256v1 -noout -out jwt-es256.pem   # SEC1 or PKCS#8 PEM both work
```

Release config (only `enable_jwt`, `private_key_pem`, `private_key_file` and `auto_generate_key` are read at runtime; `auto_generate_key` is honored only with authentication off):

```yaml
runtime:
  security:
    disable_auth: false
    jwt:
      enable_jwt: true
      private_key_file: "./certs/jwt-es256.pem"
```

**Unknown keys are rejected.** Every section of a release YAML fails the load with an "unknown field" error naming the key, so a leftover `secret`, `algorithm`, `token_ttl` or `security.api_keys` fails startup instead of looking honored.

### API tokens

Long-lived tokens for scripts and CI. They are signed JWTs with a `jti`; the database stores only metadata (never the token), and the token is shown once at creation.

```bash
curl -X POST http://localhost:PORT/api/v1/auth/tokens \
  -H "Authorization: Bearer $SESSION_OR_API_TOKEN" -H "Content-Type: application/json" \
  -d '{"name":"ci","scopes":["read","write"],"namespaces":["staging"],"ttl_seconds":7776000}'
```

- Create, list and revoke: `plexspaces token create|list|revoke` ([CLI](cli.md#token-create-list-revoke)) or the routes below.  `POST/GET /api/v1/auth/tokens` (GET lists your own; an admin adds `?user_id=` for a user of its tenant), `DELETE /api/v1/auth/tokens/{token_id}`; also the dashboard page `/dashboard/tokens`.
- `ttl_seconds`: default 90 days, allowed 1 second to 365 days, else `400`. Empty `scopes` means `read` and `write`.
- **Minter cap.** A token can never exceed its minter: each requested namespace must be in the minter's own set (`"*"` needs a minter with `"*"` or admin). An over-grant is refused (`403` / `PermissionDenied`), never narrowed. A token minted for another user is also capped by that user's grants. Omitted `namespaces` means none.
- `is_admin` and namespaces are snapshotted at creation. Demoting a user does not change existing tokens: revoke and recreate.
- **Revocation fails closed.** Every request with a `jti` checks the revocation list; a lookup error answers `503` / `UNAVAILABLE`, never accept.
- Changing a user's grants (`UserService.SetUserGrants`, tenant admin, gRPC only) revokes that user's API tokens that exceed the new grants. Already-issued session JWTs keep their namespaces until they expire (one hour).
- The first user in a tenant becomes its admin.

### First admin without an identity provider

**Problem.** An API token belongs to a user. Only the OIDC login creates users, so a node with authentication on and no OIDC has no user and cannot mint a token you can list and revoke.

**Solution.** Name an admin in the release config. The node creates it at start. Then mint tokens with the key file.

1. Configure the admin (or call `NodeBuilder::with_bootstrap_admin(email, tenant_id)`):

```yaml
runtime:
  security:
    bootstrap_admin:
      email: ops@example.com
      tenant_id: acme
```

2. Start the node. Before it serves a request it creates this user as an admin, or makes an existing user an admin. Nothing else about an existing user changes.
3. Mint the first token (the key file is the only credential):

```bash
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem
TOKEN=$(plexspaces token create --node https://node:8000 --tenant-id acme \
  --user ops@example.com --name bootstrap --roles admin --namespaces '*' --ttl 30d)
```

4. Use that admin token to mint narrower ones for CI (`--roles operator`, with a role your embedder methods declare, see [Embedder services and roles](#embedder-services-and-roles)). List with `plexspaces token list`, end one with `plexspaces token revoke TOKEN_ID`; a revoked token is refused at once (`16` over gRPC, `401` over HTTP). The CLI is in [cli.md](cli.md#token-create-list-revoke).

Rules to know:
- The email must match exactly (case-sensitive), as in OIDC login.
- It is safe to repeat and to set on several nodes that share one database: one account results.
- A bad email or tenant, or a database error, stops the node from starting. The setting is ignored, with a warning, when authentication is off.
- The node never demotes or deletes a user. Removing the setting leaves the account as it is.
- The command signs a five-minute admin JWT, looks the user up by email and calls `POST /api/v1/auth/tokens`, so every rule under [API tokens](#api-tokens) applies.
- The token is printed once, on stdout.
- **Trust.** The key file is the root of trust: whoever holds it can already sign any JWT. The command refuses to send its JWT in plaintext to a remote host (use `https://` with `PLEXSPACES_TLS_CA`).
- **Audit.** The node logs `API token created` with the minting subject, owner, token id and roles, never the token. A key-file mint shows the subject `plexspaces-cli`.
- Revoke the bootstrap token once other admins exist. To rotate the key, see [Key Management](#key-management).

### OIDC/OAuth login

For the dashboard and browsers, any OIDC provider (Google, Okta, Auth0, Keycloak) can sign users in. The node issues a one-hour session JWT in the HttpOnly cookie `plexspaces_token` (`Max-Age=3600`; with an `https://` redirect it is also `Secure` and `SameSite=Strict`, otherwise `SameSite=Lax` and not `Secure`, so use an https redirect URI in production).

```mermaid
sequenceDiagram
    participant B as Browser
    participant N as Node
    participant P as OIDC provider
    B->>N: GET /api/v1/auth/oidc/login
    N-->>B: 302 to provider
    B->>P: user signs in
    P-->>B: redirect with code and state
    B->>N: GET /api/v1/auth/oidc/callback
    N->>P: exchange code
    N-->>B: Set-Cookie plexspaces_token, 302 /dashboard
```

```yaml
runtime:
  security:
    disable_auth: false
    oidc:
      enabled: true
      discovery_url: "https://accounts.google.com/.well-known/openid-configuration"  # blank: PLEXSPACES_OIDC_DISCOVERY_URL
      client_id: "..."          # blank: PLEXSPACES_OIDC_CLIENT_ID
      client_secret: "..."      # blank: PLEXSPACES_OIDC_CLIENT_SECRET (prefer the env var)
      redirect_uri: "https://node.example.com/api/v1/auth/oidc/callback"
      scopes: ["openid", "email", "profile"]
      tenant_claim: "hd"                   # provider claim that maps to the tenant
      default_tenant_id: "acme"            # used when the claim is missing; not "default"
      admin_groups: ["platform-admins"]    # stored user groups that grant admin
      group_namespaces:                    # stored user group -> namespaces
        dev-team: ["staging", "dev"]
```

#### Namespace Mapping

The session token's `namespaces` is the user's `allowed_namespaces` united with those mapped from the user's stored groups (`group_namespaces`). A session cookie is not accepted on gRPC or on the `/ws` upgrade.

### Node-to-Node Authentication

Peers authenticate with a **node token**: a JWT signed with the cluster key, `iss=plexspaces-node`, `aud=plexspaces-node-mesh`, `sub=node:<node_id>`, lifetime 120 seconds. A peer call is either `internal` (acts for itself, system scope, only on methods whose policy grants it) or `delegated` (acts for a client in that client's tenant, **never admin**). The kind travels in `x-plexspaces-call-kind`.

The token is only sent where it is safe:
- **Outbound TLS** is enabled only by an `mtls:` block (its `enable_mtls` defaults to `true`; set `false` to disable). Certificates alone never switch it on. Paths come from the config (`ca_certificate`, `client_certificate`, `client_private_key`) and, for blanks only, `PLEXSPACES_MTLS_CA_CERT`, `PLEXSPACES_MTLS_SERVER_CERT`, `PLEXSPACES_MTLS_SERVER_KEY`. Peers are verified against the CA.
- **Startup rule.** With authentication on and `cluster_seed_nodes` set, the node refuses to start unless that TLS is configured or `allow_insecure_node_transport: true`. With the opt-in the token goes over plaintext **only** to the configured seed nodes; any other plaintext destination gets no token (`UNAUTHENTICATED`, counted in `plexspaces_node_token_withheld_total`). A single node with no seed nodes is exempt.
- **Inbound TLS and mTLS** are opt-in: `runtime.security.mtls.inbound_tls` is `off` (default), `tls` or `mtls`. With `mtls` every client certificate must chain to the CA; a client certificate is never a source of tenant identity. Certificates reload by default every 60 s (`inbound_tls_reload_interval_seconds`); `inbound_tls_crl_paths` lists revocation lists (mTLS only). A bad path or PEM fails startup.
- **Blast radius.** A captured node token acts for 120 seconds as a non-admin member on delegable methods only. There is no per-call nonce.

#### Certificate management

Use your PKI (cert-manager, Vault, a mesh CA) in production. `auto_generate_certs` is for development. Outbound certificate rotation needs a node restart; inbound listeners reload changed files.

---

## Tenant and namespace isolation

### Tenant Isolation

- Every request belongs to a non-empty tenant: from the verified token, or the constant `default` when authentication is off. Scoped storage (journal, channels, key-value, blobs, task router) and the actor factory reject an empty tenant.
- The only empty-tenant context is `RequestContext::system_admin()`, for node-internal cross-tenant work (heartbeat sweeps, node death handling). Never use it in tenant-facing code: it bypasses tenant checks.
- Spawning for another tenant is refused (`PermissionDenied`); an empty spec tenant inherits the caller's.
- An application's tenant is the registering caller's. File-copy deploys take it from `tenant_id` in `app-config.toml`; with authentication on, a file deploy without one is rejected.
- A WASM guest cannot choose its tenant or namespace (see [WASM](#wasm-and-deployed-code)).

### Namespace authorization

- **Claim.** `namespaces` on the token. A tenant admin implicitly holds `"*"` for its **own** tenant only; only the system scope spans tenants.
- **Tier 1, the auth layers** (gRPC layer, HTTP middleware, blob REST router) refuse an `x-namespace` header or path namespace outside the claim: `PermissionDenied` (gRPC) or `403` (HTTP) before any handler runs.
- The layers stamp the trusted header `x-allowed-namespaces` from verified claims (`*` for admin or `"*"`, otherwise the comma list, nothing for none). Client-sent identity headers are removed first, so a forged value never survives.
- **Tier 2, the request context.** `RequestContext` carries `allowed_namespaces`. A request that skipped the auth layer has no marker and fails closed. The final non-empty namespace is validated whatever its source.
- **Derived contexts keep the grant.** Work in another namespace uses `RequestContext::derive_in_namespace(ns)`, which authorizes `ns` first and keeps the restrictions.
- **Services that enforce it:** actors, process groups, object registry, applications (`application_id` is a namespace), key-value, tuple space, workflows, pools, scheduler, blobs and the dashboard. `crates/node/src/namespace_gate.rs` declares, for every gRPC method, where its namespace is authorized, and a test fails if a method has none.
- **Not namespace-scoped, by design:** `NodeService` (system only except `GetHealth`), `SystemService`, `TracingControlService`, `ServiceLinkService`, `WasmRuntimeService` and the typed metric recorders hold node-wide state, not tenant data. `MetricsService.RecordMetric` is tenant-wide.
- A node without authentication serves everything; its point views use the tenant `default`.
- `plexspaces invoke` sends no `x-namespace`, so a token without `"*"` or admin is refused by namespace-enforcing services.

### Namespaces confine API callers and deployed code

The token's `namespaces` limits an **API caller**. The application's **grant** limits its **deployed code**: its own namespace plus the names in `ApplicationSpec.allowed_namespaces` (explicit names only, never `*`, never another tenant, at most 64).

- Every host of guest code builds its context with `RequestContext::deployed_code(tenant, namespace, extras)`: authentication is treated as on, never admin, never internal.
- Messaging is checked on the **sender** side, before the local or remote hop. A target outside the grant gets `NamespaceNotAllowed`, with one fixed text for existing and missing targets, so there is no existence oracle.
- A message claiming a `sender_id` outside the grant is refused. Stopping an actor stays in the own namespace.
- Deploying code does not widen reach: `DeployApplication` and `DeployModule` are tenant-admin methods.

### Link, monitor, unlink, demonitor

Both operands must be in the caller's own namespace (`LinkMonitorDenied`); the grant extras never apply, because a link lets a termination signal reach the operand. The check uses names only, so an existing and a missing actor look alike. The remote half travels on the system-only `PeerLinkActor` / `PeerUnlinkActor` RPCs. `NotifyActorDown` accepts a link EXIT only when this node holds that link, and a monitor DOWN only for a monitor it issued, so a peer cannot forge `__EXIT__`. A watcher monitors at most 1,000 targets and a target has at most 1,000 watchers; an actor has at most 1,000 links. Every failed remote hop returns the fixed text `Send failed: remote node is unavailable` with `INTERNAL`.

### Actor quota

`node.actor_quota` (`default_max_actors`, default 1,000,000 per tenant, plus `tenant_overrides`) caps the actors a tenant has registered on a node, passivated virtual actors included (each costs under 1 KB of registry and metadata when its instances register alike (see [performance](performance.md#passive-virtual-actor-footprint---sections-footprint-passive)), so the default allows about 1 GB per tenant). There is no "unlimited".

### Per-call limits

| Limit | Value |
|---|---|
| `MAX_SHARD_COUNT` (shards per `CreateShardGroup`) | 10,000 |
| `SpawnActors` | 100 requests x 1,000 instances |
| `MAX_SHARD_TIMEOUT_SECS` | 3,600 |
| `MAX_BARRIERS_PER_GROUP`, `MAX_BARRIER_ID_BYTES` | 1,000, 256 |
| `GetActorStates` ids per request | 1,000 |
| List page size | default 100, cap 1,000 |

### Page tokens

List calls page with `page_token` / `next_page_token`. A token is an unsigned position marker (`v1.` plus hex of the last key). That is safe because every query is filtered by the caller's own tenant and namespace and a token naming another tenant or namespace is rejected with `INVALID_ARGUMENT`; a forged token can only move the caller's own sweep. Do not treat the encoding as secret. Codec: `plexspaces_common::paging`.

---

## gRPC and HTTP enforcement

### gRPC authentication (node::grpc_auth)

One layer wraps every gRPC and gRPC-Web service. It caps the request size (5 MiB; larger for the two admin-only module-upload methods) before admitting the caller, validates the credential, strips client identity headers, and stamps them from the claims. A server stream is ended at the token's `exp`. The node refuses to start if a registered service has no policy entry.

| Caller | Proof | Identity the handler sees |
|---|---|---|
| End user | One `Authorization: Bearer` JWT (no cookie on gRPC) | Tenant, user, admin, roles stamped from claims |
| Peer, `internal` | Node token + call kind `internal` | System scope, only where the policy allows |
| Peer, `delegated` | Node token + call kind `delegated` | The tenant, namespace, user and roles it states; never admin |
| Anyone else | none, invalid, expired, foreign key, duplicate, oversized | `UNAUTHENTICATED` (`UNAVAILABLE` if the node has no key) |

#### Method policy table

Every rpc declares who may call it in its proto, with the `plexspaces.security.v1.access` option (`proto/plexspaces/v1/security/access.proto`): `user`, optional `roles`, `node` and `max_request_bytes`. The node reads these once from the descriptors it embeds; there is no second table in Rust, and the admin APIs (`DeployApplication`, `UndeployApplication`, `DeployModule`) are `USER_ACCESS_TENANT_ADMIN` in their protos, enforced by the one middleware rather than in handlers. `grpc_auth::policy_for` maps each `/package.Service/Method` to the result. The standard `grpc.health.v1.Health` rows are the only ones declared in Rust, because that proto is not ours. A built-in rpc without a declaration is unclassified: it is denied, and `Node::start` refuses a mounted service that has one. `max_request_bytes` (0 = 5 MiB) caps one request; tonic applies the largest of a service's methods to the whole service, so a service with a module-sized method hosts only such methods (tested). The module limit is in the proto, so a node built without `wasm` also decodes it on `DeployApplication` (admin only, after authentication). Built-in only: `SYSTEM_ONLY`, node access and `max_request_bytes` are refused in an embedder's declaration.

| User access | Meaning |
|---|---|
| `Public` | No credentials (the built-in table has only `grpc.health.v1.Health/Check`; an embedder may declare more, without roles) |
| `Member` | Any authenticated user; the service scopes data to the tenant |
| `TenantAdmin` | A token with `is_admin`; acts in its own tenant only |
| `SystemOnly` | No user token. There is no platform-operator role yet, so these are unavailable remotely with authentication on |

Node access is `Internal`, `Delegated`, `InternalOrDelegated` or none. `SystemService`, `TracingControlService`, `NodeService` control calls and metric exports are system only. The rejection reasons are counted in `plexspaces_grpc_auth_rejections_total{reason}`.

### HTTP gateway and route tables

With authentication on the HTTP gateway is **default deny**. Every route is declared in a `RouteDecl` table as `Public { reason }` or `Authenticated` (`DASHBOARD_HTTP_ROUTES`, `BLOB_HTTP_ROUTES`, and the node tables in `crates/node/src/route_tables.rs`). Tests run the real gateway: a `Public` row answers without a token and every other row answers 401. A source scan keeps the tables complete in both directions.

#### Route tables

Each HTTP route that does what a gRPC method does applies the same policy row (`crates/node/src/http_routes/policy_gate.rs`). `GET /api/v1/nodes` is system-only, so every user token gets `403`. `GET /metrics` needs a token and returns only the caller's tenant ([metrics](metrics.md)).

The token comes from `Authorization: Bearer` or the `plexspaces_token` cookie; on `/ws` from `?token=` or the header.

#### HTTP status of a failed gRPC call

One function, `plexspaces_grpc_middleware::http_status::http_status_of_code`, maps gRPC codes to HTTP: `InvalidArgument`, `FailedPrecondition`, `OutOfRange` to 400; `Unauthenticated` 401; `PermissionDenied` 403; `NotFound` 404; `AlreadyExists`, `Aborted` 409; `ResourceExhausted` 429; `Cancelled` 499; `Unknown`, `Internal`, `DataLoss` 500; `Unimplemented` 501; `Unavailable` 503; `DeadlineExceeded` 504. gRPC-Web changes the HTTP status only for `Unauthenticated` and `PermissionDenied`; other rejections stay 200 with a `grpc-status` header.

### Embedder services and roles

An application that embeds the node adds its own gRPC services and HTTP routes with `NodeBuilder::with_grpc_service(descriptor_set, mount)` and `NodeBuilder::with_http_route(grpc_method, router)` (`crates/node/src/embedder.rs`). The node's own declarations are never edited: each method declares who may call it in its proto, with the `plexspaces.security.v1.access` option (`proto/plexspaces/v1/security/access.proto`).

```proto
rpc Restart(RestartRequest) returns (RestartReply) {
  option (plexspaces.security.v1.access) = { user: USER_ACCESS_MEMBER, roles: ["operator"] };
}
```

- `user` is `PUBLIC`, `MEMBER` or `TENANT_ADMIN` (the same levels as the built-in table). `roles`, when present, are an any-of check against the token's `roles`; they narrow `user` and never widen it, so a `TENANT_ADMIN` method with `roles` needs both the admin flag and one role.
- Roles come only from the verified token: the JWT `roles` claim (API tokens and OIDC logins mint JWTs, so they carry the minting user's roles). The auth layer strips any client `x-user-roles`, checks the declaration against the verified claims, and stamps the valid roles (`[A-Za-z0-9._-]`, 1-64 bytes, `is_valid_role`) so they ride in `RequestContext.roles` (`ctx.has_role(..)`; empty without authentication; a delegated node call forwards them, see [Actor roles](#actor-roles-the-rbac-facet)). Declared roles use the same charset.
- Registration reads the declarations from the descriptor set (`prost-reflect`: prost drops extension fields). A method without a declaration (or with an unknown or `UNSPECIFIED` level, an empty role, or roles on a `PUBLIC` method), a path that collides with a built-in method, or a service missing from the descriptors fails `Node::start` with a `ConfigError`, so a service never goes live unclassified. Embedder methods are user-facing: peer-node calls (`NodeAccess`) are always refused.
- The gRPC auth layer, the request size limit, the per-tenant rate limit and tracing treat embedder methods exactly like built-in ones (they read the node's `AccessPolicies`).
- An HTTP route names the gRPC method whose declaration it stands for. It is mounted inside the HTTP authentication middleware (always authenticated, so `start` refuses a route that names a `PUBLIC` method, or a method the embedder did not declare) and gated by the same `authorize_in` function the built-in routes use, so gRPC and HTTP cannot drift: no token is 401, a token without the role is 403.
- The mount closure receives a `ServiceMount` that can add gRPC services only, so an embedder cannot serve routes around the gate. Route paths must not overlap the node's own or each other (axum panics at start), and a fallback on the router is not supported.
- Compression and gRPC-Web: wrap the generated server with `plexspaces_grpc_middleware::grpc_web` (the node's own wrapper) and set `accept_compressed`/`send_compressed` on it yourself; those methods exist only on each generated server type, which is why the node's own services use the `add_service!` macro.

Acceptance test: `crates/node/tests/suite/embedder_auth_tests.rs` (an `operator` role over gRPC and HTTP, and a node refusing to start when a method declares nothing).

### Actor roles (the `rbac` facet)

An actor can say "only callers with role X may message me". Declare it with the `rbac` facet; config `{"roles": ["operator"]}`; a caller needs any one of the roles. It is the actor-level twin of the `roles` option on a method.

| Where | How |
|---|---|
| Rust SDK | `#[gen_server_actor(roles = ["operator"])]` (also `#[event_actor]`, `#[fsm_actor]`, `#[workflow_actor]`). A malformed `roles` is a compile error. `#[actor]` does not write the `Actor` impl, so it refuses `roles`; override `Actor::required_roles` instead. Every spawn helper attaches the facet. |
| WASM guests (Python, Go, TypeScript) | In `app-config.toml`: `facets = [{ type = "rbac", config = { roles = ["operator"] } }]`. The guest decorators take no `roles`. |
| Spawn spec / any client | Facet `{type: "rbac", config: {roles: "[\"operator\"]"}}` |

What is checked:
- **Where.** The registry checks every local tell and ask (`ActorRegistry::dispatch_local_message`: gRPC `SendMessage`, HTTP `/api/v1/actors`, WebSocket). It also checks stop, link, unlink, monitor and demonitor (`authorize_control`), because those would otherwise bypass the rule. A refusal is `PERMISSION_DENIED` / HTTP 403 with fixed text that does not name the roles.
- **Who.** A verified user call: authentication on, a user id, not internal, not the system scope. The admin flag does not skip the check. Not checked: actor-to-actor sends, framework signals, deployed guest code and a peer node's hop (they carry a tenant but no user). Tenant, namespace and visibility checks still apply to them.
- **Virtual actors.** The requirement is read from stored metadata before a passivated actor wakes, so a refused caller never activates it.
- **Other nodes.** A delegated node call forwards the user's valid roles (`x-user-roles`; the receiving auth layer keeps only valid names), so the hosting node enforces the same rule. A node token can already mint any user token, so this adds no new trust.
- **Not covered.** Per-handler roles (`roles` on one `#[handler]`); read-only lookups (`GetActor`, `ListActors`, `GetActorStates`) follow the method policy (`MEMBER`, tenant-scoped); an in-process `ActorRef` held by embedding code writes to the mailbox directly (trusted code, not a user call).
- **Not tested end to end.** A guest whose facet comes from app-config is covered by the facet and loader tests, not by a WASM `test.sh` run.

Tests: `crates/actor/src/actor_registry/role_tests.rs`, `crates/actor/tests/suite/actor_factory_impl_tests/built_actor.rs`, `sdks/rust/plexspaces-sdk/tests/rbac_tests.rs`.

### WebSocket upgrade (`/ws`)

The upgrade uses the same authentication as every route. A session cookie is **not** accepted (a cross-site page could open a session with a user's cookie); a revoked token is 401, a failed revocation lookup 503. The `Origin` header is checked against `cors_allowed_origins` and `served_hosts` (403 otherwise). A session ends when its token expires or is revoked. Details: [websocket](websocket.md).

### Thin node registration

A `/ws` client proposes a name, never an identity. The node builds `thin:{tenant}:{client id}` from the verified tenant and ignores any client-supplied address. Registry operations require that the context owns the node id: a tenant owns only ids with its own `thin:{tenant}:` prefix and registers thin nodes only, and no full node may take an id starting with `thin:`. A tenant therefore cannot redirect the dashboard's or the actor service's dialing by registering a chosen address, nor overwrite a real node. Delivery to a thin node checks that the delegated call's tenant equals the session's tenant. Session caps and client id rules: [websocket](websocket.md#session-lifecycle-and-limits).

### Browser access (CORS)

By default no CORS headers are sent, so browsers allow only same-origin pages. To allow another origin:

```yaml
runtime:
  grpc:
    cors_allowed_origins: ["https://console.example.com"]
    served_hosts: ["node1.example.com:8000"]   # Host names this node answers to (closes DNS rebinding)
```

`"*"` allows any origin and is for local development only. Pages under `/apps/` are served with `Content-Security-Policy: sandbox allow-scripts` and `nosniff`, so a deployed page cannot use the visitor's session cookie.

---

## Limits and abuse protection

### Failed-auth limiter

Per client address, a node counts failed authentications and refuses an address that used up its failures **before** reading the token: HTTP and `/ws` get `429` with `Retry-After`, gRPC gets `ResourceExhausted`. Code: `crates/node/src/failed_auth_limiter.rs`.

- **Counts:** bad-signature or malformed tokens (user or node), revoked tokens, failed OIDC callbacks. **Does not count:** expired-but-valid tokens, missing credentials, 403, 429, 503.
- **Limit:** 10 failures per 60-second window per IPv4 address or IPv6 /64, and 100 per /48. At most 64 undecided requests per address.
- **Peer nodes** with a mismatched key during a rotation count too: roll keys so nodes agree quickly.
- **Trusted proxies.** `X-Forwarded-For` is read only when the socket peer is in `runtime.security.trusted_proxies` (IPs or CIDRs; a bad entry stops startup). A proxy on the same host connects from loopback, which is exempt, so list it (for example `["127.0.0.1"]`). The node warns at startup when authentication is on and the list is empty.
- **Caveats.** State is per node (N nodes give an attacker N x 10), and clients sharing one NAT share a count. One limiter instance covers HTTP, gRPC, `/ws` and the blob port.

### Other bounds

- **Slow clients:** 10 s to send the request head, REST bodies may stall at most 30 s between frames, HTTP/2 connections silent for `runtime.grpc.keepalive_interval_seconds` are closed, and `runtime.grpc.max_connections` caps connections per listener.
- **Per-tenant rate limit:** `runtime.grpc.rate_limit` (`requests_per_second`, `burst`), a token bucket keyed by the verified tenant.
- **Deploy archives:** a zip may inflate to at most 200 MiB total, counted on bytes actually inflated; the deploy upload (compressed zip) is capped at 200 MiB, with at most 10,000 entries.
- **Listener:** bound with `SO_REUSEADDR` and no `SO_REUSEPORT`, so another process cannot share the port and receive tokens.
- **Actors never receive credentials:** `authorization`, `cookie`, identity headers and `x-plexspaces-call-kind` are removed before HTTP headers are copied into actor messages.

---

## WASM and deployed code

Guests (Go, Python, TypeScript, Rust WASM) run in a Wasmtime sandbox.

- **Resource limits** (`WasmConfig.limits`, `crates/wasm-runtime/src/resource_limits.rs`): memory, stack, **fuel** (an instruction budget; `0` means unlimited, not recommended for untrusted code), optional per-message execution time, and table size. Defaults in code: 64 MB memory, 8 MB stack, 10 billion fuel, no time limit, 10,000 table elements. An exhausted fuel budget fails the call. When the execution time limit expires, the call fails and the instance is poisoned, so the supervisor restarts the actor. Concurrent instantiations are capped (default 7) so a spawn burst cannot exhaust the node.
- **No ambient authority.** A guest only has the host interfaces linked into it. There is no per-actor capability list beyond them and the declared service links.
- **Fixed scope.** Every host call (key-value, blob, locks, process groups, registry, channels, durability) uses the tenant and namespace the application was deployed under. The `tenant-id` and `namespace` in WIT contexts are ignored; a registry `register` naming another namespace is refused. A WASM instance without a deploy-time tenant is not created.
- **Fixed sender.** Messages a guest sends carry the actor's own id; a supplied sender is overwritten. `forward` is a plain send, so the receiver sees the forwarder.

### WASM Guests: Scope, Sender and Outbound HTTP

`host-http.http-fetch(link-name, ...)` goes through the node-wide `runtime.service_links`, which hold operator credentials. The client treats the guest's request as untrusted ([services](services.md#service-links-and-outbound-http), [http-client README](../crates/http-client/README.md)):

- An application may only use links it declares in `required_service_links`, and `allowed_tenants` is rechecked on every call.
- **Headers:** the guest cannot set `Host`, `Authorization`, `Proxy-Authorization`, `Connection`, `Transfer-Encoding`, `Content-Length`, `Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `Via`, `Expect`, method-override headers, hop-by-hop headers, or any header the link itself sets (denylist, so `Content-Type`, `Accept` and `x-*` still work).
- **Paths:** at most 8 KiB, no control characters, no `..` segment (also encoded), no encoded `.`, `/`, `\` or `%`, no `;` path parameter.
- **Redirects** are followed only within the link's own origin and base path. Bodies are capped at 16 MiB. Defaults: 30 s request timeout, 10 s connect timeout.
- **Circuit breaker:** one per link, shared by tenants, so requests are validated before it is consulted and a 4xx (except 408 and 429) does not count as a failure.
- **SSRF model:** a guest never supplies a destination, only a link name; link base URLs are operator configuration and the operator is trusted to point them at reachable hosts. The client ignores proxy environment variables.
- **Credentials** come from the environment variables a link names; an unset one fails startup unless `optional_credential: true`.

### Persisted Applications

API-deployed applications live in `<runtime.wasm_apps_directory>/<tenant>/<application_id>/` (`app.wasm`, `app-config.toml` recording `tenant_id`). Names pass `validate_application_id` (at most 128 bytes, `[A-Za-z0-9._-]`), removal checks the canonical path before deleting, and symlinked directories are refused. Undeploy removes only the caller's tenant directory. `app-config.toml` is written with a TOML serializer so a hostile value cannot inject keys. An `app-config.toml` that does not parse is a `400`. Static files are served at `/apps/<tenant>/<application_id>/`, so two tenants can use the same id without taking over each other's URL. A flat `<wasm_apps_directory>/<application_id>/` directory is ignored.

An application **is** its `application_id`: the deploy authorizes that one value against the caller's grant, and a duplicate id is refused with `ALREADY_EXISTS` before anything is compiled. Undeploy claims the entry first, cleans up, then removes it; an interrupted undeploy leaves it `Failed`, never stuck in `Stopping`.

### Application seed nodes

`ApplicationSpec.seed_nodes` makes the node dial the listed addresses at deploy time. A deploy arriving through the API may name only addresses in `runtime.security.application_seed_node_allowlist` (exact `host:port`, validated at startup); any other is `PERMISSION_DENIED`. A system administrator and a node without authentication are not restricted, and the operator path (apps directory, release config) connects to anything. The list is empty by default. Multi-node examples therefore need their peers listed once by the operator (see `release-auth.yaml`).

---

## Other surfaces

- **Dashboard pages** are public HTML; path segments are escaped by placement (HTML or JS) when substituted. Dashboard views use the caller's grant; see [services](services.md).
- **Generated certificates** (`CertificateGenerator`, development only) write private keys with mode `0600`.
- **Blob servers** (gRPC and REST) authorize the namespace at one chokepoint; the empty namespace is a scope of its own that only a wildcard grant or admin may name.
- **SWIM peer identity:** a probe reply cannot set a node's identity; a mismatch keeps the probed identity and counts `plexspaces_swim_peer_identity_rejected_total`.
- **`GET /api/v1/dashboard/*`** and other dashboard JSON routes need authentication; HTML pages and assets are public.

---

## Secrets

`runtime.secrets` gives actors and guests read-only, tenant-scoped access to credentials without putting them in code or actor state (`crates/common/src/secrets.rs`):

```yaml
runtime:
  secrets:
    env:                     # or: directory: { path: /run/secrets }
      prefix: ""             # empty = PLEXSPACES_SECRET_
    grants:
      - tenant_id: acme
        names: [db_pass]
```

Exactly one of `env` (variables named `<prefix><TENANT>__<NAME>`) and `directory` (files `<path>/<tenant>/<name>`). The node always wraps the provider in an allow-list, so a name not granted to the tenant is `NotFound`, the same as a missing one: nobody can probe which secrets exist. There is no list and no write. Values never appear in logs (`Secret(***)`).

---

## Reference: config keys and environment variables

Under `runtime.security` (`SecurityConfig`, parsed by `crates/node/src/config/yaml.rs`):

| Key | Meaning |
|---|---|
| `disable_auth` | Authentication off. Development only. With a non-loopback bind it needs the next key |
| `allow_unauthenticated_public_bind` | Permit `disable_auth` on a non-loopback address; logs a warning |
| `allow_insecure_node_transport` | Send node tokens over plaintext to configured seed nodes only |
| `trusted_proxies` | IPs/CIDRs whose `X-Forwarded-For` is trusted |
| `application_seed_node_allowlist` | `host:port` addresses API deploys may name as `seed_nodes` |
| `bootstrap_admin.email`, `bootstrap_admin.tenant_id` | Admin user created at start ([First admin](#first-admin-without-an-identity-provider)) |
| `jwt.enable_jwt`, `jwt.private_key_file`, `jwt.private_key_pem`, `jwt.auto_generate_key` | ES256 key (see [Key Management](#key-management)) |
| `mtls.enable_mtls`, `mtls.ca_certificate`, `mtls.client_certificate`, `mtls.client_private_key` | Outbound node-to-node TLS |
| `mtls.auto_generate_certs`, `mtls.cert_dir` | Development certificates |
| `mtls.inbound_tls` (`off`, `tls`, `mtls`), `mtls.inbound_tls_crl_paths`, `mtls.inbound_tls_reload_interval_seconds` | Inbound listener TLS |
| `oidc.*` | `enabled`, `discovery_url`, `client_id`, `client_secret`, `redirect_uri`, `scopes`, `tenant_claim`, `admin_groups`, `default_tenant_id`, `group_namespaces` |

Other keys referenced above: `runtime.grpc.cors_allowed_origins`, `served_hosts`, `max_connections`, `keepalive_interval_seconds`, `rate_limit`; `node.actor_quota`; `runtime.secrets`; `runtime.wasm_apps_directory`; `runtime.service_links`. `service_identity` is accepted but not read at runtime.

| Environment variable | Use |
|---|---|
| `PLEXSPACES_JWT_PRIVATE_KEY`, `PLEXSPACES_JWT_PRIVATE_KEY_FILE` | ES256 key, when the config sets neither |
| `PLEXSPACES_DISABLE_AUTH` | `1` disables authentication |
| `PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND` | `1` permits it on a non-loopback bind |
| `PLEXSPACES_MTLS_CA_CERT`, `_SERVER_CERT`, `_SERVER_KEY`, `_CERT_DIR` | Fill blank mTLS paths |
| `PLEXSPACES_OIDC_DISCOVERY_URL`, `_CLIENT_ID`, `_CLIENT_SECRET`, `_REDIRECT_URI` | Fill blank OIDC fields |
| `PLEXSPACES_TOKEN` | Bearer token the CLI sends |
| `PLEXSPACES_TLS_CA`, `PLEXSPACES_ALLOW_PLAINTEXT_TOKEN` | CLI trust store and plaintext opt-in |
| `PLEXSPACES_SECRET_<TENANT>__<NAME>` | Default secret variables |
| `PLEXSPACES_JWT_SECRET` | Rejected at startup when authentication is on (HS256 unsupported) |

Metrics for all of the above are in [metrics](metrics.md#metric-families).
