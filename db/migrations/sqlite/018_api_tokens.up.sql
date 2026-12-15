-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Long-lived API tokens for programmatic access (SQLite).
-- The token itself is never stored: it is a signed JWT whose jti is token_id, so token_id is
-- the lookup key and no hash column exists.

CREATE TABLE IF NOT EXISTS api_tokens (
    token_id     TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    tenant_id    TEXT NOT NULL,
    name         TEXT NOT NULL,
    prefix       TEXT NOT NULL,
    scopes_json  TEXT NOT NULL DEFAULT '[]',
    -- The namespaces the token is restricted to: a JSON array like scopes_json and the user's
    -- allowed_namespaces_json (rejected: a delimited string and a join table, see 016_users).
    namespaces_json TEXT NOT NULL DEFAULT '[]',
    -- The roles the token carries (the JWT roles claim), a JSON array; "admin" makes it an admin
    -- token and only an admin minter may grant it.
    roles_json   TEXT NOT NULL DEFAULT '[]',
    expires_at   INTEGER,
    created_at   INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    last_used_at INTEGER,
    revoked_at   INTEGER,
    is_admin     INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX        IF NOT EXISTS idx_api_tokens_user   ON api_tokens(user_id);
CREATE INDEX        IF NOT EXISTS idx_api_tokens_tenant ON api_tokens(tenant_id);
