-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Workflow definitions (PostgreSQL)

CREATE TABLE IF NOT EXISTS workflow_definitions (
    id TEXT NOT NULL,
    version TEXT NOT NULL,
    name TEXT NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT '',
    namespace TEXT NOT NULL DEFAULT '',
    definition_proto BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (tenant_id, namespace, id, version)
);
CREATE INDEX IF NOT EXISTS idx_workflow_definitions_name ON workflow_definitions(name);
CREATE INDEX IF NOT EXISTS idx_workflow_definitions_created ON workflow_definitions(created_at DESC);
-- Keyset paging: list_definitions orders by (id, version) COLLATE "C" within a scope, and
-- list_definition_versions by version COLLATE "C" within one id (equality on the id uses the
-- default collation, so that index keeps the id column plain). The primary key has the default
-- collation and cannot serve either. Existing databases must be recreated: this file changed
-- in place.
CREATE INDEX IF NOT EXISTS idx_workflow_definitions_scope_order
    ON workflow_definitions(tenant_id, namespace, id COLLATE "C", version COLLATE "C");
CREATE INDEX IF NOT EXISTS idx_workflow_definitions_versions
    ON workflow_definitions(tenant_id, namespace, id, version COLLATE "C");
