-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Actor events (SQLite)

CREATE TABLE IF NOT EXISTS actor_events (
    tenant_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    sequence BIGINT NOT NULL,
    event_type TEXT NOT NULL,
    event_data BLOB NOT NULL,
    timestamp BIGINT NOT NULL,
    caused_by TEXT,
    metadata TEXT,
    PRIMARY KEY (tenant_id, namespace, id),
    UNIQUE(tenant_id, namespace, actor_id, sequence)
);
