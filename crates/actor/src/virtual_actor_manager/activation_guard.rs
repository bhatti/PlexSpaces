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

//! Single-flight activation guard of virtual actors.
//!
//! Concurrent callers addressing a passivated actor must trigger exactly one activation. The
//! first caller wins a [`ActivationGuard`]; the others get an [`ActivationWait`] that resolves
//! when the winner's guard is dropped. The release is recorded in a flag before waiters are
//! woken, so a waiter that arrives after (or while) the winner finishes never misses the
//! wakeup.

use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::Notify;

use super::types::InstanceKey;
use crate::actor_instance::MAX_GRACEFUL_STOP;

/// Time allowed for spawning an actor and running its init, on top of a stop.
const ACTIVATION_ALLOWANCE: Duration = Duration::from_secs(30);

/// How long a caller waits for the holder of an activation guard before giving up. The holder
/// is an activation (spawn plus init) or a stop (eviction, passivation, explicit stop), whose
/// longest legitimate run is [`MAX_GRACEFUL_STOP`], so the wait is derived from both; it only
/// bounds a stuck holder.
pub const ACTIVATION_WAIT_TIMEOUT: Duration =
    Duration::from_secs(MAX_GRACEFUL_STOP.as_secs() + ACTIVATION_ALLOWANCE.as_secs());

/// Release flag plus wakeup of one in-flight activation.
pub(super) struct ActivationSignal {
    released: AtomicBool,
    notify: Notify,
}

impl ActivationSignal {
    pub(super) fn new() -> Self {
        Self {
            released: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// Outcome of [`VirtualActorManager::try_acquire_activation`](super::VirtualActorManager::try_acquire_activation).
pub enum ActivationAttempt {
    /// This caller activates the actor and must keep the guard until it is done.
    Winner(ActivationGuard),
    /// Another caller is activating the actor.
    InFlight(ActivationWait),
}

/// Ownership of one activation; releases it and wakes all waiters on drop.
pub struct ActivationGuard {
    in_flight: Arc<DashMap<InstanceKey, Arc<ActivationSignal>>>,
    key: InstanceKey,
    signal: Arc<ActivationSignal>,
}

impl ActivationGuard {
    pub(super) fn new(
        in_flight: Arc<DashMap<InstanceKey, Arc<ActivationSignal>>>,
        key: InstanceKey,
        signal: Arc<ActivationSignal>,
    ) -> Self {
        Self {
            in_flight,
            key,
            signal,
        }
    }
}

impl Drop for ActivationGuard {
    fn drop(&mut self) {
        // Remove first so a caller arriving after the release starts a new activation (or
        // finds the live actor) instead of waiting on a finished one.
        self.in_flight
            .remove_if(&self.key, |_, current| Arc::ptr_eq(current, &self.signal));
        self.signal.release();
    }
}

/// A caller's wait for the activation another caller is performing.
pub struct ActivationWait {
    signal: Arc<ActivationSignal>,
    actor: String,
}

/// The activation did not finish within the wait timeout.
#[derive(Debug, thiserror::Error)]
#[error("timed out after {timeout:?} waiting for the activation of actor '{actor}'")]
pub struct ActivationWaitTimedOut {
    /// Actor whose activation was awaited.
    pub actor: String,
    /// Time waited.
    pub timeout: Duration,
}

impl ActivationWait {
    pub(super) fn new(signal: Arc<ActivationSignal>, actor: String) -> Self {
        Self { signal, actor }
    }

    /// Waits until the winner releases its guard, at most `timeout`.
    ///
    /// The notification is armed before the release flag is read, so a release that happens
    /// at any point (even before this call) ends the wait.
    pub async fn wait(self, timeout: Duration) -> Result<(), ActivationWaitTimedOut> {
        let released = async {
            loop {
                let mut notified = pin!(self.signal.notify.notified());
                notified.as_mut().enable();
                if self.signal.released.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, released)
            .await
            .map_err(|_| ActivationWaitTimedOut {
                actor: self.actor.clone(),
                timeout,
            })
    }
}
