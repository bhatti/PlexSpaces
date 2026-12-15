-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Unified migration: Channel messages with visibility-timeout claims (PostgreSQL)
--
-- Primary key (tenant_id, namespace, channel_name, id) scopes ids to their channel.
--
--   visible_at  epoch milliseconds from which the message can be claimed. A claim sets it to
--               claim time + visibility timeout; the message is visible again when it passes.
--   claim_token non-empty while a consumer holds the message (unique per claim).
--   message     the whole proto `Message` (payload, headers, routing fields), so a queued message
--               comes back exactly as it was sent. `idempotency_key` repeats its key for the index.
--   ack deletes the row, so there is no `acked` flag; `dead_lettered` rows stay for inspection.

CREATE TABLE IF NOT EXISTS channel_messages (
    tenant_id           TEXT        NOT NULL,
    namespace           TEXT        NOT NULL,
    channel_name        TEXT        NOT NULL,
    id                  TEXT        NOT NULL,
    message             BYTEA       NOT NULL,
    idempotency_key     TEXT        NOT NULL DEFAULT '',
    dead_lettered       BOOLEAN     NOT NULL DEFAULT FALSE,
    delivery_count      INTEGER     NOT NULL DEFAULT 0,
    visible_at          BIGINT      NOT NULL DEFAULT 0,
    claim_token         TEXT        NOT NULL DEFAULT '',
    created_at          TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, namespace, channel_name, id)
);

-- Claim path: walk a channel in send order, skipping messages that are still invisible.
CREATE INDEX IF NOT EXISTS idx_channel_visible
    ON channel_messages(tenant_id, namespace, channel_name, created_at)
    WHERE dead_lettered = FALSE;

-- Expiry sweep: claims whose visibility timeout has passed.
CREATE INDEX IF NOT EXISTS idx_channel_claimed
    ON channel_messages(tenant_id, namespace, channel_name, visible_at)
    WHERE dead_lettered = FALSE AND claim_token <> '';

-- Pending-work sweep and expedite: what is deliverable now. Leads with visible_at so a scan
-- covers only rows due at or before the sweep time (deferred and leased rows sit beyond it).
CREATE INDEX IF NOT EXISTS idx_channel_due
    ON channel_messages(visible_at, channel_name, tenant_id, namespace)
    WHERE dead_lettered = FALSE;

-- Idempotency OVERWRITE: find the queued message with a key in O(log n).
CREATE INDEX IF NOT EXISTS idx_channel_idempotency
    ON channel_messages(tenant_id, namespace, channel_name, idempotency_key)
    WHERE idempotency_key <> '' AND dead_lettered = FALSE;

-- Dead-letter inspection.
CREATE INDEX IF NOT EXISTS idx_channel_dlq
    ON channel_messages(tenant_id, namespace, channel_name)
    WHERE dead_lettered = TRUE;
