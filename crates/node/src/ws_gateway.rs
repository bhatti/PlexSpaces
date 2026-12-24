// SPDX-License-Identifier: AGPL-3.0-or-later
//! The outbound session of a thin node to its leader.
//!
//! # Purpose
//! A thin node may sit behind a firewall: it accepts no inbound connection and dials ONE
//! WebSocket out to its leader (`docs/websocket.md`, "Why it dials out"). While the session is up
//! it is the node's *upstream route*: every send to a node without a session of its own goes
//! through it and the leader routes onward, and the leader's tells and asks to this node's actors
//! arrive on it. The same `WsActorTransportClient` and `WsPendingAsks` that serve the leader's
//! thin sessions serve this route, and the frames are handled by the code of `ws_peer`.
//!
//! # Reconnect
//! When the session ends the upstream route is removed, the asks in flight fail at once and the
//! node dials again with the same id after a capped exponential delay with jitter. Messages sent
//! while the leader is unreachable fail with `unavailable`, so the reliable-send path
//! (`tell_reliable`, circuit breaker, spill to the outbox) keeps them and redelivers them in
//! order once the route is back. Every failure is retried: a refused registration (an id still
//! held by the session the leader has not yet reaped, a token that expired) is expected to clear.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_common::outbox_service::OutboxService;
use plexspaces_proto::node::v1::GatewayConfig;
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_ws_session::{
    connect, start, Connected, EndReason, SessionEnd, SessionRequest,
    WsPendingAsks,
};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::ws_peer::ActorFrameHandler;
use crate::ws_registry::{Upstream, WsRegistry};

/// The key the leader's session is known by in `WsPendingAsks` and the upstream route.
const LEADER: &str = "leader";

/// 1 while the session to the leader is up, else 0.
const CONNECTED: &str = "plexspaces_ws_gateway_connected";
/// Dial attempts; label `outcome`: `ok` or `error`.
const DIALS: &str = "plexspaces_ws_gateway_dials_total";
/// Asks that were in flight when the session ended and failed at once.
const ASKS_FAILED: &str = "plexspaces_ws_gateway_asks_failed_total";
/// Metrics report parts sent; label `outcome`: `sent` or `queue_full`.
const METRICS_REPORTS: &str = "plexspaces_ws_gateway_metrics_reports_total";
/// How often a worker pushes its metrics when `metrics_report_interval` is unset.
const DEFAULT_METRICS_INTERVAL: Duration = Duration::from_secs(15);
/// The most one part of a report may weigh: the leader refuses a frame over 256 KiB, and the
/// proto bounds the text of a part at 200 KiB.
const MAX_PART_BYTES: usize = 200 * 1024;
/// Sessions redialled at once because of their token; label `reason`.
const TOKEN_REDIALS: &str = "plexspaces_ws_gateway_token_redials_total";
/// A token is replaced this long before it expires, so the session never lapses: the node dials
/// again with whatever the token file holds then.
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);
const DEFAULT_INITIAL_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(30);

/// What the session needs from the node.
pub(crate) struct GatewayDeps {
    /// The node's id, which the leader must assign to the session (`thin:{tenant}:{id}`).
    pub node_id: String,
    pub actor_service: Arc<ActorServiceImpl>,
    pub ws_registry: Arc<WsRegistry>,
    pub pending_asks: Arc<WsPendingAsks>,
    /// The node's outbox, when `runtime.outbox` is on: every route goes through the leader, so
    /// the session coming back is the news that releases what was stored while it was down.
    pub outbox: Option<Arc<dyn OutboxService>>,
    /// The node's metrics, pushed to the leader: the worker has no `/metrics` port.
    pub metrics: Option<Arc<dyn plexspaces_actor::MetricsServiceAccess>>,
}

/// Waits between reconnect attempts: doubling, capped, with jitter so many workers that lost one
/// leader do not return at the same instant.
struct Backoff {
    initial: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    fn new(config: &GatewayConfig) -> Self {
        let delay = |value: &Option<prost_types::Duration>, default| {
            value
                .as_ref()
                .map_or(default, |d| Duration::new(d.seconds.max(0) as u64, d.nanos.max(0) as u32))
        };
        let initial = delay(&config.reconnect_initial_delay, DEFAULT_INITIAL_DELAY);
        let max = delay(&config.reconnect_max_delay, DEFAULT_MAX_DELAY).max(initial);
        Self {
            initial,
            max,
            next: initial,
        }
    }

