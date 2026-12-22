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

//! Firecracker-specific error types

/// Firecracker error type
#[derive(Debug, thiserror::Error)]
pub enum FirecrackerError {
    /// VM creation failed
    #[error("VM creation failed: {0}")]
    VmCreationFailed(String),

    /// VM boot failed
    #[error("VM boot failed: {0}")]
    VmBootFailed(String),

    /// VM operation failed
    #[error("VM operation failed: {0}")]
    VmOperationFailed(String),

    /// Network setup failed
    #[error("Network setup failed: {0}")]
    NetworkSetupFailed(String),

    /// Firecracker API error
    #[error("Firecracker API error: {0}")]
    ApiError(String),

    /// VM not found
    #[error("VM not found: {0}")]
    VmNotFound(String),

    /// Configuration error
    #[error("Configuration error: {0}")]
    ConfigurationError(String),

    /// An identifier (VM, drive or interface id) outside `[A-Za-z0-9_-]{1,64}`. The value is
    /// escaped and truncated so a hostile id cannot forge or flood a log line.
    #[error("Invalid {kind} id {id}: must match ^[A-Za-z0-9_-]{{1,64}}$")]
    InvalidId {
        /// What the id names ("VM", "drive", "network interface").
        kind: &'static str,
        /// The rejected value, escaped and truncated for display.
        id: String,
    },

    /// A path that is not inside the runtime directory was about to be modified.
    #[error("Path {0} is outside the runtime directory")]
    PathOutsideRuntimeDir(String),

    /// The runtime directory (or a VM directory in it) is not private to this user.
    #[error("Insecure runtime directory {path}: {reason}")]
    InsecureRuntimeDir {
        /// The directory that failed the check.
        path: String,
        /// Why it was refused.
        reason: String,
    },

    /// Two VM ids hash to the same TAP device name.
    #[error("TAP name {tap} for VM {vm_id} is already claimed by VM {owner}")]
    TapNameCollision {
        /// The contested TAP name.
        tap: String,
        /// The VM that asked for it.
        vm_id: String,
        /// The VM that holds it.
        owner: String,
    },

    /// I/O error
    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),

    /// HTTP client error
    #[error("HTTP client error: {0}")]
    HttpError(#[from] reqwest::Error),

    /// JSON serialization error
    #[error("JSON error: {0}")]
    JsonError(#[from] serde_json::Error),

    /// Internal error
    #[error("Internal error: {0}")]
    Internal(#[from] anyhow::Error),
}

impl FirecrackerError {
    /// An [`FirecrackerError::InvalidId`] for `id`, escaped and truncated for display.
    pub fn invalid_id(kind: &'static str, id: &str) -> Self {
        const MAX_SHOWN_CHARS: usize = 64;
        let shown: String = id.chars().take(MAX_SHOWN_CHARS).collect();
        let ellipsis = if id.chars().count() > MAX_SHOWN_CHARS {
            "..."
        } else {
            ""
        };
        Self::InvalidId {
            kind,
            id: format!("{shown:?}{ellipsis}"),
        }
    }
}

/// Firecracker Result type
pub type FirecrackerResult<T> = std::result::Result<T, FirecrackerError>;
