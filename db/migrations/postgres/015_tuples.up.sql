-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: TupleSpace tuples (PostgreSQL)

CREATE TABLE IF NOT EXISTS tuples (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT '',
    namespace TEXT NOT NULL DEFAULT '',
    tuple_data TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT,
    renewable BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX IF NOT EXISTS idx_expires_at ON tuples(expires_at) WHERE expires_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tuples_scope ON tuples(tenant_id, namespace, created_at);
