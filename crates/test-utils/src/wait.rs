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

//! Bounds for waits in tests.

use std::future::Future;
use std::task::Poll;
use std::time::Duration;

use tokio::time::Instant;

/// How long a test waits for something that must happen. It guards against a hang and is never
/// an expectation of how long the thing takes: a wait returns as soon as its condition holds.
pub const HANG_GUARD: Duration = Duration::from_secs(30);

/// How far [`run_in_virtual_time`] moves the clock each time the future it runs is waiting: the
/// resolution of tokio's timers.
pub const VIRTUAL_STEP: Duration = Duration::from_millis(1);

/// The most virtual time [`run_in_virtual_time`] lets `work` wait before it gives up and
/// panics: work that never finishes fails the test in a bounded number of polls instead of
/// hanging it.
pub const VIRTUAL_TIME_LIMIT: Duration = Duration::from_secs(600);

/// Restores the normal clock when dropped, also when the work being run panics.
struct ResumeClock;

impl Drop for ResumeClock {
    fn drop(&mut self) {
        tokio::time::resume();
    }
}

/// Runs `work` on a paused clock that moves forward by [`VIRTUAL_STEP`] every time `work` is
/// waiting, and returns its output. A wait of `n` milliseconds then costs `n` polls instead of
/// real time.
///
/// Plain `tokio::time::pause` moves the clock by itself whenever the runtime has nothing ready
/// to run, which includes the moments a task waits for a blocking thread, such as the SQLite
/// worker behind a pool: a timer that is only a time limit (the 30 second wait of a pool
/// acquire) can then fire while the awaited result is on its way. Here the runtime is never
/// idle, because this future keeps itself ready, and the clock moves only by one step per poll
/// of `work`. The step is small so that a query that takes real time moves the clock far less
/// than such a limit; waits of minutes cost tens of thousands of polls, so keep waits in tests
/// to seconds.
///
/// The step is per poll, not per real millisecond: while `work` waits for real I/O (a
/// database query on a blocking thread) every poll that finds it still pending also advances
/// the clock, so slow I/O consumes virtual time and a timer shorter than the I/O can fire
/// before the answer arrives. Use it for waits that are timers of the code under test, with
/// limits that are long compared with the I/O.
///
/// # Panics
/// If `work` has not finished after [`VIRTUAL_TIME_LIMIT`] of virtual time. The clock is
/// restored in that case and when `work` itself panics.
///
/// Pauses the clock, so it must not already be paused, and requires a current-thread runtime.
/// The clock runs normally again when `work` is done, so that what the test does next (reading
/// a database, say) is not exposed to the auto-advance described above.
///
/// # Examples
/// ```rust,no_run
/// # async fn doc() {
/// use plexspaces_test_utils::wait::run_in_virtual_time;
/// use std::time::Duration;
/// let started = tokio::time::Instant::now();
/// run_in_virtual_time(tokio::time::sleep(Duration::from_secs(5))).await;
/// assert!(started.elapsed() >= Duration::from_secs(5));
/// # }
/// ```
pub async fn run_in_virtual_time<F: Future>(work: F) -> F::Output {
    run_in_virtual_time_for(work, VIRTUAL_TIME_LIMIT).await
}

/// [`run_in_virtual_time`] with a limit of its own.
async fn run_in_virtual_time_for<F: Future>(work: F, limit: Duration) -> F::Output {
    tokio::time::pause();
    let _resume = ResumeClock;
    let max_steps = limit.as_millis() / VIRTUAL_STEP.as_millis();
    let mut steps = 0u128;
    let mut work = std::pin::pin!(work);
    loop {
        let polled = std::future::poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx))).await;
        if let Poll::Ready(output) = polled {
            return output;
        }
        steps += 1;
        assert!(
            steps <= max_steps,
            "run_in_virtual_time: the work was still waiting after {limit:?} of virtual time"
        );
        tokio::task::yield_now().await;
        tokio::time::advance(VIRTUAL_STEP).await;
    }
}

/// Waits until `condition` holds; returns false if it does not within `deadline`.
///
/// For state that changes on another task and announces nothing a test could await. The
/// condition is re-checked after yielding to the other tasks, never after a sleep. Prefer an
/// event, channel or `Notify` whenever the code under test offers one.
///
/// # Examples
/// ```rust,no_run
/// # async fn doc() {
/// use plexspaces_test_utils::wait::{wait_until, HANG_GUARD};
/// let counter = std::sync::atomic::AtomicUsize::new(1);
/// let drained = wait_until(HANG_GUARD, || async {
///     counter.load(std::sync::atomic::Ordering::SeqCst) == 0
/// })
/// .await;
/// # }
/// ```
pub async fn wait_until<F, Fut>(deadline: Duration, mut condition: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    wait_for(deadline, || {
        let holds = condition();
        async move { holds.await.then_some(()) }
    })
    .await
    .is_some()
}

