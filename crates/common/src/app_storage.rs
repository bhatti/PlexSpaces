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

//! Where deployed WASM applications live on disk.
//!
//! ## Purpose
//! Persisted applications are stored per tenant as
//! `<wasm_apps_directory>/<tenant>/<application_id>/`. Tenant and application id arrive from
//! requests, so every path is built here from validated names and removal re-checks the
//! canonical location, which keeps deploy, undeploy and the startup loader inside the base
//! directory and inside the caller's tenant.

use crate::scope_names::{validate_application_id, validate_namespace_name, ScopeNameError};
use std::path::{Path, PathBuf};

/// Why an application directory cannot be resolved or removed.
#[derive(Debug, thiserror::Error)]
pub enum AppStorageError {
    /// The tenant or application id is not a valid path-safe name.
    #[error("invalid name: {0}")]
    InvalidName(#[from] ScopeNameError),
    /// The directory resolves outside `<base>/<tenant>/<application_id>` (for example through a
    /// symlink); nothing is touched.
    #[error("application directory '{0}' resolves outside the apps directory")]
    OutsideBase(PathBuf),
    /// Filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// `<base>/<tenant>/<application_id>` for validated names.
///
/// The tenant is checked as a namespace-style name (non-empty is required here: the empty
/// tenant is the system scope and owns no directory).
pub fn app_storage_dir(
    base: &Path,
    tenant_id: &str,
    application_id: &str,
) -> Result<PathBuf, AppStorageError> {
    if tenant_id.is_empty() {
        return Err(ScopeNameError::Empty.into());
    }
    validate_namespace_name(tenant_id)?;
    validate_application_id(application_id)?;
    Ok(base.join(tenant_id).join(application_id))
}

/// Removes the application's directory; returns whether one existed.
///
/// The directory must canonicalize to exactly `<canonical base>/<tenant>/<application_id>`: a
/// symlinked tenant or application directory could otherwise point removal at another tenant's
/// files.
pub fn remove_app_storage_dir(
    base: &Path,
    tenant_id: &str,
    application_id: &str,
) -> Result<bool, AppStorageError> {
    let dir = app_storage_dir(base, tenant_id, application_id)?;
    let canonical_dir = match dir.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let expected = base.canonicalize()?.join(tenant_id).join(application_id);
    if canonical_dir != expected {
        return Err(AppStorageError::OutsideBase(dir));
    }
    std::fs::remove_dir_all(&canonical_dir)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn dir_is_base_tenant_application() {
        let base = Path::new("/apps");
        assert_eq!(
            app_storage_dir(base, "acme", "chat").unwrap(),
            Path::new("/apps/acme/chat")
        );
    }

    #[test]
    fn hostile_names_never_build_a_path() {
        let base = Path::new("/apps");
        for (tenant, app, reason) in [
            ("acme", "..", ScopeNameError::DotsOnly),
            ("acme", "../victim/chat", ScopeNameError::InvalidCharacters),
            ("acme", "/etc", ScopeNameError::InvalidCharacters),
            ("..", "chat", ScopeNameError::DotsOnly),
            (".", "chat", ScopeNameError::DotsOnly),
            ("a/b", "chat", ScopeNameError::InvalidCharacters),
            ("", "chat", ScopeNameError::Empty),
            ("acme", "", ScopeNameError::Empty),
        ] {
            let result = app_storage_dir(base, tenant, app);
            assert!(
                matches!(&result, Err(AppStorageError::InvalidName(e)) if *e == reason),
                "{tenant:?}/{app:?} must be rejected as {reason:?}: {result:?}"
            );
        }
    }

    #[test]
    fn removal_deletes_only_the_tenants_own_directory() {
        let base = TempDir::new().unwrap();
        for tenant in ["acme", "other"] {
            let dir = base.path().join(tenant).join("chat");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("app.wasm"), b"x").unwrap();
        }

        assert!(remove_app_storage_dir(base.path(), "acme", "chat").unwrap());
        assert!(!base.path().join("acme/chat").exists());
        assert!(base.path().join("other/chat/app.wasm").exists());
        assert!(!remove_app_storage_dir(base.path(), "acme", "chat").unwrap());
    }

    #[test]
    fn removal_rejects_traversal_names() {
        let base = TempDir::new().unwrap();
        let victim = base.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        assert!(matches!(
            remove_app_storage_dir(base.path(), "acme", "../../victim"),
            Err(AppStorageError::InvalidName(
                ScopeNameError::InvalidCharacters
            ))
        ));
        assert!(victim.exists());
    }

    #[cfg(unix)]
    #[test]
    fn removal_refuses_a_symlinked_application_directory() {
        let base = TempDir::new().unwrap();
        let victim = base.path().join("other").join("chat");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("app.wasm"), b"x").unwrap();
        std::fs::create_dir_all(base.path().join("acme")).unwrap();
        std::os::unix::fs::symlink(&victim, base.path().join("acme").join("chat")).unwrap();

        let err = remove_app_storage_dir(base.path(), "acme", "chat").unwrap_err();
        assert!(matches!(err, AppStorageError::OutsideBase(_)));
        assert!(victim.join("app.wasm").exists());
    }
}
