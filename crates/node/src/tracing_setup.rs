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

//! Console tracing setup for a node (`RUST_LOG` filter). No exporter is wired; runtime tracing
//! control is `TracingControlService`.

use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Installs the global console subscriber; `RUST_LOG` sets the filter (default `info`).
///
/// Spans go to the fmt layer only. No OpenTelemetry exporter is wired, so `OTEL_*` variables
/// are not read.
pub async fn init_tracing() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Get log level from environment or use default
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Create tracing subscriber with formatting
    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_target(false));

    // Initialize subscriber
    subscriber.init();

    tracing::info!("Tracing initialized");

    // Spans go to the fmt layer only; runtime tracing control is TracingControlService.

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_init_tracing() {
        // Test that tracing initialization doesn't panic
        let result = init_tracing().await;
        assert!(result.is_ok());
    }
}