    /// The wait before the next attempt: between half and all of the current delay.
    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.max);
        delay.mul_f64(0.5 + rand::random::<f64>() * 0.5)
    }

    /// A session ended after `lasted`: start again from the first delay only when it stayed up at
    /// least as long as the longest wait, so a leader that accepts the registration and then
    /// drops the session is not redialled in a tight loop.
    fn session_ended(&mut self, lasted: Duration) {
        if self.ran_long(lasted) {
            self.next = self.initial;
        }
    }

    /// Whether a session stayed up long enough to count as a real one, not a leader that accepts
    /// and drops.
    fn ran_long(&self, lasted: Duration) -> bool {
        lasted >= self.max
    }
}

/// Dials the leader and keeps the session up until `stop` fires.
pub(crate) async fn run_gateway(
    config: GatewayConfig,
    deps: GatewayDeps,
    mut stop: oneshot::Receiver<()>,
) {
    // The leader is the peer this node chose to dial and authenticated against, so its requests
    // are trusted with the node's tenant and carry no end-user identity.
    let handler = Arc::new(ActorFrameHandler {
        actor_service: deps.actor_service.clone(),
        tenant_id: config.tenant_id.clone(),
        identity: axum::http::HeaderMap::new(),
        auth_enabled: false,
    });
    let mut backoff = Backoff::new(&config);
    let metrics_every = config
        .metrics_report_interval
        .as_ref()
        .and_then(|d| u64::try_from(d.seconds).ok().map(Duration::from_secs))
        .filter(|d| !d.is_zero())
        .unwrap_or(DEFAULT_METRICS_INTERVAL);
    loop {
        match open(&config, &deps).await {
            Ok((connected, refresh_in)) => {
                metrics::counter!(DIALS, "outcome" => "ok").increment(1);
                info!(node_id = %deps.node_id, url = %config.ws_url, "connected to the leader");
                let Some(end) = serve(connected, refresh_in, metrics_every, &deps, &config.tenant_id, handler.clone(), &mut stop).await
                else {
                    return;
                };
                warn!(node_id = %deps.node_id, reason = end.reason.as_str(), lasted = ?end.lasted, "the session to the leader ended");
                backoff.session_ended(end.lasted);
                // A session that ran its course because its token ended (expired, revoked) or was
                // about to: the file may hold a new one, so dial again at once. A session that
                // died young (a leader that refuses the token right after registering) takes
                // the ordinary backoff, so a stale file cannot cause a tight loop.
                if matches!(end.reason, EndReason::TokenEnded | EndReason::Stopped)
                    && backoff.ran_long(end.lasted)
                {
                    metrics::counter!(TOKEN_REDIALS, "reason" => end.reason.as_str()).increment(1);
                    continue;
                }
            }
            Err(error) => {
                metrics::counter!(DIALS, "outcome" => "error").increment(1);
                warn!(node_id = %deps.node_id, url = %config.ws_url, error = %error, "cannot connect to the leader");
            }
        }
        tokio::select! {
            () = tokio::time::sleep(backoff.next_delay()) => {}
            _ = &mut stop => return,
        }
    }
}

/// Connects and registers, reading the token afresh so a rotated one is used. Returns the
/// session and how long until its token should be replaced (`None`: it has no expiry).
async fn open(
    config: &GatewayConfig,
    deps: &GatewayDeps,
) -> anyhow::Result<(Connected, Option<Duration>)> {
    let token = if config.jwt_token_file.is_empty() {
        None
    } else {
        let text = tokio::fs::read_to_string(&config.jwt_token_file)
            .await
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", config.jwt_token_file))?;
        Some(text.trim().to_string())
    };
    let refresh_in = token.as_deref().and_then(refresh_in);
    let client_id = deps
        .node_id
        .strip_prefix(&format!("{}{}:", plexspaces_common::THIN_NODE_ID_PREFIX, config.tenant_id))
        .unwrap_or(&deps.node_id);
    let connected = connect(&SessionRequest {
        ws_url: &config.ws_url,
        jwt_token: token.as_deref(),
        node_id: Some(client_id),
        tenant: &config.tenant_id,
        namespace: "",
    })
    .await?;
    // The actors of this node carry its id; a session under another id could not be addressed.
    anyhow::ensure!(
        connected.node_id == deps.node_id,
        "the leader named the session {} but the node is {} (check gateway.tenant_id)",
        connected.node_id,
        deps.node_id
    );
    Ok((connected, refresh_in))
}

