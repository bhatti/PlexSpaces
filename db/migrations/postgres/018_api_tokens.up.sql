-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Long-lived API tokens for programmatic access (PostgreSQL).
-- The token itself is never stored: it is a signed JWT whose jti is token_id, so token_id is
-- the lookup key and no hash column exists.

CREATE TABLE IF NOT EXISTS api_tokens (
    token_id     TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    tenant_id    TEXT NOT NULL,
    name         TEXT NOT NULL,
    prefix       TEXT NOT NULL,
    scopes_json  JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- The namespaces the token is restricted to: a JSON array like scopes_json and the user's
    -- allowed_namespaces_json (rejected: a delimited string and a join table, see 016_users).
    namespaces_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- The roles the token carries (the JWT roles claim), a JSON array; "admin" makes it an admin
    -- token and only an admin minter may grant it.
    roles_json   JSONB NOT NULL DEFAULT '[]'::jsonb,
    expires_at   TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ,
    revoked_at   TIMESTAMPTZ,
    is_admin     BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE INDEX        IF NOT EXISTS idx_api_tokens_user   ON api_tokens(user_id);
CREATE INDEX        IF NOT EXISTS idx_api_tokens_tenant ON api_tokens(tenant_id);
