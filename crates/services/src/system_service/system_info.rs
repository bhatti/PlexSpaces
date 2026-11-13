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

//! Static facts about this node's build and host for `GetSystemInfo`.

use plexspaces_proto::system::v1::SystemInfo;

/// Build-time and host information (version, commit, platform, CPU and memory totals).
pub(super) fn build_system_info() -> SystemInfo {
    // Get system info using sysinfo
    use sysinfo::System;
    let mut system = System::new();
    system.refresh_all();

    let total_memory = system.total_memory();
    let cpu_count = system.cpus().len() as u32;

    // Get build-time information from environment variables (set by build.rs or CI/CD)
    let build_date = option_env!("PLEXSPACES_BUILD_DATE")
        .or_else(|| option_env!("VERGEN_BUILD_TIMESTAMP"))
        .unwrap_or("unknown")
        .to_string();
    let git_commit = option_env!("PLEXSPACES_GIT_COMMIT")
        .or_else(|| option_env!("VERGEN_GIT_SHA"))
        .or(option_env!("GIT_COMMIT"))
        .unwrap_or("unknown")
        .to_string();

    SystemInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        build_date,
        git_commit,
        uptime: Some(plexspaces_proto::prost_types::Duration {
            seconds: sysinfo::System::uptime() as i64,
            nanos: 0,
        }),
        hostname: std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string()),
        platform: sysinfo::System::name().unwrap_or_default(),
        architecture: std::env::consts::ARCH.to_string(),
        cpu_cores: cpu_count as i32,
        total_memory_mb: total_memory / (1024 * 1024),
        features: enabled_features(),
    }
}

/// Enabled features (compile-time feature flags).
// Every push sits behind its own feature flag, so there is no single `vec![..]` to build.
#[allow(clippy::vec_init_then_push)]
fn enabled_features() -> Vec<String> {
    let mut enabled_features = Vec::new();
    #[cfg(feature = "sqlite-backend")]
    enabled_features.push("sqlite-backend".to_string());
    #[cfg(feature = "postgres-backend")]
    enabled_features.push("postgres-backend".to_string());
    #[cfg(feature = "redis-backend")]
    enabled_features.push("redis-backend".to_string());
    #[cfg(feature = "kafka-backend")]
    enabled_features.push("kafka-backend".to_string());
    enabled_features
}
