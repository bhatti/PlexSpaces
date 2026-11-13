-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Actor events (PostgreSQL)

CREATE TABLE IF NOT EXISTS actor_events (
    tenant_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    sequence BIGINT NOT NULL,
    event_type TEXT NOT NULL,
    event_data BYTEA NOT NULL,
    timestamp TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    caused_by TEXT,
    metadata JSONB,
    PRIMARY KEY (tenant_id, namespace, id),
    CONSTRAINT unique_actor_event_sequence UNIQUE (tenant_id, namespace, actor_id, sequence)
);
