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

//! Configuration of the [`WorkflowRunner`](super::WorkflowRunner)
//!
//! [`RunnerConfig`] holds the effective values (every default filled in) and
//! [`RunnerConfig::from_proto`] turns the optional proto message
//! `plexspaces.node.v1.WorkflowRunnerConfig` into it.
//!
//! ## Design decisions
//! - **Defaults are filled here, not by proto3.** A field left at 0 means "default", so a YAML
//!   file, a programmatic `RuntimeConfig` and an unset message all end up the same.
//! - **Refuse a heartbeat interval at or above the stale threshold, warn below 3x.** A
//!   heartbeat that can come later than the threshold gets a live run claimed away from under
//!   itself, which is a configuration error and must not start. Between one and three beats per
//!   threshold the node works but one late or lost beat is enough to lose a live run, which is
//!   worth a warning and not a refusal (error at or above the threshold, warning below 3x).
//!   Rejected: refusing everything below 3x (a tuning knob that breaks existing files).
//! - **Errors use `WorkflowError::Storage("Workflow runner configuration: ...")`**, the kind the
//!   storage factory uses for unusable startup configuration; a new error kind would need a
//!   proto enum value for one startup message.

use std::time::Duration;

use plexspaces_proto::node::v1::WorkflowRunnerConfig;

use crate::types::WorkflowError;

/// The stale threshold used unless configured (private: read the effective value from a config).
const DEFAULT_STALE_THRESHOLD: Duration = Duration::from_secs(300);

/// The default heartbeat interval is a third of the stale threshold, at most this.
const MAX_DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Executions a node runs at once (started on it) unless configured.
const DEFAULT_MAX_CONCURRENT_RUNS: usize = 256;

/// Executions a node resumes at once (taken over from dead nodes) unless configured.
const DEFAULT_MAX_CONCURRENT_RESUMES: usize = 16;

/// Takeovers of one execution before it is failed as exhausted, unless configured.
const DEFAULT_MAX_RESUME_ATTEMPTS: u32 = 5;

/// Fan-out defaults: items of one map step at once, items of one map step, branches of one
/// parallel step (the item default is the save-time width limit, so it only ever lowers it).
const DEFAULT_MAX_MAP_CONCURRENCY: usize = crate::DEFAULT_MAP_CONCURRENCY;
const DEFAULT_MAX_MAP_ITEMS: usize = crate::MAX_STEP_WIDTH;
const DEFAULT_MAX_PARALLEL_BRANCHES: usize = 256;

/// The longest wait between two takeovers of one execution unless configured (raised to the
/// initial wait if that is longer).
const DEFAULT_RESUME_BACKOFF_MAX: Duration = Duration::from_secs(3600);

/// The proto bounds (`buf.validate`) of `WorkflowRunnerConfig`. [`RunnerConfig::validate`]
/// enforces them on every configuration, hand-built ones included: the bounds also keep
/// `scan_interval * 8`, `Instant + delay` and the semaphore sizes far from overflow.
const MAX_THRESHOLD_SECONDS: u32 = 86_400;
const MAX_SCAN_INTERVAL_SECONDS: u32 = 86_400;
const MAX_HEARTBEAT_SECONDS: u32 = 3_600;
const MAX_RUNS: u32 = 100_000;
const MAX_RESUMES: u32 = 10_000;
const MAX_DRAIN_SECONDS: u32 = 3_600;
const MAX_RESUME_ATTEMPTS: u32 = 1_000;
const MAX_RESUME_BACKOFF_SECONDS: u32 = 86_400;
const MAX_MAP_CONCURRENCY: u32 = 10_000;
const MAX_MAP_ITEMS: u32 = 1_000_000;
const MAX_PARALLEL_BRANCHES: u32 = 10_000;

