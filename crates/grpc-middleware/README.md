# plexspaces-grpc-middleware

Authentication building blocks shared by the node's HTTP and gRPC surfaces, plus the single-port gRPC + HTTP server builder. It is **not** an interceptor chain: the node's gRPC stack is tower/axum layers in `plexspaces-node` (see [below](#what-lives-in-the-node-not-here)).

```mermaid
flowchart LR
  JWT["jwt + jwt_keys<br/>user tokens (ES256)"] --> STAMP["stamp_identity_headers<br/>x-tenant-id, x-user-id, ..."]
  NT["node_token<br/>node-to-node JWT"] --> NODE
  SLA["service_locator_auth<br/>auth on? which key?"] --> NODE
  STAMP --> NODE["plexspaces-node<br/>grpc_auth + HTTP middleware"]
  SRV["http_server<br/>GrpcHttpServerBuilder"] --> NODE
  ST["http_status<br/>gRPC code to HTTP"] --> NODE
```

## Modules

| Module | What it gives you |
|---|---|
| `jwt`, `jwt_keys` | ES256 only. `JwtKeyPair` (load, generate, JWKS, `kid` = RFC 7638 thumbprint), sign/validate user tokens, `JwtClaimsExt` rules, `stamp_identity_headers`, `forward_identity`, `cap_requested_namespaces` |
| `node_token` | `NodeTokenMinter`: 120 s JWT a node shows its peers (`iss=plexspaces-node`, `aud=plexspaces-node-mesh`, `sub=node:<id>`); `validate_node_token` |
| `service_locator_auth` | `resolve_auth_snapshot`: decides once whether auth is on and loads the JWT key |
| `http_server` | `GrpcHttpServerBuilder` (tonic + axum on one port, CORS, TCP backlog, `wrap_grpc_routes`), `TlsServerConfig`, `origin_is_allowed` for WebSocket `Origin` |
| `http_status` | `http_status_of_code`: the one gRPC-code to HTTP-status table ([security](../../docs/security.md#http-status-of-a-failed-grpc-call)) |
| `cert_gen` | Development CA and server certificates (private keys written 0600) |

## Rules worth knowing

- **One stamping function.** `JwtClaims::stamp_identity_headers` replaces `x-tenant-id`, `x-user-id`, `x-admin`, `x-user-roles`, `x-user-groups`, `x-node-caller` and `x-allowed-namespaces` with verified claims; the HTTP gateway and gRPC layer both use it, so a client cannot forge them. See [Security](../../docs/security.md#jwt-claims-http-and-grpc).
- **Namespace grant.** `JwtClaims::namespaces` holds names or `"*"` (absent = none). `allows_namespace` is the single matching rule (a token reaches only its own tenant; an admin with an empty tenant reaches all). It is stamped as `x-allowed-namespaces`.
- **Key source.** A non-blank `private_key_pem` / `private_key_file` in config wins and the environment is ignored; otherwise `PLEXSPACES_JWT_PRIVATE_KEY[_FILE]` is read. `load_or_generate` publishes a new key with a temp file plus hard link, so nodes starting together on a shared path end with the same key. Only a node with no seed nodes may generate a missing key file.
- **Auth on needs a persistent key** (never a generated ephemeral one; no HS256), or the node refuses to start. The key is needed even with `jwt.enable_jwt: false` because node tokens use it.
- **Token types are separate.** User validators use a 60 s leeway and reject node tokens; `validate_node_token` uses zero leeway and rejects user tokens. A captured node token is replayable until it expires; rotating the JWT key invalidates all of them.
- **Rejections are vague on purpose.** `JwtRejection` shows clients only `missing`, `invalid` or `expired credential`; the detail goes to a debug log.
- **No routes here.** This crate registers no HTTP route; a test fails if production code adds one outside `http_server.rs`.

## What lives in the node, not here

Authentication policy (`plexspaces_node::grpc_auth`), metrics, tracing, the per-tenant rate limit, the failed-auth limit and compression are layers and transport settings of `plexspaces-node`, configured under `runtime.grpc` ([layers](../../docs/installation.md#grpc-server-layers), [compression](../../docs/installation.md#grpc-compression)). The node does not enforce inbound mTLS; outbound inter-node TLS is on only when `security.mtls.enable_mtls` is set. See [Security](../../docs/security.md).

## Tests

`tests/` has ES256 auth, gRPC compression (headers on the wire) and node-token-over-TLS integration tests. `cargo test -p plexspaces-grpc-middleware`.

## Dependencies and dependents

Depends on `plexspaces-proto`, `-common`, `-actor` (`NodeTokenSource`), tonic, axum, `jsonwebtoken`, `p256`, `rcgen`, rustls. Used by `plexspaces-node`, `-services`, `-dashboard`, `-cli`.
