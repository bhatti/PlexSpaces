-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Journal entries + checkpoints (PostgreSQL)

CREATE TABLE IF NOT EXISTS journal_entries (
    tenant_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    sequence BIGINT NOT NULL,
    timestamp TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    correlation_id TEXT,
    entry_type TEXT NOT NULL,
    entry_data BYTEA NOT NULL,
    PRIMARY KEY (tenant_id, namespace, id),
    CONSTRAINT unique_actor_sequence UNIQUE (tenant_id, namespace, actor_id, sequence)
);

CREATE TABLE IF NOT EXISTS checkpoints (
    tenant_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    sequence BIGINT NOT NULL,
    timestamp TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    state_data BYTEA NOT NULL,
    compression INTEGER NOT NULL DEFAULT 0,
    metadata JSONB,
    state_schema_version INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (tenant_id, namespace, actor_id, sequence)
);
