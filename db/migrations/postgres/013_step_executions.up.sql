-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Step executions (PostgreSQL)

CREATE TABLE IF NOT EXISTS step_executions (
    step_execution_id TEXT PRIMARY KEY,
    execution_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    status TEXT NOT NULL,
    input_json TEXT,
    output_json TEXT,
    error TEXT,
    attempt INTEGER NOT NULL DEFAULT 1,
    metadata_json TEXT,
    started_at TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    FOREIGN KEY (execution_id) REFERENCES workflow_executions(execution_id)
);
CREATE INDEX IF NOT EXISTS idx_step_executions_execution ON step_executions(execution_id);
CREATE INDEX IF NOT EXISTS idx_step_executions_status ON step_executions(status);
CREATE INDEX IF NOT EXISTS idx_step_executions_started ON step_executions(started_at DESC);
-- Keyset paging of get_step_execution_history: WHERE execution_id = ? ORDER BY
-- step_execution_id COLLATE "C" (byte order, the DynamoDB order). The collation is part of the
-- index or it cannot serve the ORDER BY and the comparison. Existing databases must be
-- recreated: this file changed in place.
CREATE INDEX IF NOT EXISTS idx_step_executions_execution_order
    ON step_executions(execution_id, step_execution_id COLLATE "C");