/// Waits until `probe` yields a value and returns it; `None` if it does not within `deadline`.
/// Like [`wait_until`], for when the test needs the value that satisfied the wait.
///
/// The deadline is measured on the clock the test runs on, so this is for real time only. Under
/// a paused clock (`start_paused`) the clock does not move while the test polls, the deadline is
/// never reached and a condition that never holds spins forever: use [`wait_for_paused`] there.
pub async fn wait_for<T, F, Fut>(deadline: Duration, mut probe: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let give_up = Instant::now() + deadline;
    loop {
        if let Some(value) = probe().await {
            return Some(value);
        }
        if Instant::now() >= give_up {
            return None;
        }
        tokio::task::yield_now().await;
    }
}

/// How far [`wait_for_paused`] moves the paused clock each time its probe finds nothing.
pub const PAUSED_STEP: Duration = Duration::from_millis(1);

/// [`wait_until`] for a test on a paused clock: each time the condition does not hold, the clock
/// advances by [`PAUSED_STEP`], so `deadline` of virtual time costs `deadline / PAUSED_STEP`
/// checks and no real time. See [`wait_for_paused`] for when to use it.
///
/// # Examples
/// ```rust,no_run
/// # async fn doc() {
/// use plexspaces_test_utils::wait::wait_until_paused;
/// use std::time::Duration;
/// // In a `#[tokio::test(start_paused = true)]`: the timer fires after 5 s of virtual time.
/// let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
/// let flag = fired.clone();
/// tokio::spawn(async move {
///     tokio::time::sleep(Duration::from_secs(5)).await;
///     flag.store(true, std::sync::atomic::Ordering::SeqCst);
/// });
/// assert!(
///     wait_until_paused(Duration::from_secs(30), || async {
///         fired.load(std::sync::atomic::Ordering::SeqCst)
///     })
///     .await
/// );
/// # }
/// ```
pub async fn wait_until_paused<F, Fut>(deadline: Duration, mut condition: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    wait_for_paused(deadline, || {
        let holds = condition();
        async move { holds.await.then_some(()) }
    })
    .await
    .is_some()
}

