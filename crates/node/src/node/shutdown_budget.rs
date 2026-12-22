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

//! The time budget of one node shutdown.
//!
//! Design decision: one deadline per shutdown, fixed when it starts (`t0 + global`), and every
//! stage derives its own deadline from it with [`ShutdownBudget::stage`], capped by the global
//! one. Stages therefore never add up past the global bound, and a stage that finishes early
//! leaves its time to the next. Rejected alternative: a fixed timeout per stage, which wastes the
//! time an early stage did not use and lets the sum exceed the bound.
//!
//! Design decision: the last [`TEARDOWN_RESERVE`] of the global bound belongs to the teardown
//! stage alone. Every stage before it (drain, applications) is capped at `global - reserve`, so
//! an application that hangs until its limit cannot take the time that unregistering the node and
//! closing the channels need. Without it a hung application used the whole bound and the node
//! stayed registered, which peers read as a crashed node until the heartbeat timeout. The reserve
//! is `min(TEARDOWN_RESERVE, global / 4)`: a small or zero bound keeps most of its time for the
//! applications, and a zero bound has no reserve. Stages `prepare` and `quiesce` run before any
//! slow work, so they keep the global deadline: if one of them hangs the sequence is abandoned,
//! which is the only way out of a stage that cannot be cut. Rejected alternative: a fixed
//! teardown timeout added on top of the global bound, which would make `Node::shutdown(timeout)`
//! exceed its caller's bound.
//!
//! Design decision: `Node::shutdown(Duration::ZERO)` is a zero bound (nothing may wait), while a
//! configured `0` means the default (see `normalize_shutdown_config`): a caller that passes a
//! duration means it, a YAML file that leaves a key out does not. A bound too large to add to the
//! clock (for example `Duration::MAX`) is clamped to [`MAX_GLOBAL_BOUND`] instead of panicking in
//! `Instant` arithmetic; a year is effectively unbounded for a shutdown.
//!
//! The clock is `tokio::time::Instant`, so tests move it with paused time.

use plexspaces_common::release_config::{
    normalize_shutdown_config, positive_duration, DEFAULT_SHUTDOWN_GLOBAL_TIMEOUT_SECONDS,
    DEFAULT_SHUTDOWN_GRACE_PERIOD_SECONDS, DEFAULT_SHUTDOWN_GRPC_DRAIN_TIMEOUT_SECONDS,
};
use plexspaces_proto::node::v1::{ReleaseSpec, ShutdownConfig};
use std::time::Duration;
use tokio::time::Instant;

/// Time at the end of the global bound that only the teardown stage may use (at most a quarter of
/// the bound, see the module documentation). Enough to unregister the node and close the channels,
/// which touch the registry and local queues and are short.
pub(super) const TEARDOWN_RESERVE: Duration = Duration::from_secs(2);

/// The longest global bound a budget keeps; a larger one (`Duration::MAX`) is clamped to it.
pub(super) const MAX_GLOBAL_BOUND: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// The part of a global bound reserved for the teardown stage.
fn teardown_reserve(global: Duration) -> Duration {
    TEARDOWN_RESERVE.min(global / 4)
}

/// Deadlines of one shutdown.
#[derive(Debug, Clone, Copy)]
pub(super) struct ShutdownBudget {
    /// When the shutdown began.
    t0: Instant,
    /// `t0 + global`: nothing runs past it.
    global_deadline: Instant,
    /// `global_deadline - teardown reserve`: the stages before the teardown stay within it.
    work_deadline: Instant,
    /// Budget for stopping the applications, counted from the start of that stage.
    pub(super) grace: Duration,
    /// Cap on waiting for in-flight requests.
    pub(super) drain: Duration,
}

impl ShutdownBudget {
    /// A budget that starts now.
    ///
    /// `config` is the release's `ShutdownConfig` (`None` for a node without a release spec).
    /// `global_override` is the caller's timeout of `Node::shutdown(timeout)`: it replaces the
    /// configured global bound, and grace and drain are clamped to it so the nesting
    /// `global >= grace, drain` still holds. A config that did not pass the release loader
    /// (a programmatic spec) and is inconsistent is logged and replaced by the defaults.
    pub(super) fn start(
        config: Option<&ShutdownConfig>,
        global_override: Option<Duration>,
    ) -> Self {
        let limits = effective_limits(config);
        let global =
            global_override.unwrap_or_else(|| Duration::from_secs(limits.global_timeout_seconds));
        Self::new(
            global,
            Duration::from_secs(limits.grace_period_seconds),
            Duration::from_secs(limits.grpc_drain_timeout_seconds),
        )
    }

