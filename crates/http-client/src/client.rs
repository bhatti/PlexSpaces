// SPDX-License-Identifier: AGPL-3.0-or-later

//! Resilient outbound HTTP client: circuit breaker, retries, metrics, tracing.

use crate::error::OutboundHttpConfigError;
use crate::policy::{
    circuit_breaker_for_link, effective_max_attempts, resolve_policy_for_link, tenant_allowed,
};
use crate::retry::{backoff_duration_for_attempt, method_allows_retry, status_is_retriable};
use async_trait::async_trait;
use plexspaces_actor::{
    HttpHeader, OutboundHttpClient, OutboundHttpClientError as CoreOutboundError,
    OutboundHttpRequest, OutboundHttpResponse,
};
use plexspaces_common::circuit_breaker::CircuitBreaker;
use plexspaces_proto::common::v1::RetryPolicy;
use plexspaces_proto::node::v1::{OutboundTransport, RuntimeConfig, ServiceLinkConfig};
use rand::thread_rng;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::{field::Empty, Instrument};

/// Maximum response body size (16 MiB) to bound memory from untrusted peers.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum request body size (16 MiB). The body is held in memory and re-sent on each retry.
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum length of `path_and_query`; far above any real API path, well below proxy limits.
const MAX_PATH_AND_QUERY_BYTES: usize = 8 * 1024;

/// Characters of the request path that appear in the tracing span; the query string, which
/// often carries tokens, is never logged.
const MAX_LOGGED_PATH_CHARS: usize = 128;

/// Redirect hops followed when the link's policy sets no `max_redirects`. Redirects are only
/// ever followed within the link's own origin and base path.
const DEFAULT_MAX_REDIRECTS: usize = 10;

/// Whole-request timeout (connect, headers and body, per attempt) when the link's policy sets
/// none: a stalled peer must not hold a guest call, a retry loop and a breaker probe forever.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Connect timeout when the link's policy sets none.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Request headers a guest may not set. The host controls routing, credentials and framing;
/// the proxy-style headers (`forwarded`, `x-real-ip`, `x-original-url`, `x-rewrite-url`,
/// `via`) and `x-http-method-override` would let a guest change what the peer or an
/// intermediary believes about the request; `expect` makes the peer wait for a body
/// continuation the client does not drive. Headers the link itself sets (API keys) and
/// `X-Forwarded-*` are also refused; see [`guest_header_allowed`]. A denylist rather than an
/// allowlist so guests keep arbitrary application headers (`content-type`, `accept`, custom
/// `x-*`).
const GUEST_DENIED_HEADERS: &[&str] = &[
    "host",
    "authorization",
    "proxy-authorization",
    "connection",
    "proxy-connection",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "forwarded",
    "x-real-ip",
    "x-original-url",
    "x-rewrite-url",
    "x-http-method-override",
    "via",
    "expect",
];

/// Per-link resolved configuration and breaker.
struct ResolvedLink {
    base_url: String,
    policy: plexspaces_proto::node::v1::ClientTransportPolicy,
    reqwest: reqwest::Client,
    breaker: Arc<CircuitBreaker>,
    /// Headers the link sets on every request (parsed once at startup).
    link_headers: HeaderMap,
    /// Set when an optional credential variable was unset at startup: every call fails with it.
    missing_credential: Option<String>,
    /// Tenants allowed to use the link; empty allows all.
    allowed_tenants: Vec<String>,
}

/// Outbound HTTP client built from [`RuntimeConfig`](plexspaces_proto::node::v1::RuntimeConfig).
#[derive(Clone)]
pub struct ResilientOutboundHttpClient {
    links: Arc<HashMap<String, ResolvedLink>>,
}

impl ResilientOutboundHttpClient {
    /// True if there are no resolvable HTTP links.
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// Build catalog from runtime config (HTTP links only). Skips invalid entries with tracing
    /// warnings, except a link whose configured headers are not valid HTTP headers: that fails
    /// the build, because dropping a credential header silently would send requests the
    /// operator believes are authenticated without it.
    ///
    /// ## Errors
    /// [`OutboundHttpConfigError`]: an invalid header, a credential environment variable that is
    /// unset or empty (the node must not start, or the link would send unauthenticated
    /// requests), or a client that cannot be built.
    pub fn from_runtime_config(runtime: &RuntimeConfig) -> Result<Self, OutboundHttpConfigError> {
        let mut map = HashMap::new();
        let mut any_http_declared = false;
        for link in &runtime.service_links {
            if link.name.is_empty() {
                tracing::warn!("service_links: skipping entry with empty name");
                continue;
            }
            let transport = OutboundTransport::try_from(link.transport)
                .unwrap_or(OutboundTransport::OutboundTransportUnspecified);
            // Recorded before any base_url skip: the final error below needs to know that an
            // HTTP link was declared even if every one was skipped.
            let declared_http = declares_http(&transport);
            any_http_declared |= declared_http;
            if !declared_http {
                tracing::debug!(
                    link = %link.name,
                    ?transport,
                    "service link transport not HTTP; skipped for outbound HTTP client"
                );
                continue;
            }
            if let Some(resolved) = ResolvedLink::try_from_config(runtime, link)? {
                map.insert(link.name.clone(), resolved);
            }
        }
        if any_http_declared && map.is_empty() {
            return Err(OutboundHttpConfigError::NoUsableLink);
        }
        Ok(Self {
            links: Arc::new(map),
        })
    }
}

