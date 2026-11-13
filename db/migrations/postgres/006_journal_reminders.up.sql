-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Reminders (PostgreSQL)

CREATE TABLE IF NOT EXISTS reminders (
    tenant_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    reminder_name TEXT NOT NULL,
    interval_seconds BIGINT,
    interval_nanos INTEGER,
    first_fire_time_seconds BIGINT,
    first_fire_time_nanos INTEGER,
    callback_data BYTEA,
    max_occurrences INTEGER NOT NULL DEFAULT 0,
    last_fired_seconds BIGINT,
    last_fired_nanos INTEGER,
    next_fire_time_seconds BIGINT,
    next_fire_time_nanos INTEGER,
    fire_count INTEGER NOT NULL DEFAULT 0,
    delivery_attempts INTEGER NOT NULL DEFAULT 0,
    is_active BOOLEAN NOT NULL DEFAULT TRUE,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY(tenant_id, namespace, actor_id, reminder_name)
);
-- Serves the due scan `(next_fire_time_seconds, next_fire_time_nanos) <= (now)` ordered by fire time;
-- the primary key already serves per-actor lookups.
CREATE INDEX IF NOT EXISTS idx_reminders_next_fire_time ON reminders(next_fire_time_seconds, next_fire_time_nanos) WHERE is_active = TRUE;