/// Effective settings of a [`WorkflowRunner`](super::WorkflowRunner).
///
/// # Examples
/// ```
/// use std::time::Duration;
/// use plexspaces_workflow::RunnerConfig;
///
/// let config = RunnerConfig::default();
/// assert_eq!(config.stale_threshold, Duration::from_secs(300));
/// assert_eq!(config.scan_interval, Duration::from_secs(150));
/// assert_eq!(config.heartbeat_interval, Duration::from_secs(30));
/// config.validate().unwrap();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerConfig {
    /// An execution whose last heartbeat is older than this is stale (whole seconds are used).
    pub stale_threshold: Duration,
    /// Time between two stale scans; each wait is jittered down by up to 20 %.
    pub scan_interval: Duration,
    /// Time between the heartbeats of a running execution (the executor clamps it further).
    pub heartbeat_interval: Duration,
    /// Most executions started on this node that run at once.
    pub max_concurrent_runs: usize,
    /// Most executions taken over from other nodes that run at once.
    pub max_concurrent_resumes: usize,
    /// How long `stop_and_release` lets the runs finish before it aborts them; zero aborts at once.
    pub drain: Duration,
    /// Takeovers of one execution (counted in its row) before the runner fails it as exhausted.
    pub max_resume_attempts: u32,
    /// The wait after the first takeover of an execution; it doubles with each further one.
    pub resume_backoff_initial: Duration,
    /// The longest wait between two takeovers of one execution.
    pub resume_backoff_max: Duration,
    /// Most items of one map step that run at once; a step asking for more is refused.
    pub max_map_concurrency: usize,
    /// Most items one map step may have.
    pub max_map_items: usize,
    /// Most branches one parallel step may have.
    pub max_parallel_branches: usize,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self::defaults_for(DEFAULT_STALE_THRESHOLD)
    }
}

impl RunnerConfig {
    /// The defaults for `stale_threshold`: scan every half of it, heartbeat every third of it
    /// (at most 30 s), 256 runs and 16 resumes at once, no drain. The one place the derivation
    /// lives: a caller that wants a different threshold (a command line tool recovering at
    /// startup) takes this and changes nothing else, instead of repeating the arithmetic.
    ///
    /// # Examples
    /// ```
    /// use std::time::Duration;
    /// use plexspaces_workflow::RunnerConfig;
    ///
    /// let config = RunnerConfig::defaults_for(Duration::from_secs(60));
    /// assert_eq!(config.scan_interval, Duration::from_secs(30));
    /// assert_eq!(config.heartbeat_interval, Duration::from_secs(20));
    /// ```
    pub fn defaults_for(stale_threshold: Duration) -> Self {
        Self {
            stale_threshold,
            scan_interval: stale_threshold / 2,
            heartbeat_interval: (stale_threshold / 3).min(MAX_DEFAULT_HEARTBEAT_INTERVAL),
            max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            max_concurrent_resumes: DEFAULT_MAX_CONCURRENT_RESUMES,
            drain: Duration::ZERO,
            max_resume_attempts: DEFAULT_MAX_RESUME_ATTEMPTS,
            resume_backoff_initial: stale_threshold,
            resume_backoff_max: DEFAULT_RESUME_BACKOFF_MAX.max(stale_threshold),
            max_map_concurrency: DEFAULT_MAX_MAP_CONCURRENCY,
            max_map_items: DEFAULT_MAX_MAP_ITEMS,
            max_parallel_branches: DEFAULT_MAX_PARALLEL_BRANCHES,
        }
    }

