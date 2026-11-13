-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Workflow executions (PostgreSQL)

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
    last_heartbeat TIMESTAMPTZ,
    -- Poison-execution bound (see WorkflowStorage::claim_stale_execution): takeovers counted since
    -- the last run that outlived its backoff, and the time before which the execution is not
    -- claimed or listed as stale again (NULL: not backed off). Existing databases must be
    -- recreated: this file changed in place.
    resume_attempts INTEGER NOT NULL DEFAULT 0,
    not_before TIMESTAMPTZ,
    metadata_json TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    started_at TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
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
-- Keyset paging of list_executions_by_status: ORDER BY created_at, execution_id COLLATE "C" within
-- a scope and one status / owner / definition. The execution id is ordered and compared with
-- COLLATE "C" (byte order, the order of the DynamoDB backend), so the index must carry that
-- collation to be usable; the equality columns keep the default collation of the query.
-- A multi-status list merges the per-status index scans or sorts the matches of the scope.
-- The DEFAULT ListExecutions (every status, no node or definition filter) has no equality column
-- after (tenant_id, namespace), so it is served by idx_workflow_executions_scope_created, which
-- delivers the scope's rows already in (created_at, execution_id) order and stops at the LIMIT;
-- the status list is then a filter on the rows read.
-- The stale scan orders by a computed expression (floor of the epoch of the heartbeat or the
-- update time); an expression index is not possible here because EXTRACT(EPOCH FROM
-- timestamptz) is STABLE, not IMMUTABLE. What serves it: the partial index
-- idx_workflow_executions_heartbeat has the predicate status IN ('RUNNING', 'PENDING'), but
-- the query's status list is a bound parameter, and the planner cannot prove the predicate for
-- a generic plan (a custom plan, with the values substituted, might; never checked with
-- EXPLAIN), so the index is NOT relied on. The scoped scan uses
-- idx_workflow_executions_scope_status_created (equality on tenant, namespace, status), the
-- cross-tenant scan idx_workflow_executions_status; both read EVERY in-flight row of the scan
-- (PENDING and RUNNING of the scope or of all tenants), evaluate the stale predicate and sort the
-- matches for the page, so the cost of a page grows with the number of in-flight executions, not
-- with the page size. Accepted: the in-flight set is small compared with the history, and the
-- runner pages with small limits only while stale rows remain. Rejected: a column holding the
-- floored last-seen second with its own index (a second timestamp to keep in step with every
-- heartbeat write). Existing databases must be recreated: this file changed in place.
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_created
    ON workflow_executions(tenant_id, namespace, created_at, execution_id COLLATE "C");
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_status_created
    ON workflow_executions(tenant_id, namespace, status, created_at, execution_id COLLATE "C");
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_node_created
    ON workflow_executions(tenant_id, namespace, node_id, created_at, execution_id COLLATE "C");
CREATE INDEX IF NOT EXISTS idx_workflow_executions_scope_definition_created
    ON workflow_executions(tenant_id, namespace, definition_id, created_at, execution_id COLLATE "C");
