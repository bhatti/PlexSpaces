-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Object registry (PostgreSQL)

CREATE TABLE IF NOT EXISTS object_registrations (
    tenant_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    object_id TEXT NOT NULL,
    object_type INTEGER NOT NULL,
    object_name TEXT,
    version TEXT,
    node_id TEXT,
    grpc_address TEXT NOT NULL,
    object_category TEXT,
    health_status INTEGER NOT NULL DEFAULT 0,
    last_heartbeat TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    registration_blob BYTEA NOT NULL,
    -- Canonical form of grpc_address (host:port, scheme ignored), written by the repository.
    grpc_address_key TEXT NOT NULL,
    alias TEXT,
    max_heartbeat_failures INTEGER NOT NULL DEFAULT 3,
    heartbeat_failure_count INTEGER NOT NULL DEFAULT 0,
    -- Interval slot of the last idempotent failure record; NULL after a heartbeat or a put.
    failure_slot BIGINT,
    PRIMARY KEY (tenant_id, namespace, object_type, object_id)
);
CREATE INDEX IF NOT EXISTS idx_object_registrations_type ON object_registrations(tenant_id, namespace, object_type);
CREATE INDEX IF NOT EXISTS idx_object_registrations_node ON object_registrations(tenant_id, namespace, node_id) WHERE node_id IS NOT NULL;
-- object_type and address first: system-scope lookups carry no tenant predicate.
CREATE INDEX IF NOT EXISTS idx_object_registrations_address_key ON object_registrations(object_type, grpc_address_key, tenant_id, namespace);
CREATE UNIQUE INDEX IF NOT EXISTS idx_object_registrations_unique_node_registration ON object_registrations(tenant_id, namespace, node_id) WHERE object_type = 7 AND node_id IS NOT NULL AND node_id <> '';
CREATE INDEX IF NOT EXISTS idx_object_registrations_heartbeat ON object_registrations(tenant_id, namespace, last_heartbeat) WHERE last_heartbeat IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_object_registrations_health ON object_registrations(tenant_id, namespace, health_status);
CREATE INDEX IF NOT EXISTS idx_object_registrations_category ON object_registrations(tenant_id, namespace, object_category) WHERE object_category IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_object_registrations_type_health ON object_registrations(tenant_id, namespace, object_type, health_status);
CREATE UNIQUE INDEX IF NOT EXISTS idx_object_registrations_alias ON object_registrations(tenant_id, namespace, alias) WHERE alias IS NOT NULL AND alias != '';
CREATE INDEX IF NOT EXISTS idx_object_registrations_owner_key ON object_registrations(node_id, tenant_id, namespace, object_type, object_id) WHERE node_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_object_registrations_stale ON object_registrations(object_type, health_status, last_heartbeat);