    /// The effective settings of `config` (`None`: every default): zero fields take their
    /// default, the result is validated.
    ///
    /// # Errors
    /// `WorkflowError::Storage` ("Workflow runner configuration: ...") for a value above its
    /// proto bound or a configuration [`validate`](Self::validate) refuses.
    pub fn from_proto(config: Option<&WorkflowRunnerConfig>) -> Result<Self, WorkflowError> {
        let raw = config.cloned().unwrap_or_default();
        check_bounds(&raw)?;
        let seconds = |value: u32| Duration::from_secs(u64::from(value));
        let threshold = match raw.stale_threshold_seconds {
            0 => DEFAULT_STALE_THRESHOLD,
            value => seconds(value),
        };
        let mut effective = Self::defaults_for(threshold);
        if raw.scan_interval_seconds != 0 {
            effective.scan_interval = seconds(raw.scan_interval_seconds);
        }
        if raw.heartbeat_interval_seconds != 0 {
            effective.heartbeat_interval = seconds(raw.heartbeat_interval_seconds);
        }
        if raw.max_concurrent_runs != 0 {
            effective.max_concurrent_runs = raw.max_concurrent_runs as usize;
        }
        if raw.max_concurrent_resumes != 0 {
            effective.max_concurrent_resumes = raw.max_concurrent_resumes as usize;
        }
        effective.drain = seconds(raw.drain_seconds);
        if raw.max_map_concurrency != 0 {
            effective.max_map_concurrency = raw.max_map_concurrency as usize;
        }
        if raw.max_map_items != 0 {
            effective.max_map_items = raw.max_map_items as usize;
        }
        if raw.max_parallel_branches != 0 {
            effective.max_parallel_branches = raw.max_parallel_branches as usize;
        }
        if raw.max_resume_attempts != 0 {
            effective.max_resume_attempts = raw.max_resume_attempts;
        }
        if raw.resume_backoff_initial_seconds != 0 {
            effective.resume_backoff_initial = seconds(raw.resume_backoff_initial_seconds);
        }
        // Decision: an UNSET maximum follows the initial wait (raised to it when that is longer),
        // like it follows the threshold in `defaults_for`, because the operator never chose a
        // maximum that the initial could contradict. An EXPLICIT maximum below the initial wait
        // stays an error (`validate`): two chosen values that disagree. Rejected: refusing an
        // unset maximum below an explicit initial (a startup failure over a value nobody set).
        if raw.resume_backoff_max_seconds != 0 {
            effective.resume_backoff_max = seconds(raw.resume_backoff_max_seconds);
        } else {
            effective.resume_backoff_max = effective
                .resume_backoff_max
                .max(effective.resume_backoff_initial);
        }
        effective.validate()?;
        Ok(effective)
    }

    /// Refuses a configuration the runner cannot work with; warns about a risky one.
    ///
    /// # Errors
    /// `WorkflowError::Storage` for a stale threshold under one second, a zero scan interval or
    /// concurrency limit, a value above the proto bound of its field (this also keeps
    /// `scan_interval * 8`, `Instant + delay` and the semaphore sizes from overflowing), or a
    /// heartbeat interval at or above the stale threshold AS THE STORAGE SEES IT (whole seconds,
    /// so a threshold of 1.5 s with a 1.2 s heartbeat is refused). A threshold below three
    /// heartbeat intervals is only logged.
    pub fn validate(&self) -> Result<(), WorkflowError> {
        if self.stale_threshold < Duration::from_secs(1) {
            return Err(invalid("the stale threshold must be at least one second"));
        }
        if self.scan_interval.is_zero() {
            return Err(invalid("the scan interval must not be zero"));
        }
        if self.max_concurrent_runs == 0 || self.max_concurrent_resumes == 0 {
            return Err(invalid("the concurrency limits must be at least 1"));
        }
        if self.max_map_concurrency == 0
            || self.max_map_items == 0
            || self.max_parallel_branches == 0
        {
            return Err(invalid("the fan-out limits must be at least 1"));
        }
        self.check_upper_bounds()?;
        self.check_resume_backoff()?;
        let effective_threshold = Duration::from_secs(self.stale_threshold_seconds());
        if self.heartbeat_interval >= effective_threshold {
            return Err(invalid(&format!(
                "the heartbeat interval ({:?}) must be shorter than the stale threshold ({:?}, \
                 whole seconds: {:?}); a live execution would be claimed away from under itself",
                self.heartbeat_interval, self.stale_threshold, effective_threshold
            )));
        }
        if self.stale_threshold < self.heartbeat_interval * 3 {
            tracing::warn!(
                stale_threshold = ?self.stale_threshold,
                heartbeat_interval = ?self.heartbeat_interval,
                "The stale threshold is below three heartbeat intervals; one late or lost \
                 heartbeat is enough to get a live execution claimed by another node"
            );
        }
        Ok(())
    }

