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

//! Fatal-error termination of the process: the channel the CLI registers and [`fatal_exit`].

use std::io::Write;
use std::sync::OnceLock;

/// Global fatal error channel sender (Go-style graceful shutdown pattern)
/// Uses Mutex to allow taking ownership of oneshot::Sender (which can't be cloned)
static FATAL_ERROR_TX: OnceLock<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<String>>>> =
    OnceLock::new();

/// Register fatal error channel sender (called once by CLI)
pub fn register_fatal_error_channel(tx: tokio::sync::oneshot::Sender<String>) {
    FATAL_ERROR_TX.set(std::sync::Mutex::new(Some(tx))).ok();
}

/// Exit the process immediately with a non-zero code
///
/// ## Purpose
/// Forces immediate process termination, flushing all output first.
/// This is used for fatal configuration errors during initialization.
///
/// ## Behavior
/// - Flushes stdout and stderr
/// - Attempts to signal main thread via global channel (if registered) - Go-style graceful shutdown
/// - Uses libc::_exit() on Unix for immediate termination (bypasses cleanup)
/// - Falls back to std::process::exit() on other platforms
/// - Does not wait for any tasks or cleanup
///
/// ## Testing
/// In test mode (detected via `cfg(test)` or `PLEXSPACES_TEST_MODE` env var),
/// this function panics instead of exiting, allowing tests to verify the error.
///
/// ## Note
/// We use libc::_exit() because it terminates the process immediately without
/// running any cleanup handlers, which ensures spawned tasks don't keep the
/// process alive. This works even when called from within a spawned tokio task.
pub(crate) fn fatal_exit(message: &str) -> ! {
    tracing::error!("{}", message);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();

    // In test mode, panic instead of exiting (allows tests to verify behavior)
    #[cfg(test)]
    panic!("FATAL EXIT (test mode): {}", message);

    #[cfg(not(test))]
    terminate_process(message)
}

/// Signals the main thread (if a channel is registered) and terminates the process immediately.
#[cfg(not(test))]
fn terminate_process(message: &str) -> ! {
    // Signal main thread via global channel (if registered)
    if let Some(tx_mutex) = FATAL_ERROR_TX.get() {
        if let Ok(mut tx_guard) = tx_mutex.lock() {
            if let Some(tx) = tx_guard.take() {
                let _ = tx.send(message.to_string());
                // Brief delay to allow main thread to receive signal
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }

    // The process dies without unwinding, so the reason must reach stderr even when no tracing
    // subscriber is installed.
    let _ = writeln!(std::io::stderr(), "{message}");
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();

    // Production: Use _exit() for immediate termination - bypasses all cleanup
    // CRITICAL: Must use _exit() not exit() to bypass tokio runtime cleanup
    // This works even when called from within a tokio async context
    #[cfg(unix)]
    {
        unsafe {
            libc::_exit(1);
        }
    }
    #[cfg(not(unix))]
    {
        // On non-Unix, use exit() which should still work
        std::process::exit(1);
    }
}