/// [`wait_for`] for a test on a paused clock (`#[tokio::test(start_paused = true)]`): waits
/// until `probe` yields a value and returns it; `None` once `deadline` of virtual time has
/// passed.
///
/// Each time the probe finds nothing the task yields to the others and then advances the clock
/// by [`PAUSED_STEP`], so timers of the code under test fire in order and the deadline is always
/// reached: a condition that never holds returns `None` after `deadline / PAUSED_STEP` probes
/// instead of spinning.
///
/// # Why a separate function
/// [`wait_for`] compares `tokio::time::Instant`s and never moves the clock, which is right on
/// the real clock and wrong on a paused one. Detecting a paused clock inside `wait_for` would
/// make its behaviour depend on hidden state, and [`run_in_virtual_time`] needs the work to be
/// wrapped; the explicit name states which clock the test runs on. Rejected: one function that
/// guesses.
///
/// # Limits
/// Pure timer logic only. The step is per miss, not per real millisecond, so while the probe
/// waits for real I/O (SQLite on a blocking thread) every miss still consumes virtual time and a
/// timer shorter than the I/O can fire first; use [`run_in_virtual_time`] there, or an event.
///
/// # Panics
/// If the clock is not paused (`tokio::time::advance` requires a paused clock).
pub async fn wait_for_paused<T, F, Fut>(deadline: Duration, mut probe: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let give_up = Instant::now() + deadline;
    loop {
        if let Some(value) = probe().await {
            return Some(value);
        }
        if Instant::now() >= give_up {
            return None;
        }
        tokio::task::yield_now().await;
        tokio::time::advance(PAUSED_STEP).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn returns_once_another_task_makes_the_condition_true() {
        let flag = Arc::new(AtomicUsize::new(0));
        let setter = flag.clone();
        tokio::spawn(async move { setter.store(1, Ordering::SeqCst) });

        assert!(wait_until(HANG_GUARD, || async { flag.load(Ordering::SeqCst) == 1 }).await);
    }

    #[tokio::test]
    async fn a_wait_takes_virtual_time_only() {
        let started = Instant::now();
        let output = run_in_virtual_time(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            "done"
        })
        .await;

        assert_eq!(output, "done");
        assert!(started.elapsed() >= Duration::from_secs(60));
    }

    #[tokio::test]
    async fn work_that_never_waits_finishes_without_moving_the_clock() {
        let (before, after) = run_in_virtual_time(async {
            let before = Instant::now();
            (before, Instant::now())
        })
        .await;

        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn the_clock_runs_normally_again_afterwards() {
        run_in_virtual_time(async {}).await;

        // Panics if the clock were still paused
        tokio::time::pause();
        tokio::time::resume();
    }

    #[tokio::test]
    #[should_panic(expected = "still waiting after 50ms of virtual time")]
    async fn work_that_never_finishes_fails_instead_of_hanging() {
        run_in_virtual_time_for(std::future::pending::<()>(), Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn the_clock_runs_normally_again_after_a_timeout() {
        let outcome = tokio::spawn(run_in_virtual_time_for(
            std::future::pending::<()>(),
            Duration::from_millis(5),
        ))
        .await;
        assert!(outcome.unwrap_err().is_panic());

        // Panics if the clock were still paused
        tokio::time::pause();
        tokio::time::resume();
    }

    #[tokio::test]
    async fn the_clock_runs_normally_again_after_the_work_panics() {
        let outcome = tokio::spawn(run_in_virtual_time(async {
            tokio::time::sleep(Duration::from_millis(3)).await;
            panic!("the work failed");
        }))
        .await;
        assert!(outcome.unwrap_err().is_panic());

        // Panics if the clock were still paused
        tokio::time::pause();
        tokio::time::resume();
    }

    #[tokio::test]
    async fn work_that_finishes_within_the_limit_is_not_cut_short() {
        let output = run_in_virtual_time_for(
            async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                "done"
            },
            Duration::from_millis(50),
        )
        .await;

        assert_eq!(output, "done");
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_at_the_deadline_when_the_condition_never_holds() {
        let checks = AtomicUsize::new(0);

        let met = wait_until(Duration::from_secs(5), || async {
            checks.fetch_add(1, Ordering::SeqCst);
            // Paused time only moves when every task waits, so let it move.
            tokio::time::sleep(Duration::from_secs(1)).await;
            false
        })
        .await;

        assert!(!met);
        assert_eq!(
            checks.load(Ordering::SeqCst),
            5,
            "one check per second until the deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_wait_sees_a_timer_of_another_task_fire() {
        let fired = Arc::new(AtomicUsize::new(0));
        let setter = fired.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            setter.store(1, Ordering::SeqCst);
        });
        let started = Instant::now();

        let met =
            wait_until_paused(HANG_GUARD, || async { fired.load(Ordering::SeqCst) == 1 }).await;

        assert!(met);
        // The timer's task runs one step after the clock reaches it, so the wait ends within a
        // step of the 5 s.
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(5), "{elapsed:?}");
        assert!(
            elapsed <= Duration::from_secs(5) + PAUSED_STEP,
            "{elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_wait_gives_up_at_the_deadline_when_nothing_happens() {
        let checks = AtomicUsize::new(0);
        let started = Instant::now();

        let met = wait_until_paused(Duration::from_millis(50), || async {
            checks.fetch_add(1, Ordering::SeqCst);
            false
        })
        .await;

        assert!(!met);
        assert_eq!(started.elapsed(), Duration::from_millis(50));
        assert_eq!(
            checks.load(Ordering::SeqCst),
            51,
            "one check per step, the first at 0 ms"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_wait_returns_the_value_that_satisfied_it() {
        let started = Instant::now();

        let value = wait_for_paused(HANG_GUARD, || async {
            (started.elapsed() >= Duration::from_millis(7)).then_some("ready")
        })
        .await;

        assert_eq!(value, Some("ready"));
        assert_eq!(started.elapsed(), Duration::from_millis(7));
    }

    #[tokio::test(start_paused = true)]
    async fn a_paused_wait_on_a_condition_that_already_holds_does_not_move_the_clock() {
        let started = Instant::now();

        assert!(wait_until_paused(HANG_GUARD, || async { true }).await);

        assert_eq!(started.elapsed(), Duration::ZERO);
    }
}