    /// Refuses a value above the proto bound of its field (see the constants).
    fn check_upper_bounds(&self) -> Result<(), WorkflowError> {
        let durations = [
            (
                "stale threshold",
                self.stale_threshold,
                MAX_THRESHOLD_SECONDS,
            ),
            (
                "scan interval",
                self.scan_interval,
                MAX_SCAN_INTERVAL_SECONDS,
            ),
            (
                "heartbeat interval",
                self.heartbeat_interval,
                MAX_HEARTBEAT_SECONDS,
            ),
            ("drain", self.drain, MAX_DRAIN_SECONDS),
            (
                "resume backoff initial",
                self.resume_backoff_initial,
                MAX_RESUME_BACKOFF_SECONDS,
            ),
            (
                "resume backoff max",
                self.resume_backoff_max,
                MAX_RESUME_BACKOFF_SECONDS,
            ),
        ];
        for (name, value, max) in durations {
            if value > Duration::from_secs(u64::from(max)) {
                return Err(invalid(&format!(
                    "the {name} ({value:?}) is above the maximum of {max} seconds"
                )));
            }
        }
        let counts = [
            ("max_concurrent_runs", self.max_concurrent_runs, MAX_RUNS),
            (
                "max_concurrent_resumes",
                self.max_concurrent_resumes,
                MAX_RESUMES,
            ),
            (
                "max_resume_attempts",
                self.max_resume_attempts as usize,
                MAX_RESUME_ATTEMPTS,
            ),
            (
                "max_map_concurrency",
                self.max_map_concurrency,
                MAX_MAP_CONCURRENCY,
            ),
            ("max_map_items", self.max_map_items, MAX_MAP_ITEMS),
            (
                "max_parallel_branches",
                self.max_parallel_branches,
                MAX_PARALLEL_BRANCHES,
            ),
        ];
        for (name, value, max) in counts {
            if value > max as usize {
                return Err(invalid(&format!(
                    "{name} is {value}, above the maximum {max}"
                )));
            }
        }
        Ok(())
    }

    /// Refuses a poison-execution policy the runner cannot apply: no attempts at all, a first
    /// wait under the one second the storage requires, or a first wait above the longest.
    fn check_resume_backoff(&self) -> Result<(), WorkflowError> {
        if self.max_resume_attempts == 0 {
            return Err(invalid("max_resume_attempts must be at least 1"));
        }
        if self.resume_backoff_initial < Duration::from_secs(1) {
            return Err(invalid(
                "the resume backoff initial wait must be at least one second",
            ));
        }
        if self.resume_backoff_initial > self.resume_backoff_max {
            return Err(invalid(&format!(
                "the resume backoff initial wait ({:?}) must not exceed the maximum ({:?})",
                self.resume_backoff_initial, self.resume_backoff_max
            )));
        }
        Ok(())
    }

    /// The stale threshold in the whole seconds the storage takes (at least 1).
    pub(crate) fn stale_threshold_seconds(&self) -> u64 {
        self.stale_threshold.as_secs().max(1)
    }
}

/// The error of an unusable runner configuration.
fn invalid(reason: &str) -> WorkflowError {
    WorkflowError::Storage(format!("Workflow runner configuration: {reason}"))
}