    fn new(global: Duration, grace: Duration, drain: Duration) -> Self {
        let t0 = Instant::now();
        let global = global.min(MAX_GLOBAL_BOUND);
        // `checked_add`: `Instant + Duration` panics on overflow. The clamp above keeps a year,
        // which the clock holds on supported platforms; a clock that cannot gets a zero bound
        // instead of a panic.
        let global_deadline = t0.checked_add(global).unwrap_or(t0);
        let global = global_deadline - t0;
        Self {
            t0,
            global_deadline,
            work_deadline: global_deadline - teardown_reserve(global),
            grace: grace.min(global),
            drain: drain.min(global),
        }
    }

    /// The whole bound, from `t0`.
    pub(super) fn global(&self) -> Duration {
        self.global_deadline - self.t0
    }

    /// The instant nothing may run past; the teardown stage ends by it.
    pub(super) fn deadline(&self) -> Instant {
        self.global_deadline
    }

    /// Time since the shutdown began.
    pub(super) fn elapsed(&self) -> Duration {
        self.t0.elapsed()
    }

    /// What is left for the stages before the teardown (the global bound minus the teardown
    /// reserve); zero once their deadline has passed.
    pub(super) fn remaining(&self) -> Duration {
        self.work_deadline.saturating_duration_since(Instant::now())
    }

    /// Whether the global bound has passed.
    pub(super) fn is_exhausted(&self) -> bool {
        Instant::now() >= self.global_deadline
    }

    /// Deadline of a stage before the teardown that may take `limit` from now, never later than
    /// the global bound minus the teardown reserve.
    pub(super) fn stage(&self, limit: Duration) -> Instant {
        // `limit` is at most the clamped global bound, so the sum cannot overflow.
        (Instant::now() + limit).min(self.work_deadline)
    }
}

/// The limits a shutdown with `config` runs under: normalized, or the defaults for no config or
/// one that does not pass normalization. The single place that decides this, for the budget and
/// for callers that need the global bound beforehand.
pub(super) fn effective_limits(config: Option<&ShutdownConfig>) -> ShutdownConfig {
    config.map_or_else(default_limits, |config| {
        normalize_shutdown_config(config).unwrap_or_else(|error| {
            tracing::warn!(error = %error, "Invalid shutdown config; using the defaults");
            default_limits()
        })
    })
}

fn default_limits() -> ShutdownConfig {
    ShutdownConfig {
        global_timeout_seconds: DEFAULT_SHUTDOWN_GLOBAL_TIMEOUT_SECONDS,
        grace_period_seconds: DEFAULT_SHUTDOWN_GRACE_PERIOD_SECONDS,
        grpc_drain_timeout_seconds: DEFAULT_SHUTDOWN_GRPC_DRAIN_TIMEOUT_SECONDS,
    }
}

/// An application stop limit below this leaves little time for the 5 s mailbox drain each actor
/// gets and the supervision tree stop that follows.
const SHORT_STOP_LIMIT: Duration = Duration::from_secs(10);