/// How long until `token` is within [`TOKEN_REFRESH_MARGIN`] of its `exp`; `None` when it has no
/// readable expiry or is that close already (redialling then would only fetch the same token).
fn refresh_in(token: &str) -> Option<Duration> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    refresh_at(token, now)
}

/// [`refresh_in`] at the Unix time `now` (seconds), so the margin is testable without a clock.
fn refresh_at(token: &str, now: u64) -> Option<Duration> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok()?;
    let exp = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?.get("exp")?.as_u64()?;
    let remaining = Duration::from_secs(exp.checked_sub(now)?);
    remaining.checked_sub(TOKEN_REFRESH_MARGIN).filter(|wait| !wait.is_zero())
}

/// Splits `text` into parts of at most `max` bytes, each ending at a line end (a part never cuts
/// a sample in two; a single line over `max` is a part of its own).
fn split_report(text: &str, max: usize) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(max);
        if end < rest.len() {
            // The last line end inside the window, else the first one after it.
            end = rest[..end]
                .rfind('\n')
                .or_else(|| rest[end..].find('\n').map(|i| end + i))
                .map_or(rest.len(), |i| i + 1);
        }
        let (part, tail) = rest.split_at(end);
        parts.push(part);
        rest = tail;
    }
    parts
}

/// Sends the node's metrics to the leader every `every` until the session ends (the task is
/// aborted then), in parts a frame can carry. A full session queue ends the report early (the
/// leader keeps the previous whole one, the next report replaces it anyway).
async fn report_metrics(
    metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    out: tokio::sync::mpsc::Sender<Vec<u8>>,
    every: Duration,
) {
    use plexspaces_proto::transport::ws::v1::{ws_frame::Payload, WsFrame, WsMetricsReport};
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let text = metrics.export_prometheus_text().await;
        let parts = split_report(&text, MAX_PART_BYTES);
        let last = parts.len().saturating_sub(1);
        let mut outcome = "sent";
        for (index, part) in parts.into_iter().enumerate() {
            let frame = WsFrame {
                request_id: String::new(),
                payload: Some(Payload::MetricsReport(WsMetricsReport {
                    prometheus_text: part.to_string(),
                    part: index as u32,
                    last: index == last,
                })),
            };
            if out.try_send(prost::Message::encode_to_vec(&frame)).is_err() {
                outcome = "queue_full";
                break;
            }
        }
        metrics::counter!(METRICS_REPORTS, "outcome" => outcome).increment(1);
    }
}

