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

//! Fatal-error termination of the process: [`fatal_exit`].

use std::io::Write;

/// Exits the process with a non-zero code for fatal configuration errors during start-up.
///
/// Flushes stdout/stderr and writes the reason to stderr (it survives a missing tracing
/// subscriber), then uses `libc::_exit()` on Unix so no cleanup handler or spawned task can
/// keep the process alive, even when called inside a tokio task. Other platforms fall back to
/// `std::process::exit()`.
///
/// ## Design decision
/// No channel to the CLI's main task and no global state: a build-time failure runs inside the
/// very task that would receive it, and the receiving arm could only print the reason and exit
/// 1, which this function already does. Rejected: an injected handler threaded through
/// NodeBuilder and the locator for the same observable result.
///
/// Under `cfg(test)` of this crate it panics instead of exiting. Integration test binaries
/// link the non-test library, so they must not reach it.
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
