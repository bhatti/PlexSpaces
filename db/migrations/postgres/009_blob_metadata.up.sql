-- Unified migration: Blob metadata (PostgreSQL)
-- Timestamps are epoch milliseconds, as in SQLite, so both share one set of statements.
CREATE TABLE IF NOT EXISTS blob_metadata (
    blob_id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    namespace TEXT NOT NULL,
    name TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    content_type TEXT,
    content_length BIGINT NOT NULL,
    etag TEXT,
    blob_group TEXT,
    kind TEXT,
    metadata_json TEXT,
    tags_json TEXT,
    expires_at BIGINT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_blob_metadata_tenant_namespace ON blob_metadata(tenant_id, namespace);
CREATE INDEX IF NOT EXISTS idx_blob_metadata_sha256 ON blob_metadata(tenant_id, namespace, sha256);
CREATE INDEX IF NOT EXISTS idx_blob_metadata_expires_at ON blob_metadata(expires_at) WHERE expires_at IS NOT NULL;
-- A blob name is unique within its (tenant, namespace) scope; uploading an existing name replaces it.
CREATE UNIQUE INDEX IF NOT EXISTS idx_blob_metadata_scope_name ON blob_metadata(tenant_id, namespace, name);
