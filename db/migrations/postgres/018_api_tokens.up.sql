-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Long-lived API tokens for programmatic access (PostgreSQL).
-- Plaintext token is never stored; only a SHA-256 hex digest is persisted.
-- token_hash is a non-unique lookup index: the token_id primary key already guarantees uniqueness.

CREATE TABLE IF NOT EXISTS api_tokens (
    token_id     TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    tenant_id    TEXT NOT NULL,
    name         TEXT NOT NULL,
    prefix       TEXT NOT NULL,
    token_hash   TEXT NOT NULL,
    scopes_json  JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- The namespaces the token is restricted to: a JSON array like scopes_json and the user's
    -- allowed_namespaces_json (rejected: a delimited string and a join table, see 016_users).
    namespaces_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    expires_at   TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ,
    revoked_at   TIMESTAMPTZ,
    is_admin     BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE INDEX        IF NOT EXISTS idx_api_tokens_hash   ON api_tokens(token_hash);
CREATE INDEX        IF NOT EXISTS idx_api_tokens_user   ON api_tokens(user_id);
CREATE INDEX        IF NOT EXISTS idx_api_tokens_tenant ON api_tokens(tenant_id);
