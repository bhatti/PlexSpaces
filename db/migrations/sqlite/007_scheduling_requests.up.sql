-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Scheduling requests (SQLite)

CREATE TABLE IF NOT EXISTS scheduling_requests (
    request_id TEXT NOT NULL,
    status TEXT NOT NULL,
    requirements_proto_b64 TEXT NOT NULL,
    namespace TEXT NOT NULL,
    tenant_id TEXT NOT NULL,
    selected_node_id TEXT,
    actor_id TEXT,
    error_message TEXT,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    scheduled_at INTEGER,
    completed_at INTEGER,
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    metadata_json TEXT,
    -- Claim of the scheduler that works on the request (lapses at claim_expires_at_ms).
    claimed_by TEXT,
    claim_expires_at_ms INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0,
    -- The client chooses request_id, so it is unique per tenant and namespace only.
    PRIMARY KEY (tenant_id, namespace, request_id)
);
CREATE INDEX IF NOT EXISTS idx_scheduling_requests_status ON scheduling_requests(status);
CREATE INDEX IF NOT EXISTS idx_scheduling_requests_created ON scheduling_requests(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_scheduling_requests_node ON scheduling_requests(selected_node_id) WHERE selected_node_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_scheduling_requests_actor ON scheduling_requests(actor_id) WHERE actor_id IS NOT NULL;
-- The scheduler sweep reads the oldest claimable requests of one status first.
CREATE INDEX IF NOT EXISTS idx_scheduling_requests_status_created ON scheduling_requests(status, created_at);
