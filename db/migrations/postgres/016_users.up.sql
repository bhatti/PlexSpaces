-- SPDX-License-Identifier: AGPL-3.0-or-later
-- OAuth user records (PostgreSQL)

CREATE TABLE IF NOT EXISTS users (
    user_id TEXT PRIMARY KEY,
    email TEXT NOT NULL,
    tenant_id TEXT NOT NULL,
    display_name TEXT NOT NULL DEFAULT '',
    admin BOOLEAN NOT NULL DEFAULT FALSE,
    last_login TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    roles_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    groups_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    avatar_url TEXT NOT NULL DEFAULT '',
    provider TEXT NOT NULL DEFAULT '',
    provider_sub TEXT NOT NULL DEFAULT '',
    -- A JSON array of namespace names, like roles_json and groups_json (the code reads and
    -- writes it as a whole list; a fail-closed empty list when unreadable). Rejected: a
    -- delimited string (a name could contain the delimiter) and a join table (the list is never
    -- queried by namespace, and a user's grant must change as one atomic write).
    allowed_namespaces_json JSONB NOT NULL DEFAULT '[]'::jsonb
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_users_email ON users(tenant_id, email);
CREATE INDEX IF NOT EXISTS idx_users_tenant ON users(tenant_id);
CREATE INDEX IF NOT EXISTS idx_users_provider ON users(provider, provider_sub);