/// Serves one session until it ends. `None` when the node asked to stop. The upstream route is
/// removed before the asks filed under it are failed, so no ask can be filed behind the cancel.
async fn serve(
    connected: Connected,
    refresh_in: Option<Duration>,
    metrics_every: Duration,
    deps: &GatewayDeps,
    tenant_id: &str,
    handler: Arc<ActorFrameHandler>,
    stop: &mut oneshot::Receiver<()>,
) -> Option<SessionEnd> {
    let (handle, session) = start(connected, handler);
    deps.ws_registry.set_upstream(Upstream {
        node_id: LEADER.to_string(),
        tenant_id: tenant_id.to_string(),
        sender: handle.sender().clone(),
    });
    metrics::gauge!(CONNECTED).set(1.0);
    // Stored messages for any destination wait out a retry delay set while the route was down.
    if let Some(outbox) = &deps.outbox {
        if let Err(error) = outbox.expedite_all().await {
            warn!(error = %error, "cannot release the messages stored while the leader was unreachable");
        }
    }

    let reporter = deps.metrics.clone().map(|metrics| {
        tokio::spawn(report_metrics(metrics, handle.sender().clone(), metrics_every))
    });
    let run = session.run(LEADER, &deps.pending_asks, |_| {});
    tokio::pin!(run);
    let refresh = async {
        match refresh_in {
            Some(wait) => tokio::time::sleep(wait).await,
            // No expiry to get ahead of.
            None => std::future::pending().await,
        }
    };
    let (end, stopped) = tokio::select! {
        end = &mut run => (end, false),
        _ = &mut *stop => {
            handle.stop();
            ((&mut run).await, true)
        }
        () = refresh => {
            // Ahead of the token's expiry: end the session and dial again with the file's token.
            handle.stop();
            ((&mut run).await, false)
        }
    };

    if let Some(reporter) = reporter {
        reporter.abort();
    }
    deps.ws_registry.clear_upstream();
    metrics::gauge!(CONNECTED).set(0.0);
    let failed = deps
        .pending_asks
        .cancel_for_node(LEADER, "the session to the leader ended");
    metrics::counter!(ASKS_FAILED).increment(failed as u64);
    (!stopped).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixed Unix time (seconds) the margin tests run at.
    const NOW: i64 = 1_800_000_000;

    fn token_expiring_in(secs: i64) -> String {
        use base64::Engine as _;
        let now = NOW;
        let enc = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        format!("{}.{}.sig", enc(serde_json::json!({"alg": "ES256"})), enc(serde_json::json!({"exp": now + secs})))
    }

    #[test]
    fn a_report_is_split_at_line_ends_and_rejoins_exactly() {
        let text = "a 1\nbb 22\nccc 333\ndddd 4444\n";
        for max in [4, 8, 10, 17, 1000] {
            let parts = split_report(text, max);
            assert_eq!(parts.concat(), text, "max {max}");
            assert!(parts.iter().all(|p| p.ends_with('\n')), "max {max}: {parts:?}");
        }
        assert_eq!(split_report("a 1\nbb 22\n", 5), ["a 1\n", "bb 22\n"]);
        assert!(split_report("", 5).is_empty());
    }

    #[test]
    fn only_a_session_that_ran_long_redials_at_once() {
        let backoff = Backoff::new(&config(None, Some(30)));
        assert!(backoff.ran_long(Duration::from_secs(30)));
        assert!(!backoff.ran_long(Duration::from_millis(50)));
    }

    #[test]
    fn refresh_is_scheduled_a_margin_before_expiry() {
        let wait = refresh_at(&token_expiring_in(3600), NOW as u64).unwrap();
        let expected = Duration::from_secs(3600) - TOKEN_REFRESH_MARGIN;
        assert!(wait <= expected && wait >= expected - Duration::from_secs(5), "{wait:?}");
    }

    #[test]
    fn no_refresh_when_expiry_is_inside_the_margin_past_or_unreadable() {
        assert_eq!(refresh_at(&token_expiring_in(30), NOW as u64), None);
        assert_eq!(refresh_at(&token_expiring_in(-30), NOW as u64), None);
        assert_eq!(refresh_at("opaque-token", NOW as u64), None);
        assert_eq!(refresh_at("a.!!!.c", NOW as u64), None);
    }

    #[test]
    fn a_token_just_past_the_margin_refreshes_within_a_second() {
        // `exp` has whole-second precision, so 61 s left is 60.x s: refresh at once, not never.
        let wait = refresh_at(&token_expiring_in(61), NOW as u64).expect("past the margin");
        assert!(wait <= Duration::from_secs(1), "{wait:?}");
        assert_eq!(refresh_at(&token_expiring_in(60), NOW as u64), None);
    }

    fn config(initial_ms: Option<i64>, max_secs: Option<i64>) -> GatewayConfig {
        GatewayConfig {
            reconnect_initial_delay: initial_ms.map(|ms| prost_types::Duration {
                seconds: ms / 1000,
                nanos: (ms % 1000) as i32 * 1_000_000,
            }),
            reconnect_max_delay: max_secs.map(|seconds| prost_types::Duration { seconds, nanos: 0 }),
            ..Default::default()
        }
    }

    #[test]
    fn the_wait_doubles_to_the_cap_with_jitter_and_resets_after_a_session() {
        let mut backoff = Backoff::new(&config(Some(100), Some(1)));
        let ceilings = [100u64, 200, 400, 800, 1000, 1000];

        for ceiling in ceilings {
            let delay = backoff.next_delay().as_millis() as u64;
            assert!(
                (ceiling / 2..=ceiling).contains(&delay),
                "{delay} ms is outside {}..={ceiling}",
                ceiling / 2
            );
        }
        backoff.session_ended(Duration::from_secs(1));
        assert!(backoff.next_delay() <= Duration::from_millis(100));
    }

    #[test]
    fn a_session_that_drops_at_once_does_not_reset_the_wait() {
        let mut backoff = Backoff::new(&config(Some(100), Some(1)));
        backoff.next_delay();
        backoff.next_delay();

        backoff.session_ended(Duration::from_millis(50));

        assert_eq!(backoff.next, Duration::from_millis(400), "flap damping keeps growing");
    }

    #[test]
    fn unset_delays_take_the_defaults_and_the_cap_never_undercuts_the_start() {
        let defaults = Backoff::new(&config(None, None));
        assert_eq!((defaults.initial, defaults.max), (DEFAULT_INITIAL_DELAY, DEFAULT_MAX_DELAY));

        let inverted = Backoff::new(&config(Some(5000), Some(1)));
        assert_eq!(inverted.max, inverted.initial);
    }
}