/// Refuses a field above the bound the proto declares for it.
fn check_bounds(raw: &WorkflowRunnerConfig) -> Result<(), WorkflowError> {
    let fields = [
        (
            "stale_threshold_seconds",
            raw.stale_threshold_seconds,
            MAX_THRESHOLD_SECONDS,
        ),
        (
            "scan_interval_seconds",
            raw.scan_interval_seconds,
            MAX_SCAN_INTERVAL_SECONDS,
        ),
        (
            "heartbeat_interval_seconds",
            raw.heartbeat_interval_seconds,
            MAX_HEARTBEAT_SECONDS,
        ),
        ("max_concurrent_runs", raw.max_concurrent_runs, MAX_RUNS),
        (
            "max_concurrent_resumes",
            raw.max_concurrent_resumes,
            MAX_RESUMES,
        ),
        ("drain_seconds", raw.drain_seconds, MAX_DRAIN_SECONDS),
        (
            "max_resume_attempts",
            raw.max_resume_attempts,
            MAX_RESUME_ATTEMPTS,
        ),
        (
            "max_map_concurrency",
            raw.max_map_concurrency,
            MAX_MAP_CONCURRENCY,
        ),
        ("max_map_items", raw.max_map_items, MAX_MAP_ITEMS),
        (
            "max_parallel_branches",
            raw.max_parallel_branches,
            MAX_PARALLEL_BRANCHES,
        ),
        (
            "resume_backoff_initial_seconds",
            raw.resume_backoff_initial_seconds,
            MAX_RESUME_BACKOFF_SECONDS,
        ),
        (
            "resume_backoff_max_seconds",
            raw.resume_backoff_max_seconds,
            MAX_RESUME_BACKOFF_SECONDS,
        ),
    ];
    for (name, value, max) in fields {
        if value > max {
            return Err(invalid(&format!(
                "{name} is {value}, above the maximum {max}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> WorkflowRunnerConfig {
        WorkflowRunnerConfig::default()
    }

    fn reason(error: WorkflowError) -> String {
        match error {
            WorkflowError::Storage(message) => message,
            other => panic!("expected a Storage error, got {other:?}"),
        }
    }

    #[test]
    fn an_unset_message_and_an_empty_one_give_the_defaults() {
        let unset = RunnerConfig::from_proto(None).unwrap();
        assert_eq!(unset, RunnerConfig::default());
        assert_eq!(RunnerConfig::from_proto(Some(&message())).unwrap(), unset);
        assert_eq!(unset.stale_threshold, Duration::from_secs(300));
        assert_eq!(unset.scan_interval, Duration::from_secs(150));
        assert_eq!(unset.heartbeat_interval, Duration::from_secs(30));
        assert_eq!(unset.max_concurrent_runs, 256);
        assert_eq!(unset.max_concurrent_resumes, 16);
        assert_eq!(unset.drain, Duration::ZERO);
        assert_eq!(unset.max_resume_attempts, 5);
        assert_eq!(unset.resume_backoff_initial, unset.stale_threshold);
        assert_eq!(unset.resume_backoff_max, Duration::from_secs(3600));
    }

    #[test]
    fn the_default_backoff_follows_the_threshold_and_never_starts_above_its_maximum() {
        let config = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            stale_threshold_seconds: 7_200,
            heartbeat_interval_seconds: 30,
            ..message()
        }))
        .unwrap();
        assert_eq!(config.resume_backoff_initial, Duration::from_secs(7_200));
        assert_eq!(config.resume_backoff_max, Duration::from_secs(7_200));
    }

    #[test]
    fn an_unset_maximum_is_raised_to_an_explicit_longer_initial_wait() {
        let config = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            resume_backoff_initial_seconds: 7_200,
            ..message()
        }))
        .unwrap();
        assert_eq!(config.resume_backoff_initial, Duration::from_secs(7_200));
        assert_eq!(config.resume_backoff_max, Duration::from_secs(7_200));
        // A shorter initial wait leaves the default maximum alone
        let short = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            resume_backoff_initial_seconds: 10,
            ..message()
        }))
        .unwrap();
        assert_eq!(short.resume_backoff_max, Duration::from_secs(3600));
    }

    #[test]
    fn an_initial_backoff_above_the_maximum_is_refused() {
        let error = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            resume_backoff_initial_seconds: 600,
            resume_backoff_max_seconds: 60,
            ..message()
        }))
        .unwrap_err();
        assert!(reason(error).contains("must not exceed the maximum"));
        // A maximum below the DEFAULT initial (the threshold) is the same mistake
        let error = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            resume_backoff_max_seconds: 60,
            ..message()
        }))
        .unwrap_err();
        assert!(reason(error).contains("must not exceed the maximum"));
    }

    #[test]
    fn a_hand_built_poison_policy_is_validated_too() {
        let base = RunnerConfig::default();
        let broken = [
            RunnerConfig {
                max_resume_attempts: 0,
                ..base.clone()
            },
            RunnerConfig {
                resume_backoff_initial: Duration::from_millis(500),
                ..base.clone()
            },
            RunnerConfig {
                max_resume_attempts: 1_001,
                ..base.clone()
            },
            RunnerConfig {
                resume_backoff_max: Duration::from_secs(86_401),
                ..base.clone()
            },
        ];
        for config in broken {
            assert!(
                matches!(config.validate(), Err(WorkflowError::Storage(_))),
                "{config:?}"
            );
        }
    }

    #[test]
    fn the_defaults_follow_a_configured_threshold() {
        let config = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            stale_threshold_seconds: 60,
            ..message()
        }))
        .unwrap();
        assert_eq!(config.scan_interval, Duration::from_secs(30));
        assert_eq!(config.heartbeat_interval, Duration::from_secs(20));
        // The cap of the default heartbeat applies to a long threshold
        let long = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            stale_threshold_seconds: 3_600,
            ..message()
        }))
        .unwrap();
        assert_eq!(long.heartbeat_interval, MAX_DEFAULT_HEARTBEAT_INTERVAL);
        assert_eq!(long.scan_interval, Duration::from_secs(1_800));
    }

    #[test]
    fn explicit_values_win_over_the_defaults() {
        let config = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            stale_threshold_seconds: 100,
            scan_interval_seconds: 7,
            heartbeat_interval_seconds: 10,
            max_concurrent_runs: 3,
            max_concurrent_resumes: 2,
            drain_seconds: 5,
            max_resume_attempts: 3,
            resume_backoff_initial_seconds: 20,
            resume_backoff_max_seconds: 80,
            max_map_concurrency: 8,
            max_map_items: 50,
            max_parallel_branches: 4,
        }))
        .unwrap();
        assert_eq!(
            (
                config.max_map_concurrency,
                config.max_map_items,
                config.max_parallel_branches
            ),
            (8, 50, 4)
        );
        assert_eq!(config.max_resume_attempts, 3);
        assert_eq!(config.resume_backoff_initial, Duration::from_secs(20));
        assert_eq!(config.resume_backoff_max, Duration::from_secs(80));
        assert_eq!(config.scan_interval, Duration::from_secs(7));
        assert_eq!(config.heartbeat_interval, Duration::from_secs(10));
        assert_eq!(
            (config.max_concurrent_runs, config.max_concurrent_resumes),
            (3, 2)
        );
        assert_eq!(config.drain, Duration::from_secs(5));
    }

    #[test]
    fn a_heartbeat_at_or_above_the_threshold_is_refused() {
        for heartbeat in [60, 61, 600] {
            let error = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
                stale_threshold_seconds: 60,
                heartbeat_interval_seconds: heartbeat,
                ..message()
            }))
            .unwrap_err();
            assert!(reason(error).contains("must be shorter than the stale threshold"));
        }
    }

    #[test]
    fn a_heartbeat_between_a_third_and_the_threshold_is_accepted() {
        // Warned about (not asserted: the log is not the contract), not refused
        let config = RunnerConfig::from_proto(Some(&WorkflowRunnerConfig {
            stale_threshold_seconds: 60,
            heartbeat_interval_seconds: 40,
            ..message()
        }))
        .unwrap();
        assert_eq!(config.heartbeat_interval, Duration::from_secs(40));
    }

    #[test]
    fn values_above_the_proto_bounds_are_refused_by_name() {
        let cases = [
            WorkflowRunnerConfig {
                stale_threshold_seconds: 86_401,
                ..message()
            },
            WorkflowRunnerConfig {
                scan_interval_seconds: 86_401,
                ..message()
            },
            WorkflowRunnerConfig {
                heartbeat_interval_seconds: 3_601,
                ..message()
            },
            WorkflowRunnerConfig {
                max_concurrent_runs: 100_001,
                ..message()
            },
            WorkflowRunnerConfig {
                max_concurrent_resumes: 10_001,
                ..message()
            },
            WorkflowRunnerConfig {
                drain_seconds: 3_601,
                ..message()
            },
            WorkflowRunnerConfig {
                max_resume_attempts: 1_001,
                ..message()
            },
            WorkflowRunnerConfig {
                resume_backoff_initial_seconds: 86_401,
                ..message()
            },
            WorkflowRunnerConfig {
                resume_backoff_max_seconds: 86_401,
                ..message()
            },
        ];
        for case in cases {
            let text = reason(RunnerConfig::from_proto(Some(&case)).unwrap_err());
            assert!(text.contains("above the maximum"), "{text}");
        }
    }

    #[test]
    fn a_hand_built_configuration_is_validated_too() {
        let base = RunnerConfig::default();
        let broken = [
            RunnerConfig {
                stale_threshold: Duration::from_millis(500),
                ..base.clone()
            },
            RunnerConfig {
                scan_interval: Duration::ZERO,
                ..base.clone()
            },
            RunnerConfig {
                max_concurrent_runs: 0,
                ..base.clone()
            },
            RunnerConfig {
                max_concurrent_resumes: 0,
                ..base.clone()
            },
            // Above the proto bounds: no overflow in `scan_interval * 8`, `Instant + delay`
            RunnerConfig {
                scan_interval: Duration::MAX,
                ..base.clone()
            },
            RunnerConfig {
                stale_threshold: Duration::MAX,
                ..base.clone()
            },
            RunnerConfig {
                heartbeat_interval: Duration::from_secs(3_601),
                ..base.clone()
            },
            RunnerConfig {
                drain: Duration::MAX,
                ..base.clone()
            },
            RunnerConfig {
                max_concurrent_runs: usize::MAX,
                ..base.clone()
            },
            RunnerConfig {
                max_concurrent_resumes: 10_001,
                ..base.clone()
            },
        ];
        for config in broken {
            assert!(
                matches!(config.validate(), Err(WorkflowError::Storage(_))),
                "{config:?}"
            );
        }
        assert_eq!(base.stale_threshold_seconds(), 300);
    }

    #[test]
    fn the_threshold_is_compared_to_the_heartbeat_as_the_storage_floors_it() {
        // 1.5 s is 1 s to the storage, which is shorter than a 1.2 s heartbeat
        let floored = RunnerConfig {
            stale_threshold: Duration::from_millis(1_500),
            heartbeat_interval: Duration::from_millis(1_200),
            ..RunnerConfig::default()
        };
        let text = reason(floored.validate().unwrap_err());
        assert!(text.contains("whole seconds"), "{text}");
        let fine = RunnerConfig {
            heartbeat_interval: Duration::from_millis(900),
            ..floored
        };
        fine.validate().unwrap();
    }

    #[test]
    fn defaults_for_derives_everything_from_the_threshold() {
        let config = RunnerConfig::defaults_for(Duration::from_secs(90));
        assert_eq!(config.scan_interval, Duration::from_secs(45));
        assert_eq!(config.heartbeat_interval, Duration::from_secs(30));
        assert_eq!(
            RunnerConfig::defaults_for(Duration::from_secs(300)),
            RunnerConfig::default()
        );
        config.validate().unwrap();
    }
}