/// Settings of the release that make a shutdown likely to abandon applications. They are legal,
/// so they are warned about at startup instead of rejected.
pub(super) fn limit_warnings(spec: Option<&ReleaseSpec>) -> Vec<String> {
    let mut warnings = Vec::new();
    let limits = match spec
        .and_then(|spec| spec.shutdown.as_ref())
        .map(normalize_shutdown_config)
    {
        Some(Ok(limits)) => limits,
        Some(Err(error)) => {
            warnings.push(format!(
                "Invalid shutdown config ({error}); the defaults apply"
            ));
            default_limits()
        }
        None => default_limits(),
    };
    let (global, grace, drain) = (
        limits.global_timeout_seconds,
        limits.grace_period_seconds,
        limits.grpc_drain_timeout_seconds,
    );
    if grace < SHORT_STOP_LIMIT.as_secs() {
        warnings.push(format!(
            "shutdown.grace_period_seconds ({grace}) is below {} s: applications that need longer are abandoned",
            SHORT_STOP_LIMIT.as_secs()
        ));
    }
    let reserve = teardown_reserve(Duration::from_secs(global));
    if Duration::from_secs(grace) + reserve > Duration::from_secs(global) {
        warnings.push(format!(
            "shutdown.grace_period_seconds ({grace}) leaves less than the {} s teardown reserve of global_timeout_seconds ({global}): applications are cut {} s before the global bound",
            reserve.as_secs_f64(),
            reserve.as_secs_f64()
        ));
    }
    // The defaults overlap by design (10 + 25 > 30): a drain that finds nothing in flight ends at
    // once, so only a deliberate setting is worth a warning.
    if limits != default_limits() && drain + grace > global {
        warnings.push(format!(
            "shutdown.grpc_drain_timeout_seconds ({drain}) plus grace_period_seconds ({grace}) exceed global_timeout_seconds ({global}): a slow drain shortens the time left for applications"
        ));
    }
    for app in spec.map_or(&[][..], |spec| &spec.applications[..]) {
        // The spec's value: the same one the manager records at registration.
        let own = positive_duration(app.shutdown_timeout.as_ref());
        if let Some(own) = own.filter(|own| *own < SHORT_STOP_LIMIT) {
            warnings.push(format!(
                "application '{}': shutdown_timeout_seconds ({}) is below {} s",
                app.name,
                own.as_secs(),
                SHORT_STOP_LIMIT.as_secs()
            ));
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::application::v1::ApplicationSpec;

    const fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn config(global: u64, grace: u64, drain: u64) -> ShutdownConfig {
        ShutdownConfig {
            global_timeout_seconds: global,
            grace_period_seconds: grace,
            grpc_drain_timeout_seconds: drain,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn built_from_a_config_it_uses_its_three_limits() {
        let budget = ShutdownBudget::start(Some(&config(60, 40, 5)), None);
        assert_eq!(
            (budget.global(), budget.grace, budget.drain),
            (secs(60), secs(40), secs(5))
        );
        assert_eq!(
            budget.remaining(),
            secs(58),
            "60 s minus the 2 s teardown reserve"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_config_or_with_zeros_it_uses_the_defaults() {
        for config in [None, Some(&ShutdownConfig::default())] {
            let budget = ShutdownBudget::start(config, None);
            assert_eq!(
                (budget.global(), budget.grace, budget.drain),
                (secs(30), secs(25), secs(10))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_inconsistent_programmatic_config_falls_back_to_the_defaults() {
        let budget = ShutdownBudget::start(Some(&config(10, 20, 5)), None);
        assert_eq!(
            (budget.global(), budget.grace, budget.drain),
            (secs(30), secs(25), secs(10))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_callers_timeout_replaces_global_and_clamps_grace_and_drain() {
        let longer = ShutdownBudget::start(Some(&config(30, 25, 10)), Some(secs(100)));
        assert_eq!(
            (longer.global(), longer.grace, longer.drain),
            (secs(100), secs(25), secs(10))
        );

        let shorter = ShutdownBudget::start(Some(&config(30, 25, 10)), Some(secs(8)));
        assert_eq!(
            (shorter.global(), shorter.grace, shorter.drain),
            (secs(8), secs(8), secs(8))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stage_deadline_is_its_limit_capped_before_the_teardown_reserve() {
        let budget = ShutdownBudget::start(Some(&config(30, 25, 10)), None);
        let t0 = Instant::now();
        assert_eq!(budget.stage(secs(10)), t0 + secs(10));
        assert_eq!(budget.stage(secs(25)), t0 + secs(25));
        assert_eq!(
            budget.stage(secs(90)),
            t0 + secs(28),
            "global 30 s minus the 2 s reserve"
        );
        assert_eq!(
            budget.deadline(),
            t0 + secs(30),
            "the teardown may use the reserve"
        );

        tokio::time::advance(secs(12)).await;
        assert_eq!(
            budget.stage(secs(25)),
            t0 + secs(28),
            "grace from a late stage is capped too"
        );
        assert_eq!(budget.stage(secs(5)), t0 + secs(17));
    }

    #[tokio::test(start_paused = true)]
    async fn remaining_shrinks_with_time_and_stops_at_zero() {
        let budget = ShutdownBudget::start(Some(&config(30, 25, 10)), None);
        tokio::time::advance(secs(12)).await;
        assert_eq!(
            budget.remaining(),
            secs(16),
            "up to the reserve, not the global bound"
        );
        assert_eq!(budget.elapsed(), secs(12));
        assert!(!budget.is_exhausted());

        tokio::time::advance(secs(16)).await;
        assert_eq!(budget.remaining(), Duration::ZERO);
        assert!(
            !budget.is_exhausted(),
            "the reserve is still there for the teardown"
        );

        tokio::time::advance(secs(2)).await;
        assert!(budget.is_exhausted());

        tokio::time::advance(secs(5)).await;
        assert_eq!(
            budget.remaining(),
            Duration::ZERO,
            "saturates after the deadline"
        );
        assert_eq!(
            budget.stage(secs(10)),
            Instant::now() - secs(7),
            "a past stage deadline stays in the past"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_teardown_reserve_is_a_quarter_of_a_small_bound_and_nothing_for_zero() {
        for (global, reserve) in [
            (secs(30), secs(2)),
            (secs(4), secs(1)),
            (secs(1), Duration::from_millis(250)),
            (Duration::ZERO, Duration::ZERO),
        ] {
            let budget = ShutdownBudget::new(global, secs(25), secs(10));
            assert_eq!(
                budget.deadline() - budget.stage(global),
                reserve,
                "global {global:?}"
            );
            assert_eq!(budget.global(), global);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_explicit_zero_bound_is_zero_but_a_configured_zero_is_the_default() {
        let explicit = ShutdownBudget::start(Some(&config(30, 25, 10)), Some(Duration::ZERO));
        assert_eq!(
            (explicit.global(), explicit.grace, explicit.drain),
            (Duration::ZERO, Duration::ZERO, Duration::ZERO)
        );
        assert!(explicit.is_exhausted());
        assert_eq!(explicit.remaining(), Duration::ZERO);

        let configured = ShutdownBudget::start(Some(&config(0, 0, 0)), None);
        assert_eq!(configured.global(), secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn a_huge_bound_is_clamped_instead_of_overflowing_the_clock() {
        let budget = ShutdownBudget::start(None, Some(Duration::MAX));
        assert_eq!(budget.global(), MAX_GLOBAL_BOUND);
        assert_eq!((budget.grace, budget.drain), (secs(25), secs(10)));
        assert!(!budget.is_exhausted());
    }

    #[test]
    fn a_grace_period_that_leaves_no_room_for_the_teardown_reserve_is_warned_about() {
        let tight = limit_warnings(Some(&release(Some(config(30, 30, 5)), vec![])));
        assert!(
            tight
                .iter()
                .any(|warning| warning.contains("teardown reserve")),
            "{tight:?}"
        );
        let fits = limit_warnings(Some(&release(Some(config(30, 28, 5)), vec![])));
        assert!(
            !fits
                .iter()
                .any(|warning| warning.contains("teardown reserve")),
            "{fits:?}"
        );
    }

    fn app(name: &str, own_seconds: Option<i64>) -> ApplicationSpec {
        ApplicationSpec {
            name: name.to_string(),
            shutdown_timeout: own_seconds
                .map(|seconds| prost_types::Duration { seconds, nanos: 0 }),
            ..Default::default()
        }
    }

    fn release(
        shutdown: Option<ShutdownConfig>,
        applications: Vec<ApplicationSpec>,
    ) -> ReleaseSpec {
        ReleaseSpec {
            shutdown,
            applications,
            ..Default::default()
        }
    }

    #[test]
    fn an_application_limit_of_zero_unset_or_negative_is_no_own_limit_and_draws_no_warning() {
        let apps = vec![app("a", None), app("b", Some(0)), app("c", Some(-3))];
        assert!(limit_warnings(Some(&release(Some(config(60, 40, 10)), apps))).is_empty());
    }

    #[test]
    fn the_defaults_and_a_sane_release_draw_no_warning() {
        assert!(limit_warnings(None).is_empty());
        assert!(limit_warnings(Some(&release(None, vec![]))).is_empty());
        let sane = release(
            Some(config(60, 40, 10)),
            vec![app("a", Some(30)), app("b", None)],
        );
        assert!(limit_warnings(Some(&sane)).is_empty());
    }

    #[test]
    fn a_short_grace_period_or_application_limit_is_warned_about() {
        let release = release(
            Some(config(30, 9, 5)),
            vec![app("fast", Some(3)), app("ok", Some(10))],
        );
        let warnings = limit_warnings(Some(&release));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("grace_period_seconds (9)"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("'fast'") && warnings[1].contains("(3)"),
            "{warnings:?}"
        );
    }

    #[test]
    fn drain_plus_grace_above_global_is_warned_about_but_legal() {
        let warnings = limit_warnings(Some(&release(Some(config(30, 25, 25)), vec![])));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("exceed global_timeout_seconds (30)"),
            "{warnings:?}"
        );
    }

    #[test]
    fn an_invalid_programmatic_config_is_reported_at_startup() {
        let warnings = limit_warnings(Some(&release(Some(config(10, 20, 5)), vec![])));
        assert!(
            warnings[0].contains("Invalid shutdown config"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("grace_period_seconds"), "{warnings:?}");
    }
}