/// Whether a link with `transport` is served by this client (unspecified defaults to HTTP).
fn declares_http(transport: &OutboundTransport) -> bool {
    matches!(
        transport,
        OutboundTransport::OutboundTransportHttp | OutboundTransport::OutboundTransportUnspecified
    )
}

impl ResolvedLink {
    /// Resolves one HTTP link. `Ok(None)` means the entry is skipped with a warning (empty or
    /// unparsable `base_url`); a failure to build the client or parse its headers is a hard
    /// error, never a skip, so a misconfigured credential cannot silently disappear.
    fn try_from_config(
        runtime: &RuntimeConfig,
        link: &ServiceLinkConfig,
    ) -> Result<Option<Self>, OutboundHttpConfigError> {
        if link.base_url.is_empty() {
            tracing::warn!(link = %link.name, "service_links: empty base_url, skip");
            return Ok(None);
        }
        let origin = match reqwest::Url::parse(&link.base_url) {
            Ok(url) => url,
            Err(e) => {
                tracing::warn!(link = %link.name, error = %e, "service_links: unparsable base_url, skip");
                return Ok(None);
            }
        };
        let policy = resolve_policy_for_link(runtime, link);
        let reqwest = build_reqwest_client(&policy, origin).map_err(|e| {
            OutboundHttpConfigError::ClientBuild {
                link: link.name.clone(),
                detail: e.to_string(),
            }
        })?;
        let cb_cfg = circuit_breaker_for_link(&link.name, &policy);
        let breaker = Arc::new(CircuitBreaker::new(cb_cfg));
        let (link_headers, missing_credential) = match resolve_link_headers(link) {
            Ok(headers) => (headers, None),
            Err(error @ OutboundHttpConfigError::MissingCredential { .. })
                if link.optional_credential =>
            {
                tracing::warn!(link = %link.name, %error, "optional credential unset; calls on this link will fail");
                (HeaderMap::new(), Some(error.to_string()))
            }
            Err(error) => return Err(error),
        };
        Ok(Some(Self {
            base_url: link.base_url.trim_end_matches('/').to_string(),
            policy,
            reqwest,
            breaker,
            link_headers,
            missing_credential,
            allowed_tenants: link.allowed_tenants.clone(),
        }))
    }
}

/// Parses the headers a link sets on every request. An invalid header name or value is an
/// error naming the link and header; a credential variable that is unset or empty is an error
/// naming the link and variable (a link that silently sent no credential would look
/// authenticated to the operator).
fn resolve_link_headers(link: &ServiceLinkConfig) -> Result<HeaderMap, OutboundHttpConfigError> {
    let mut headers = HeaderMap::new();
    // Every value is sensitive: a default header may carry a secret and sensitive values stay
    // out of debug output.
    let mut insert = |name: &str, value: &str| -> Result<(), OutboundHttpConfigError> {
        let invalid = |part: &'static str| OutboundHttpConfigError::InvalidHeader {
            link: link.name.clone(),
            header: name.to_string(),
            part,
        };
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid("name"))?;
        let mut header_value = HeaderValue::from_str(value).map_err(|_| invalid("value"))?;
        header_value.set_sensitive(true);
        headers.insert(header_name, header_value);
        Ok(())
    };
    let credential = |field: &'static str, env_var: &str| match std::env::var(env_var) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(OutboundHttpConfigError::MissingCredential {
            link: link.name.clone(),
            field,
            env_var: env_var.to_string(),
        }),
    };
    for (k, v) in &link.default_headers {
        insert(k, v)?;
    }
    if let (Some(name), Some(env_var)) = (
        link.api_key_header_name.as_deref(),
        link.api_key_env_var.as_deref(),
    ) {
        insert(name, &credential("api_key_env_var", env_var)?)?;
    }
    if let Some(env_var) = link.bearer_token_env_var.as_deref() {
        let token = credential("bearer_token_env_var", env_var)?;
        insert("Authorization", &format!("Bearer {token}"))?;
    }
    Ok(headers)
}

