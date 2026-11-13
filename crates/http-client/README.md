# plexspaces-http-client

Resilient outbound HTTP client for the node-wide `runtime.service_links`: retries with full jitter,
a circuit breaker per link, metrics and tracing, and the request validation that keeps a WASM
guest from abusing credentials the operator attached to a link.

## Overview

`ResilientOutboundHttpClient::from_runtime_config` builds one `reqwest` client and one circuit
breaker per HTTP link. It implements `plexspaces_actor::OutboundHttpClient`, which the WASM host
(`host-http.http-fetch`) and the Rust SDK call with a link name and a request.

## Behaviour

| Concern | Rule |
|---|---|
| Request validation | Method, body size (16 MiB) and `path_and_query` are checked **before** the circuit breaker is consulted, so a malformed request neither counts as a failure nor uses a half-open probe slot. |
| Paths | At most 8 KiB, no control characters, no `..` segment (also percent-encoded or with `\`), no encoded `.`, `/`, `\` or `%` (`%2e`, `%2f`, `%5c`, `%25`) and no `;` path parameter in the path. The query is not restricted beyond control characters. |
| Headers | Guests cannot set `Host`, `Authorization` (even when the link sets none), `Proxy-Authorization`, `Connection`, `Transfer-Encoding`, `Content-Length`, `Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `X-Original-URL`, `X-Rewrite-URL`, `X-HTTP-Method-Override`, `Via`, `Expect`, other hop-by-hop headers, or any header the link sets. A denylist, so `Content-Type`, `Accept` and custom `x-*` headers still pass. |
| Link headers | `default_headers`, the API key and the bearer token are parsed once at startup; an invalid header name or value fails `from_runtime_config` instead of being dropped. Credential values are marked sensitive. |
| Circuit breaker | One per link, shared by every tenant using it. Only 5xx, 408 and 429 count as link failures; other 4xx answers are the peer rejecting the request and count as success. Each admission is a `BreakerPermit`: it ends in a success or failure verdict, or gives its half-open probe slot back when dropped (cancelled call). |
| Timeouts | The policy's `request_timeout` and `connect_timeout`; when unset, 30 s per attempt and 10 s to connect. |
| Redirects | Followed only within the link's origin **and base path**, up to the policy's `max_redirects` (default 10); otherwise the 3xx is returned. |
| Tenants | `link_allows_tenant(link, tenant)` implements the link's `allowed_tenants` (empty = every tenant); `HostFunctions::http_fetch` calls it on every request. `validate_application_service_links(runtime, tenant, required)` applies the same list at deploy time. |
| Logging | The tracing span carries the method and the first 128 characters of the path, never the query. |

## Usage

```rust,ignore
use plexspaces_actor::{OutboundHttpClient, OutboundHttpRequest};
use plexspaces_http_client::ResilientOutboundHttpClient;

let client = ResilientOutboundHttpClient::from_runtime_config(&runtime_config)?;
if client.link_allows_tenant("weather-api", "acme") {
    let response = client.execute("weather-api", request).await?;
}
```

## Metrics

`plexspaces_outbound_http_request_seconds`, `plexspaces_outbound_http_success_total`,
`plexspaces_outbound_http_errors_total{kind}`, `plexspaces_outbound_http_retry_total` and
`plexspaces_outbound_http_circuit_reject_total`, all labelled with the (operator-defined) link
name.

## References

- [Services: service links and outbound HTTP](../../docs/services.md#service-links-and-outbound-http)
- [Security: WASM guests, sender and outbound HTTP](../../docs/security.md#wasm-guests-scope-sender-and-outbound-http)
- [Architecture](../../docs/architecture.md)
