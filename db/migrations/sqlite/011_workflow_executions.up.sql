-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Workflow executions (SQLite)

CREATE TABLE IF NOT EXISTS workflow_executions (
    execution_id TEXT PRIMARY KEY,
    definition_id TEXT NOT NULL,
    definition_version TEXT NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT '',
    namespace TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL,
    current_step_id TEXT,
    input_json TEXT,
    output_json TEXT,
    error TEXT,
    node_id TEXT,
    version INTEGER NOT NULL DEFAULT 1,
    last_heartbeat INTEGER,
    -- Poison-execution bound (see WorkflowStorage::claim_stale_execution): takeovers counted since
    -- the last run that outlived its backoff, and the epoch second before which the execution is
    -- not claimed or listed as stale again (NULL: not backed off).
    resume_attempts INTEGER NOT NULL DEFAULT 0,
    not_before INTEGER,
    metadata_json TEXT,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    started_at INTEGER,
    completed_at INTEGER,
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    FOREIGN KEY (tenant_id, namespace, definition_id, definition_version)
        REFERENCES workflow_definitions(tenant_id, namespace, id, version)
);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_status ON workflow_executions(status);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_definition ON workflow_executions(definition_id);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_node ON workflow_executions(node_id);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_created ON workflow_executions(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_heartbeat ON workflow_executions(status, last_heartbeat) WHERE status IN ('RUNNING', 'PENDING');
CREATE INDEX IF NOT EXISTS idx_workflow_executions_version ON workflow_executions(execution_id, version);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_tenant ON workflow_executions(tenant_id, namespace);
-- Keyset paging of list_executions_by_status: ORDER BY created_at, execution_id within a scope
-- and one status / owner / definition. SQLite compares text in byte order (BINARY), so no
-- collation is needed. The DEFAULT ListExecutions (every status, no filter) has no equality
-- column after (tenant_id, namespace): idx_workflow_executions_scope_created delivers the
-- scope's rows already in (created_at, execution_id) order and stops at the LIMIT.
-- The stale scan orders by a computed expression, so its order is a sort of the matches. The
-- partial index idx_workflow_executions_heartbeat is NOT relied on for it: the query's status
-- list is bound parameters and SQLite only uses a partial index whose WHERE it can match
-- against the query's terms (never checked with EXPLAIN here). What serves it: the scoped scan
-- idx_workflow_executions_scope_status_created, the cross-tenant scan
-- idx_workflow_executions_status; both read EVERY in-flight row of the scan, evaluate the stale
-- predicate and sort the matches, so the cost of a page grows with the number of in-flight
-- executions, not with the page size (accepted: that set is small next to the history).
-- Existing databases must be recreated: this file changed in place.
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_created
    ON workflow_executions(tenant_id, namespace, created_at, execution_id);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_status_created
    ON workflow_executions(tenant_id, namespace, status, created_at, execution_id);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_node_created
    ON workflow_executions(tenant_id, namespace, node_id, created_at, execution_id);
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_definition_created
    ON workflow_executions(tenant_id, namespace, definition_id, created_at, execution_id);
