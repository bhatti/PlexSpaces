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

//! A SQLite database file owned by one test.
//!
//! Integration tests that build a node or service locator on the default location share one
//! database file, so parallel tests race on its migrations and locks and leave state behind for
//! later runs. A [`TestDb`] gives each test a private directory that is deleted when the guard
//! drops, including when the test fails.
//!
//! Declare the guard before anything that opens the database so the node is dropped first:
//!
//! ```rust,no_run
//! use plexspaces_test_utils::test_db::TestDb;
//!
//! let db = TestDb::new();
//! let url = db.url(); // pass to `NodeBuilder::with_shared_db_connection_string`
//! ```

use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig};
use plexspaces_proto::storage::v1::SharedDbConfig;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// File name of the database inside the private directory.
const DB_FILE: &str = "plexspaces.db";

/// A private SQLite database file, deleted together with its directory on drop.
#[derive(Debug)]
pub struct TestDb {
    dir: TempDir,
}

impl TestDb {
    /// Creates an empty private directory for one test's database.
    ///
    /// # Panics
    /// If the temporary directory cannot be created.
    pub fn new() -> Self {
        Self {
            dir: tempfile::Builder::new()
                .prefix("plexspaces-test-")
                .tempdir()
                .expect("create a temporary directory for the test database"),
        }
    }

    /// The database file path.
    pub fn path(&self) -> PathBuf {
        self.dir.path().join(DB_FILE)
    }

    /// The private directory (use it as a node's base directory).
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// The `sqlite://` URL of the database file, creating the file when first opened.
    pub fn url(&self) -> String {
        format!("sqlite://{}?mode=rwc", self.path().display())
    }

    /// A release spec whose shared database is this file, for APIs that take a `ReleaseSpec`
    /// (`create_default_service_locator`, `Node::set_release_spec`, `initialize_services`).
    pub fn release_spec(&self) -> ReleaseSpec {
        ReleaseSpec {
            runtime: Some(RuntimeConfig {
                db: Some(SharedDbConfig {
                    connection_string: self.url(),
                    auto_migrate: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

impl Default for TestDb {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_guard_has_its_own_location() {
        let (a, b) = (TestDb::new(), TestDb::new());
        assert_ne!(a.path(), b.path());
        assert!(a.url().starts_with("sqlite://") && a.url().ends_with("?mode=rwc"));
    }

    #[test]
    fn release_spec_points_the_shared_db_at_the_file() {
        let db = TestDb::new();
        let shared = db.release_spec().runtime.unwrap().db.unwrap();
        assert_eq!(shared.connection_string, db.url());
        assert!(shared.auto_migrate);
    }

    #[test]
    fn the_directory_is_removed_on_drop() {
        let db = TestDb::new();
        let dir = db.dir().to_path_buf();
        std::fs::write(db.path(), b"x").unwrap();
        assert!(dir.exists());
        drop(db);
        assert!(!dir.exists());
    }
}