/// Follows redirects only inside the link's own origin and base path, up to `max_redirects`
/// hops. A redirect anywhere else is not followed (the caller gets the 3xx response): link
/// credentials and API-key headers must not travel to a host or API area the operator never
/// configured, and the redirect target could be an internal address.
fn link_scope_redirect_policy(base: reqwest::Url, max_redirects: usize) -> Policy {
    Policy::custom(move |attempt| {
        if attempt.previous().len() >= max_redirects {
            attempt.error("too many redirects")
        } else if within_link_scope(attempt.url(), &base) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

fn within_link_scope(target: &reqwest::Url, base: &reqwest::Url) -> bool {
    same_origin(target, base) && path_within(target.path(), base.path())
}

/// Whether `path` is `base_path` itself or below it, on a segment boundary.
fn path_within(path: &str, base_path: &str) -> bool {
    let base_path = base_path.trim_end_matches('/');
    base_path.is_empty()
        || path == base_path
        || path
            .strip_prefix(base_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn build_reqwest_client(
    policy: &plexspaces_proto::node::v1::ClientTransportPolicy,
    base: reqwest::Url,
) -> Result<reqwest::Client, reqwest::Error> {
    let connect_timeout = policy
        .connect_timeout
        .as_ref()
        .and_then(nonzero_duration)
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
    let b = reqwest::Client::builder()
        .user_agent(concat!(
            "plexspaces-http-client/",
            env!("CARGO_PKG_VERSION")
        ))
        // Keep test and embedded-node initialization deterministic on macOS and avoid
        // reqwest/system-configuration proxy autodiscovery panics.
        .no_proxy()
        .connect_timeout(connect_timeout);
    let max_redirects = if policy.max_redirects > 0 {
        policy.max_redirects as usize
    } else {
        DEFAULT_MAX_REDIRECTS
    };
    b.redirect(link_scope_redirect_policy(base, max_redirects))
        .build()
}

fn proto_duration_to_std(d: &prost_types::Duration) -> Duration {
    let s = d.seconds.max(0) as u64;
    let ns = d.nanos.max(0) as u32;
    Duration::new(s, ns)
}

/// The duration, or `None` for a zero or negative one (which means "not set", not "time out
/// immediately").
fn nonzero_duration(d: &prost_types::Duration) -> Option<Duration> {
    Some(proto_duration_to_std(d)).filter(|d| !d.is_zero())
}

/// Whether a response status counts against the link's circuit breaker. 5xx, 408 and 429 say
/// the peer is unhealthy or overloaded; any other 4xx is the peer correctly rejecting this
/// request, so a guest sending bad requests cannot open the breaker for every tenant.
fn status_counts_as_link_failure(status: u16) -> bool {
    status >= 500 || status == 408 || status == 429
}

/// A claimed circuit-breaker admission. It must end in a success or failure verdict; dropping
/// it unsettled (the call was cancelled, or ended without learning anything about the peer)
/// gives back the half-open probe slot so abandoned calls cannot wedge the breaker that every
/// tenant using the link shares.
struct BreakerPermit {
    breaker: Arc<CircuitBreaker>,
    epoch: u64,
    settled: bool,
}

impl BreakerPermit {
    /// Asks the breaker for admission; `None` when it is open (or its probe slots are taken).
    async fn acquire(breaker: &Arc<CircuitBreaker>) -> Option<Self> {
        let epoch = breaker.admit().await?;
        Some(Self {
            breaker: breaker.clone(),
            epoch,
            settled: false,
        })
    }

    async fn success(mut self) {
        self.settled = true;
        self.breaker.record_success().await;
    }

    async fn failure(mut self) {
        self.settled = true;
        self.breaker.record_failure().await;
    }
}

impl Drop for BreakerPermit {
    fn drop(&mut self) {
        if !self.settled {
            self.breaker.release_probe(self.epoch);
        }
    }
}

/// The parts of a request that are checked and derived before the breaker is consulted.
struct ValidatedRequest {
    method: reqwest::Method,
    url: String,
}

/// Checks the request itself. A malformed request is the caller's mistake, not the link's
/// failure, so this runs before the circuit breaker is consulted: it must neither count
/// against the breaker nor use up one of its half-open probe slots.
fn validate_request(
    link: &ResolvedLink,
    request: &OutboundHttpRequest,
) -> Result<ValidatedRequest, CoreOutboundError> {
    let method = reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|_| {
        CoreOutboundError::RequestFailed(format!("invalid HTTP method {}", request.method))
    })?;
    if request.body.len() > MAX_REQUEST_BODY_BYTES {
        return Err(CoreOutboundError::RequestFailed(format!(
            "request body is {} bytes, the maximum is {} bytes",
            request.body.len(),
            MAX_REQUEST_BODY_BYTES
        )));
    }
    validate_path_and_query(&request.path_and_query).map_err(CoreOutboundError::InvalidUrl)?;
    Ok(ValidatedRequest {
        method,
        url: join_url(&link.base_url, &request.path_and_query),
    })
}

#[async_trait]
impl OutboundHttpClient for ResilientOutboundHttpClient {
    async fn execute(
        &self,
        link_name: &str,
        request: OutboundHttpRequest,
    ) -> Result<OutboundHttpResponse, CoreOutboundError> {
        let link = self
            .links
            .get(link_name)
            .ok_or_else(|| CoreOutboundError::UnknownLink(link_name.to_string()))?;
        if let Some(missing) = &link.missing_credential {
            return Err(CoreOutboundError::RequestFailed(missing.clone()));
        }
        let validated = validate_request(link, &request)?;

        // Created after validation so nothing guest-supplied and unchecked reaches the logs.
        let span = tracing::info_span!(
            "outbound_http",
            link = link_name,
            method = %validated.method,
            path = %loggable_path(&request.path_and_query),
            status = Empty,
            retry_attempt = Empty,
        );
        send_through_breaker(link, link_name, &request, validated)
            .instrument(span)
            .await
    }

    async fn link_allows_tenant(&self, link_name: &str, tenant_id: &str) -> bool {
        self.links
            .get(link_name)
            .is_some_and(|link| tenant_allowed(&link.allowed_tenants, tenant_id))
    }
}

/// Sends a validated request under the link's circuit breaker, retrying per its policy.
/// Every path out of here settles the breaker permit or releases it.
async fn send_through_breaker(
    link: &ResolvedLink,
    link_name: &str,
    request: &OutboundHttpRequest,
    validated: ValidatedRequest,
) -> Result<OutboundHttpResponse, CoreOutboundError> {
    let Some(permit) = BreakerPermit::acquire(&link.breaker).await else {
        metrics::counter!(
            "plexspaces_outbound_http_circuit_reject_total",
            "link" => link_name.to_string()
        )
        .increment(1);
        return Err(CoreOutboundError::CircuitOpen {
            link: link_name.to_string(),
            detail: "breaker rejected".to_string(),
        });
    };

    // Not spawned: the `status` and `retry_attempt` fields are recorded on `Span::current()`,
    // which is the span of the future `execute` instruments.
    let attempts = Attempt::new(link, link_name, request, &validated);
    let mut last_err: Option<String> = None;
    for attempt in 1..=attempts.max_attempts {
        tracing::Span::current().record("retry_attempt", attempt);
        match attempts.send_once().await {
            Ok(r) => {
                let status = r.status().as_u16();
                tracing::Span::current().record("status", status);
                if attempts.may_retry(status_is_retriable(status), attempt) {
                    attempts.back_off_and_record_retry(attempt).await;
                    last_err = Some(format!("HTTP {status}"));
                    continue;
                }
                return attempts.finish_response(r, status, permit).await;
            }
            Err(e) => {
                tracing::Span::current().record("status", "error");
                let msg = e.to_string();
                let transient = e.is_timeout() || e.is_connect() || e.is_request();
                if attempts.may_retry(transient, attempt) {
                    attempts.back_off_and_record_retry(attempt).await;
                    last_err = Some(msg);
                    continue;
                }
                return attempts.fail_request(permit, last_err.unwrap_or(msg)).await;
            }
        }
    }

    // Defensive guard: unreachable today (`max_attempts` >= 1 and the last attempt never
    // retries, so it always returns above), kept so the permit is settled on any exit.
    permit.failure().await;
    Err(CoreOutboundError::RequestFailed(
        last_err.unwrap_or_else(|| "exhausted retries".to_string()),
    ))
}

/// Everything one request needs across its attempts, resolved once and borrowed from the
/// caller so an attempt allocates only what it did before (a header map and body copy).
///
/// A struct of borrows rather than a closure or a spawned task: the permit settlement and the
/// `Span::current()` records must stay in the instrumented future, and the permit is moved
/// into exactly one of `finish_response` / `fail_request` (or settled after exhaustion).
struct Attempt<'a> {
    link: &'a ResolvedLink,
    link_name: &'a str,
    request: &'a OutboundHttpRequest,
    validated: &'a ValidatedRequest,
    headers: HeaderMap,
    timeout: Duration,
    retry_policy: Option<&'a RetryPolicy>,
    max_attempts: u32,
    allow_retry: bool,
}

impl<'a> Attempt<'a> {
    fn new(
        link: &'a ResolvedLink,
        link_name: &'a str,
        request: &'a OutboundHttpRequest,
        validated: &'a ValidatedRequest,
    ) -> Self {
        let retry_policy = link.policy.retry.as_ref();
        Self {
            link,
            link_name,
            request,
            validated,
            headers: collect_headers(request, &link.link_headers),
            timeout: link
                .policy
                .request_timeout
                .as_ref()
                .and_then(nonzero_duration)
                .unwrap_or(DEFAULT_REQUEST_TIMEOUT),
            retry_policy,
            max_attempts: effective_max_attempts(retry_policy),
            allow_retry: retry_policy
                .map(|p| method_allows_retry(&request.method, p))
                .unwrap_or(false),
        }
    }

    /// Whether a failure that is `retriable` by kind may be retried after `attempt`.
    fn may_retry(&self, retriable: bool, attempt: u32) -> bool {
        retriable && self.allow_retry && attempt < self.max_attempts
    }

    /// Sends the request once and records its duration, whatever the outcome.
    async fn send_once(&self) -> Result<reqwest::Response, reqwest::Error> {
        let mut rb = self
            .link
            .reqwest
            .request(self.validated.method.clone(), &self.validated.url)
            .headers(self.headers.clone())
            .timeout(self.timeout);
        if !self.request.body.is_empty() {
            rb = rb.body(self.request.body.clone());
        }
        let t0 = std::time::Instant::now();
        let resp = rb.send().await;
        metrics::histogram!(
            "plexspaces_outbound_http_request_seconds",
            "link" => self.link_name.to_string()
        )
        .record(t0.elapsed().as_secs_f64());
        resp
    }

    /// Counts the retry and sleeps the policy's backoff for `attempt`.
    async fn back_off_and_record_retry(&self, attempt: u32) {
        metrics::counter!(
            "plexspaces_outbound_http_retry_total",
            "link" => self.link_name.to_string()
        )
        .increment(1);
        if let Some(p) = self.retry_policy {
            let delay = backoff_duration_for_attempt(p, attempt, &mut thread_rng());
            tokio::time::sleep(delay).await;
        }
    }

    /// Reads the final response and settles the permit: a body failure and a link-failure
    /// status count against the breaker, any other status (4xx included) counts for it.
    async fn finish_response(
        &self,
        r: reqwest::Response,
        status: u16,
        permit: BreakerPermit,
    ) -> Result<OutboundHttpResponse, CoreOutboundError> {
        let response_headers: Vec<HttpHeader> = r
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str().ok().map(|s| HttpHeader {
                    key: k.to_string(),
                    value: s.to_string(),
                })
            })
            .collect();
        let body = match read_body_capped(r, MAX_BODY_BYTES).await {
            Ok(b) => b,
            Err(BodyReadError::TooLarge) => {
                permit.failure().await;
                record_error(self.link_name, "body_too_large");
                return Err(CoreOutboundError::BodyTooLarge);
            }
            Err(BodyReadError::Transport(msg)) => {
                permit.failure().await;
                return Err(CoreOutboundError::RequestFailed(msg));
            }
        };

        if status >= 400 {
            record_error(self.link_name, "http_status");
        } else {
            metrics::counter!(
                "plexspaces_outbound_http_success_total",
                "link" => self.link_name.to_string()
            )
            .increment(1);
        }
        if status_counts_as_link_failure(status) {
            permit.failure().await;
        } else {
            // The peer answered; a 4xx about this request says nothing against its health.
            permit.success().await;
        }

        Ok(OutboundHttpResponse {
            request_id: self.request.request_id.clone(),
            status: status as u32,
            headers: response_headers,
            body,
        })
    }

    /// Ends the request with a transport failure: counts against the breaker.
    async fn fail_request(
        &self,
        permit: BreakerPermit,
        msg: String,
    ) -> Result<OutboundHttpResponse, CoreOutboundError> {
        permit.failure().await;
        record_error(self.link_name, "request");
        Err(CoreOutboundError::RequestFailed(msg))
    }
}

fn record_error(link_name: &str, kind: &'static str) {
    metrics::counter!(
        "plexspaces_outbound_http_errors_total",
        "link" => link_name.to_string(),
        "kind" => kind
    )
    .increment(1);
}

/// The request path without query or fragment, cut to [`MAX_LOGGED_PATH_CHARS`] characters.
fn loggable_path(path_and_query: &str) -> &str {
    let path = path_and_query.split(['?', '#']).next().unwrap_or_default();
    match path.char_indices().nth(MAX_LOGGED_PATH_CHARS) {
        Some((end, _)) => &path[..end],
        None => path,
    }
}

fn join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

/// Rejects a `path_and_query` that is too long, contains control characters, or could name a
/// different resource than it looks like: a `..` segment (also written percent-encoded or with
/// `\`), an encoded dot, slash, backslash or percent sign in the path (`%2e`, `%2f`, `%5c`,
/// `%25`, which a peer or proxy may decode a second time), or a `;` path parameter in a
/// segment. The query string may use any of these.
fn validate_path_and_query(path_and_query: &str) -> Result<(), String> {
    if path_and_query.len() > MAX_PATH_AND_QUERY_BYTES {
        return Err(format!(
            "path_and_query is {} bytes, the maximum is {} bytes",
            path_and_query.len(),
            MAX_PATH_AND_QUERY_BYTES
        ));
    }
    if path_and_query.chars().any(char::is_control) {
        return Err("path_and_query contains a control character".to_string());
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or_default();
    let lowered = path.to_ascii_lowercase();
    if ["%2e", "%2f", "%5c", "%25"]
        .iter()
        .any(|escape| lowered.contains(escape))
    {
        return Err(
            "path_and_query contains an encoded '.', '/', '\\' or '%' in the path".to_string(),
        );
    }
    if path.contains(';') {
        return Err("path_and_query contains a ';' path parameter".to_string());
    }
    let decoded = percent_decode(path);
    if decoded
        .split(|byte| matches!(byte, b'/' | b'\\'))
        .any(|segment| segment == b"..")
    {
        return Err("path_and_query contains a '..' segment".to_string());
    }
    Ok(())
}

/// Decodes `%XX` escapes; a malformed escape is kept as written.
fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(value) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Whether a guest-supplied header may be sent: not one of the host-controlled names, not
/// `X-Forwarded-*`, and not a header the link itself sets (API keys, `Authorization`).
/// `authorization` is denied even when the link sets none: guests never carry credentials.
fn guest_header_allowed(name: &HeaderName, link_headers: &HeaderMap) -> bool {
    let name_str = name.as_str();
    !GUEST_DENIED_HEADERS.contains(&name_str)
        && !name_str.starts_with("x-forwarded-")
        && !link_headers.contains_key(name)
}

fn collect_headers(req: &OutboundHttpRequest, link_headers: &HeaderMap) -> HeaderMap {
    let mut m = link_headers.clone();
    for h in &req.headers {
        if let (Ok(n), Ok(val)) = (
            HeaderName::from_bytes(h.key.as_bytes()),
            HeaderValue::from_str(&h.value),
        ) {
            if guest_header_allowed(&n, link_headers) {
                m.insert(n, val);
            } else {
                tracing::debug!(header = %n, "dropping guest header the host controls");
            }
        }
    }
    m
}

enum BodyReadError {
    TooLarge,
    Transport(String),
}

/// Reads the response body, refusing it as soon as it is known to exceed `limit`: from
/// `Content-Length` before any byte is buffered, otherwise while streaming.
async fn read_body_capped(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(BodyReadError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| BodyReadError::Transport(e.to_string()))?
    {
        if body.len() + chunk.len() > limit {
            return Err(BodyReadError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::circuitbreaker::prv::{CircuitBreakerConfig, FailureStrategy};

    #[test]
    fn join_url_paths() {
        assert_eq!(join_url("https://a.com", "/x"), "https://a.com/x");
        assert_eq!(join_url("https://a.com/", "y"), "https://a.com/y");
    }

    #[test]
    fn path_and_query_accepts_ordinary_paths() {
        for ok in [
            "/v1/items",
            "v1/items?limit=10&after=a..b",
            "/a/b..c/d",
            "/a/%41",
            "/",
            "/search?q=a%25b;c%2fd",
        ] {
            assert!(validate_path_and_query(ok).is_ok(), "{ok} is valid");
        }
    }

    #[test]
    fn path_and_query_rejects_traversal_in_every_spelling() {
        let dotdot = "path_and_query contains a '..' segment";
        let encoded = "path_and_query contains an encoded '.', '/', '\\' or '%' in the path";
        for (bad, reason) in [
            ("/../admin", dotdot),
            ("/a/../../admin", dotdot),
            ("..", dotdot),
            ("/a/%2e%2e/admin", encoded),
            ("/a/%2E%2e/admin", encoded),
            ("/a/..%2fadmin", encoded),
            ("/a/..%5cadmin", encoded),
            ("/a\\..\\admin", dotdot),
            ("/a/%2e%2e", encoded),
        ] {
            assert_eq!(
                validate_path_and_query(bad).unwrap_err(),
                reason,
                "{bad} climbs out"
            );
        }
    }

    #[test]
    fn path_and_query_rejects_double_encoding_encoded_delimiters_and_path_parameters() {
        let encoded = "path_and_query contains an encoded '.', '/', '\\' or '%' in the path";
        let parameter = "path_and_query contains a ';' path parameter";
        for (bad, reason) in [
            ("/a/%252e%252e/admin", encoded),
            ("/a/%25", encoded),
            ("/a%2fb", encoded),
            ("/a%2Fb", encoded),
            ("/a/%2e/b", encoded),
            ("/a/..;/admin", parameter),
            ("/a;jsessionid=1/b", parameter),
        ] {
            assert_eq!(
                validate_path_and_query(bad).unwrap_err(),
                reason,
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn path_and_query_rejects_control_characters_and_oversize() {
        let control = "path_and_query contains a control character";
        assert_eq!(
            validate_path_and_query("/a\r\nX-Injected: 1").unwrap_err(),
            control
        );
        assert_eq!(validate_path_and_query("/a\0b").unwrap_err(), control);
        let long = format!("/{}", "a".repeat(MAX_PATH_AND_QUERY_BYTES));
        assert_eq!(
            validate_path_and_query(&long).unwrap_err(),
            format!(
                "path_and_query is {} bytes, the maximum is {} bytes",
                MAX_PATH_AND_QUERY_BYTES + 1,
                MAX_PATH_AND_QUERY_BYTES
            )
        );
        let at_limit = format!("/{}", "a".repeat(MAX_PATH_AND_QUERY_BYTES - 1));
        assert!(validate_path_and_query(&at_limit).is_ok());
    }

    #[test]
    fn percent_decode_keeps_malformed_escapes() {
        assert_eq!(percent_decode("a%2eb"), b"a.b");
        assert_eq!(percent_decode("a%zzb%"), b"a%zzb%");
        assert_eq!(percent_decode("%2"), b"%2");
    }

    #[test]
    fn logged_path_drops_the_query_and_is_truncated() {
        assert_eq!(loggable_path("/v1/items?token=secret#frag"), "/v1/items");
        let long = format!("/{}", "a".repeat(500));
        assert_eq!(loggable_path(&long).chars().count(), MAX_LOGGED_PATH_CHARS);
        let multibyte = "é".repeat(500);
        assert_eq!(
            loggable_path(&multibyte).chars().count(),
            MAX_LOGGED_PATH_CHARS
        );
    }

    fn header(key: &str, value: &str) -> HttpHeader {
        HttpHeader {
            key: key.to_string(),
            value: value.to_string(),
        }
    }

    fn request_with(headers: Vec<HttpHeader>) -> OutboundHttpRequest {
        OutboundHttpRequest {
            request_id: String::new(),
            method: "GET".to_string(),
            path_and_query: "/".to_string(),
            headers,
            body: vec![],
        }
    }

    fn link_headers(pairs: &[(&str, &str)]) -> HeaderMap {
        resolve_link_headers(&ServiceLinkConfig {
            name: "l".to_string(),
            default_headers: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        })
        .expect("valid link headers")
    }

    #[test]
    fn guest_headers_cannot_override_link_or_host_controlled_headers() {
        let link = link_headers(&[
            ("Authorization", "Bearer link-token"),
            ("X-Api-Key", "link-key"),
        ]);
        let guest = request_with(vec![
            header("authorization", "Bearer stolen"),
            header("X-API-KEY", "guest-key"),
            header("Host", "evil.example"),
            header("Connection", "upgrade"),
            header("Transfer-Encoding", "chunked"),
            header("Content-Length", "0"),
            header("X-Forwarded-For", "10.0.0.1"),
            header("X-Request-Tag", "kept"),
        ]);

        let m = collect_headers(&guest, &link);

        assert_eq!(m.get("authorization").unwrap(), "Bearer link-token");
        assert_eq!(m.get("x-api-key").unwrap(), "link-key");
        assert_eq!(m.get("x-request-tag").unwrap(), "kept");
        for denied in [
            "host",
            "connection",
            "transfer-encoding",
            "content-length",
            "x-forwarded-for",
        ] {
            assert!(m.get(denied).is_none(), "{denied} must not reach the peer");
        }
    }

    #[test]
    fn guests_cannot_send_authorization_or_proxy_style_headers_even_when_the_link_sets_none() {
        let guest = request_with(vec![
            header("Authorization", "Bearer guest"),
            header("Forwarded", "for=10.0.0.1"),
            header("X-Real-IP", "10.0.0.1"),
            header("X-Original-URL", "/admin"),
            header("X-Rewrite-URL", "/admin"),
            header("X-HTTP-Method-Override", "DELETE"),
            header("Via", "1.1 evil"),
            header("Expect", "100-continue"),
            header("Content-Type", "application/json"),
        ]);

        let m = collect_headers(&guest, &HeaderMap::new());

        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn invalid_link_headers_fail_the_build_instead_of_being_dropped() {
        let build = |name: &str, value: &str| {
            let mut rt = RuntimeConfig::default();
            rt.service_links.push(ServiceLinkConfig {
                name: "l".to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                default_headers: HashMap::from([(name.to_string(), value.to_string())]),
                ..Default::default()
            });
            ResilientOutboundHttpClient::from_runtime_config(&rt)
        };

        assert!(build("X-Ok", "fine").is_ok());
        for (name, value) in [("bad name", "v"), ("X-Ok", "line\nbreak"), ("", "v")] {
            let error = build(name, value).err().expect("must fail").to_string();
            assert!(error.contains("service link l"), "{error}");
        }
    }

    const KEY_VAR: &str = "PLEXSPACES_HTTP_CLIENT_TEST_API_KEY";
    const TOKEN_VAR: &str = "PLEXSPACES_HTTP_CLIENT_TEST_BEARER";

    fn credential_link() -> ServiceLinkConfig {
        ServiceLinkConfig {
            name: "billing".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            api_key_header_name: Some("x-api-key".to_string()),
            api_key_env_var: Some(KEY_VAR.to_string()),
            bearer_token_env_var: Some(TOKEN_VAR.to_string()),
            ..Default::default()
        }
    }

    fn build_with(
        link: ServiceLinkConfig,
    ) -> Result<ResilientOutboundHttpClient, OutboundHttpConfigError> {
        let mut rt = RuntimeConfig::default();
        rt.service_links.push(link);
        ResilientOutboundHttpClient::from_runtime_config(&rt)
    }

    #[test]
    #[serial_test::serial]
    fn set_credential_variables_build_the_client_with_sensitive_headers() {
        std::env::set_var(KEY_VAR, "key-value");
        std::env::set_var(TOKEN_VAR, "token-value");

        let headers = resolve_link_headers(&credential_link()).expect("both variables are set");

        assert_eq!(headers.get("x-api-key").unwrap(), "key-value");
        assert_eq!(headers.get("authorization").unwrap(), "Bearer token-value");
        assert!(headers.values().all(HeaderValue::is_sensitive));
        assert!(build_with(credential_link()).is_ok());
        std::env::remove_var(KEY_VAR);
        std::env::remove_var(TOKEN_VAR);
    }

    #[test]
    #[serial_test::serial]
    fn an_unset_or_empty_credential_variable_fails_naming_link_and_variable_only() {
        std::env::set_var(TOKEN_VAR, "token-value");
        for value in [None, Some("")] {
            match value {
                Some(v) => std::env::set_var(KEY_VAR, v),
                None => std::env::remove_var(KEY_VAR),
            }

            let error = build_with(credential_link()).err().expect("must fail");

            assert!(
                matches!(&error, OutboundHttpConfigError::MissingCredential { link, field, env_var }
                    if link == "billing" && *field == "api_key_env_var" && env_var == KEY_VAR),
                "{error:?}"
            );
            assert!(!error.to_string().contains("token-value"), "{error}");
        }

        std::env::set_var(KEY_VAR, "key-value");
        std::env::remove_var(TOKEN_VAR);
        let error = build_with(credential_link()).err().expect("must fail");
        assert!(
            matches!(&error, OutboundHttpConfigError::MissingCredential { field, env_var, .. }
                if *field == "bearer_token_env_var" && env_var == TOKEN_VAR),
            "{error:?}"
        );
        assert!(!error.to_string().contains("key-value"), "{error}");
        std::env::remove_var(KEY_VAR);
    }

    #[test]
    #[serial_test::serial]
    fn an_optional_link_starts_without_its_credential_and_fails_its_calls() {
        std::env::remove_var(KEY_VAR);
        std::env::set_var(TOKEN_VAR, "token-value");
        let mut link = credential_link();
        link.optional_credential = true;

        let client = build_with(link).expect("optional link starts");
        let resolved = client.links.get("billing").expect("link kept");

        let missing = resolved.missing_credential.as_deref().expect("recorded");
        assert!(
            missing.contains(KEY_VAR) && !missing.contains("token-value"),
            "{missing}"
        );
        std::env::remove_var(TOKEN_VAR);
    }

    #[test]
    fn default_headers_are_sensitive() {
        let mut link = credential_link();
        link.api_key_env_var = None;
        link.bearer_token_env_var = None;
        link.default_headers = HashMap::from([("x-tenant-secret".to_string(), "s".to_string())]);

        let headers = resolve_link_headers(&link).unwrap();

        assert!(headers.get("x-tenant-secret").unwrap().is_sensitive());
    }

    #[test]
    fn same_origin_compares_scheme_host_and_port() {
        let base = reqwest::Url::parse("https://api.example.com/v1").unwrap();
        let parse = |s: &str| reqwest::Url::parse(s).unwrap();
        assert!(same_origin(&parse("https://api.example.com/other"), &base));
        assert!(same_origin(
            &parse("https://api.example.com:443/other"),
            &base
        ));
        assert!(!same_origin(&parse("http://api.example.com/other"), &base));
        assert!(!same_origin(&parse("https://evil.example.com/"), &base));
        assert!(!same_origin(&parse("https://api.example.com:8443/"), &base));
    }

    #[test]
    fn redirects_must_stay_below_the_links_base_path() {
        let base = reqwest::Url::parse("https://api.example.com/v1/").unwrap();
        let parse = |s: &str| reqwest::Url::parse(s).unwrap();
        assert!(within_link_scope(
            &parse("https://api.example.com/v1"),
            &base
        ));
        assert!(within_link_scope(
            &parse("https://api.example.com/v1/items?x=1"),
            &base
        ));
        assert!(!within_link_scope(
            &parse("https://api.example.com/v10/items"),
            &base
        ));
        assert!(!within_link_scope(
            &parse("https://api.example.com/admin"),
            &base
        ));
        assert!(!within_link_scope(
            &parse("https://evil.example.com/v1/items"),
            &base
        ));

        let root = reqwest::Url::parse("https://api.example.com").unwrap();
        assert!(within_link_scope(
            &parse("https://api.example.com/anything"),
            &root
        ));
    }

    #[test]
    fn non_positive_policy_durations_mean_unset() {
        let d = |seconds, nanos| prost_types::Duration { seconds, nanos };
        assert_eq!(nonzero_duration(&d(0, 0)), None);
        assert_eq!(nonzero_duration(&d(-1, 0)), None);
        assert_eq!(nonzero_duration(&d(2, 0)), Some(Duration::from_secs(2)));
    }

    #[test]
    fn only_server_side_and_throttling_statuses_count_against_the_breaker() {
        for failure in [500, 502, 503, 504, 408, 429] {
            assert!(status_counts_as_link_failure(failure), "{failure}");
        }
        for fine in [200, 204, 301, 400, 401, 403, 404, 409, 422] {
            assert!(!status_counts_as_link_failure(fine), "{fine}");
        }
    }

    /// Breaker that opens on one failure and goes half-open immediately, with two probe slots.
    fn instantly_recovering_breaker() -> Arc<CircuitBreaker> {
        Arc::new(CircuitBreaker::new(CircuitBreakerConfig {
            name: "test".to_string(),
            failure_strategy: FailureStrategy::FailureStrategyConsecutive as i32,
            failure_threshold: 1,
            success_threshold: 1,
            timeout: Some(prost_types::Duration {
                seconds: 0,
                nanos: 0,
            }),
            max_half_open_requests: 2,
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn abandoned_half_open_admissions_release_their_probe_slot() {
        let breaker = instantly_recovering_breaker();
        breaker.record_failure().await;
        // Entering half-open does not use a slot; the next two admissions do.
        let first = BreakerPermit::acquire(&breaker)
            .await
            .expect("moves to half-open");
        drop(first);
        let second = BreakerPermit::acquire(&breaker).await.expect("slot 1");
        let third = BreakerPermit::acquire(&breaker).await.expect("slot 2");
        assert!(
            BreakerPermit::acquire(&breaker).await.is_none(),
            "slots exhausted"
        );

        // Dropping unsettled permits (cancelled calls) frees their slots again.
        drop(second);
        drop(third);
        assert!(BreakerPermit::acquire(&breaker).await.is_some());
    }

    #[tokio::test]
    async fn a_settled_permit_keeps_the_verdict_and_does_not_release() {
        let breaker = instantly_recovering_breaker();
        breaker.record_failure().await;
        let probe = BreakerPermit::acquire(&breaker).await.expect("half-open");
        probe.success().await;
        // success_threshold is 1: the breaker closed on the verdict.
        assert!(BreakerPermit::acquire(&breaker).await.is_some());
    }
}
