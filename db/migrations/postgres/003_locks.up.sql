-- Unified migration: Locks (PostgreSQL)
-- Times are epoch seconds and metadata is text, as in SQLite, so both share one set of statements.
CREATE TABLE IF NOT EXISTS locks (
    tenant_id TEXT NOT NULL DEFAULT 'default',
    namespace TEXT NOT NULL DEFAULT 'default',
    lock_key TEXT NOT NULL,
    holder_id TEXT NOT NULL,
    version TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    lease_duration_secs BIGINT NOT NULL,
    last_heartbeat BIGINT NOT NULL,
    locked BOOLEAN NOT NULL DEFAULT FALSE,
    metadata TEXT,
    PRIMARY KEY (tenant_id, namespace, lock_key)
);
CREATE INDEX IF NOT EXISTS idx_locks_expires_at ON locks(tenant_id, namespace, expires_at) WHERE locked = TRUE;
CREATE INDEX IF NOT EXISTS idx_locks_holder ON locks(tenant_id, namespace, holder_id) WHERE locked = TRUE;
CREATE INDEX IF NOT EXISTS idx_locks_tenant_namespace ON locks(tenant_id, namespace, lock_key) WHERE locked = TRUE;
