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

//! Wait and signal steps.

use super::*;

impl WorkflowExecutor {
    /// Execute wait step - delays execution for a specified duration or until a timestamp
    ///
    /// - Supports duration in milliseconds (duration_ms) or seconds (duration_secs)
    /// - Supports waiting until a specific timestamp (until)
    /// - Past timestamps or zero duration complete immediately
    /// - Input passes through unchanged (no transformation)
    ///
    /// # Returns
    /// Input value unchanged (passthrough)
    ///
    /// # Errors
    /// WorkflowError if step config is invalid; the step is recorded as failed
    pub(super) async fn execute_wait_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &ResumeLog,
    ) -> Result<Value, WorkflowError> {
        // A wait that was RUNNING at the crash restarts its full duration: the executor keeps
        // no record of how much of it had passed. A COMPLETED wait is skipped.
        let step_exec_id = match self
            .begin_step(ctx, execution_id, step, &input, log)
            .await?
        {
            Begun::Reused(output) => return Ok(output),
            Begun::Started(id) => id,
        };

        let wait = match Self::wait_duration(&step_config_value(step), chrono::Utc::now()) {
            Ok(wait) => wait,
            Err(error) => {
                let message = error.to_string();
                return self.fail_step(ctx, &step_exec_id, &message, error).await;
            }
        };
        if !wait.is_zero() {
            sleep(wait).await;
        }

        // Passthrough
        self.complete_step(ctx, &step_exec_id, input).await
    }

    /// How long a wait step waits, given the time `now`.
    ///
    /// `duration_ms`, `duration_secs` (fractions allowed) and `until` (an RFC 3339 timestamp;
    /// one in the past waits zero) are tried in that order.
    ///
    /// # Errors
    /// `InvalidDefinition` for a duration that is negative, not a number or too large to
    /// represent, an unparsable timestamp, or a config with none of the three keys.
    pub(super) fn wait_duration(
        config: &Value,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Duration, WorkflowError> {
        if let Some(duration_ms) = Self::config_u64(config, "duration_ms")? {
            return Ok(Duration::from_millis(duration_ms));
        }
        match config.get("duration_secs") {
            None | Some(Value::Null) => {}
            Some(secs) => {
                let secs = secs.as_f64().ok_or_else(|| {
                    WorkflowError::InvalidDefinition("'duration_secs' must be a number".to_string())
                })?;
                return Duration::try_from_secs_f64(secs).map_err(|e| {
                    WorkflowError::InvalidDefinition(format!(
                        "'duration_secs' is not a valid duration: {}",
                        e
                    ))
                });
            }
        }
        if let Some(until) = config.get("until").and_then(|v| v.as_str()) {
            let until_time = chrono::DateTime::parse_from_rfc3339(until).map_err(|_| {
                WorkflowError::InvalidDefinition(format!(
                    "Invalid timestamp format in Wait step: {}",
                    until
                ))
            })?;
            // A negative difference is a timestamp in the past: no wait
            return Ok(until_time
                .signed_duration_since(now)
                .to_std()
                .unwrap_or(Duration::ZERO));
        }
        Err(WorkflowError::InvalidDefinition(
            "Wait step requires 'duration_ms', 'duration_secs', or 'until' config".to_string(),
        ))
    }

    /// Execute signal step - waits for external signal (Awakeable pattern)
    ///
    /// - Waits for the signal by name (config.signal_name): woken by the storage's bell, and polling with a backoff capped at one second (thirty with a bell) for signals stored elsewhere
    /// - Optional timeout (config.timeout_ms); without one the step waits until cancelled
    /// - Merges input with signal payload when received
    /// - Fails if timeout expires without signal
    ///
    /// # Returns
    /// Merged input + signal payload
    ///
    /// # Errors
    /// WorkflowError if timeout expires or config is invalid; the step is recorded as failed
    pub(super) async fn execute_signal_step(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step: &Step,
        input: Value,
        log: &ResumeLog,
    ) -> Result<Value, WorkflowError> {
        // A COMPLETED signal step is skipped and its merged output (which holds the payload
        // it consumed) feeds the next step. A signal consumed by a step that was RUNNING at
        // the crash is lost: the signal is gone from the storage, so the re-run waits for a
        // new one (the storage keeps no history of consumed signals to re-read).
        let step_exec_id = match self
            .begin_step(ctx, execution_id, step, &input, log)
            .await?
        {
            Begun::Reused(output) => return Ok(output),
            Begun::Started(id) => id,
        };

        let config = step_config_value(step);
        let (signal_name, timeout) = match Self::signal_config(&config) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = error.to_string();
                return self.fail_step(ctx, &step_exec_id, &message, error).await;
            }
        };

        // A storage error while waiting fails the step as well; it must not stay RUNNING
        let received = self
            .wait_for_signal(ctx, execution_id, signal_name, timeout)
            .await;
        match received {
            Err(error) => {
                let message = error.to_string();
                self.fail_step(ctx, &step_exec_id, &message, error).await
            }
            Ok(Some(payload)) => {
                let merged = Self::merge_json_objects(&input, &payload);
                self.complete_step(ctx, &step_exec_id, merged).await
            }
            Ok(None) => {
                let message = format!(
                    "Signal '{}' not received within {}ms timeout",
                    signal_name,
                    timeout.map_or(0, |t| t.as_millis())
                );
                let error = WorkflowError::Execution(message.clone());
                self.fail_step(ctx, &step_exec_id, &message, error).await
            }
        }
    }

    /// The signal name and optional timeout of a signal step's config.
    pub(super) fn signal_config(config: &Value) -> Result<(&str, Option<Duration>), WorkflowError> {
        let signal_name = config
            .get("signal_name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                WorkflowError::InvalidDefinition(
                    "Signal step requires 'signal_name' in config".to_string(),
                )
            })?;
        let timeout = Self::config_u64(config, "timeout_ms")?.map(Duration::from_millis);
        Ok((signal_name, timeout))
    }

    /// Delay before re-checking a signal after `checks` checks without one: starts at
    /// [`SIGNAL_POLL_INITIAL`], doubles, stays at `cap`, and is reduced by up to
    /// [`SIGNAL_POLL_JITTER`] at random.
    pub(super) fn signal_poll_delay(checks: u32, cap: Duration, rng: &mut impl Rng) -> Duration {
        let policy = RetryPolicy {
            initial_delay: Some(prost_types::Duration {
                seconds: 0,
                nanos: SIGNAL_POLL_INITIAL.subsec_nanos() as i32,
            }),
            max_delay: Some(prost_types::Duration {
                seconds: cap.as_secs() as i64,
                nanos: 0,
            }),
            backoff_multiplier: 2.0,
            jitter_ratio: SIGNAL_POLL_JITTER,
            ..Default::default()
        };
        compute_backoff(&policy, checks.saturating_add(1), rng)
    }

    /// The delay before the check after `checks` empty ones, or `None` if the time `remaining`
    /// until the deadline (`None` for no deadline) is used up. The delay never runs past the
    /// deadline.
    pub(super) fn next_signal_delay(
        checks: u32,
        cap: Duration,
        remaining: Option<Duration>,
        rng: &mut impl Rng,
    ) -> Option<Duration> {
        let delay = Self::signal_poll_delay(checks, cap, rng);
        match remaining {
            None => Some(delay),
            Some(remaining) if remaining.is_zero() => None,
            Some(remaining) => Some(delay.min(remaining)),
        }
    }

    /// Consume the signal `signal_name` as soon as it exists; `None` once `timeout` has passed
    /// without one. The signal is checked once more at the deadline, so a signal that arrives
    /// during the last delay is not missed.
    pub(super) async fn wait_for_signal(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        signal_name: &str,
        timeout: Option<Duration>,
    ) -> Result<Option<Value>, WorkflowError> {
        // A timeout too large for the clock to represent never expires
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        let mut checks = 0u32;
        let bell = self.storage.signal_bell();
        let cap = if bell.is_some() {
            SIGNAL_POLL_MAX_WITH_BELL
        } else {
            SIGNAL_POLL_MAX
        };
        loop {
            // Registered BEFORE the check: a signal stored between the check and the wait
            // below still wakes this wait (`notify_waiters` leaves no permit behind).
            let notified = bell.as_ref().map(|bell| bell.notified());
            let mut notified = std::pin::pin!(notified);
            if let Some(notified) = notified.as_mut().as_pin_mut() {
                notified.enable();
            }
            if let Some(payload) = self
                .storage
                .check_signal(ctx, execution_id, signal_name)
                .await?
            {
                return Ok(Some(payload));
            }
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            // The generator is not `Send`, so it must be gone before the sleep below
            let next_delay = {
                let mut rng = rand::thread_rng();
                Self::next_signal_delay(checks, cap, remaining, &mut rng)
            };
            let Some(delay) = next_delay else {
                return Ok(None);
            };
            checks = checks.saturating_add(1);
            match notified.as_pin_mut() {
                Some(notified) => {
                    tokio::select! {
                        _ = notified => {}
                        _ = sleep(delay) => {}
                    }
                }
                None => sleep(delay).await,
            }
        }
    }
}
