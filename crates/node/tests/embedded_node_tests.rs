// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! An application embeds nodes next to its own database: its own file, its own migrations.
//! One process, so these tests share the global `metrics` recorder like an application would.

use plexspaces_node::{run_migrations, NodeBuilder, NodeError};

fn sqlite_url(dir: &tempfile::TempDir, name: &str) -> String {
    format!("sqlite://{}?mode=rwc", dir.path().join(name).display())
}

#[tokio::test]
async fn two_embedded_nodes_with_their_own_databases_live_in_one_process() {
    let dir = tempfile::tempdir().unwrap();
    let mut nodes = Vec::new();
    for name in ["first", "second"] {
        nodes.push(
            NodeBuilder::new(name)
                .with_embedded_db(sqlite_url(&dir, &format!("{name}.db")))
                .try_build()
                .await
                .expect("an embedded node builds"),
        );
    }
    assert_eq!(nodes.len(), 2);
    assert!(dir.path().join("first.db").exists() && dir.path().join("second.db").exists());
}

#[tokio::test]
async fn a_node_builds_on_a_database_the_application_migrated_itself() {
    let dir = tempfile::tempdir().unwrap();
    let url = sqlite_url(&dir, "migrated.db");
    run_migrations(&url).await.expect("the application migrates");

    NodeBuilder::new("migrated")
        .with_embedded_db(url)
        .without_auto_migrate()
        .try_build()
        .await
        .expect("the node uses the migrated database");
}

#[tokio::test]
async fn a_schema_on_a_sqlite_database_fails_the_build_with_a_typed_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = NodeBuilder::new("schema-on-sqlite")
        .with_embedded_db(sqlite_url(&dir, "s.db"))
        .with_embedded_db_schema("plexspaces")
        .try_build()
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(err, NodeError::ServiceInit(_)), "{err:?}");
}
