-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Workflow definitions (SQLite)

CREATE TABLE IF NOT EXISTS workflow_definitions (
    id TEXT NOT NULL,
    version TEXT NOT NULL,
    name TEXT NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT '',
    namespace TEXT NOT NULL DEFAULT '',
    definition_proto BLOB NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    PRIMARY KEY (tenant_id, namespace, id, version)
);
CREATE INDEX IF NOT EXISTS idx_workflow_definitions_name ON workflow_definitions(name);
CREATE INDEX IF NOT EXISTS idx_workflow_definitions_created ON workflow_definitions(created_at DESC);
-- Keyset paging of list_definitions (ORDER BY id, version within a scope) and
-- list_definition_versions (ORDER BY version within one id) is served by the primary key
-- (tenant_id, namespace, id, version): SQLite compares text in byte order, so no further index
-- and no collation are needed. (PostgreSQL needs COLLATE "C" indexes; see its migration.)
