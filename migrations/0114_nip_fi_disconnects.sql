-- Operator-global NIP-FI command replay seen-set and durable disconnect store.
-- Replaces Redis command replay / deny persistence so disconnect durability
-- lives in one Postgres store while Redis carries cross-pod pub/sub only.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE IF NOT EXISTS nip_fi_command_replays (
    mode TEXT NOT NULL CHECK (mode IN ('enforce', 'shadow')),
    issuer TEXT NOT NULL,
    jti TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (mode, issuer, jti)
);

CREATE INDEX IF NOT EXISTS idx_nip_fi_command_replays_mode_issuer_expires
    ON nip_fi_command_replays (mode, issuer, expires_at);

CREATE INDEX IF NOT EXISTS idx_nip_fi_command_replays_expires_at
    ON nip_fi_command_replays (expires_at);

CREATE TABLE IF NOT EXISTS nip_fi_disconnects (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    mode TEXT NOT NULL CHECK (mode IN ('enforce', 'shadow')),
    issuer TEXT NOT NULL,
    target_pubkey BYTEA NOT NULL CHECK (octet_length(target_pubkey) = 32),
    is_active BOOLEAN NOT NULL,
    revoke_through BIGINT,
    recorded_at_secs BIGINT NOT NULL,
    recorded_at_nanos INTEGER NOT NULL CHECK (recorded_at_nanos >= 0 AND recorded_at_nanos < 1000000000),
    until_secs BIGINT NOT NULL,
    until_nanos INTEGER NOT NULL CHECK (until_nanos >= 0 AND until_nanos < 1000000000),
    retain_until_secs BIGINT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_nip_fi_disconnects_active_target
    ON nip_fi_disconnects (mode, issuer, target_pubkey)
    WHERE is_active;

CREATE INDEX IF NOT EXISTS idx_nip_fi_disconnects_active_until
    ON nip_fi_disconnects (mode, issuer, until_secs, until_nanos)
    WHERE is_active;

CREATE INDEX IF NOT EXISTS idx_nip_fi_disconnects_target
    ON nip_fi_disconnects (mode, issuer, target_pubkey, id);

CREATE INDEX IF NOT EXISTS idx_nip_fi_disconnects_retain_until
    ON nip_fi_disconnects (retain_until_secs, id);

CREATE INDEX IF NOT EXISTS idx_nip_fi_disconnects_mode_issuer_retained
    ON nip_fi_disconnects (mode, issuer)
    WHERE NOT is_active;

CREATE INDEX IF NOT EXISTS idx_nip_fi_disconnects_sweep_recorded
    ON nip_fi_disconnects (mode, recorded_at_secs, recorded_at_nanos, id);

INSERT INTO _operator_global_tables (table_name, reason) VALUES
    ('nip_fi_command_replays', 'deployment-wide NIP-FI admin disconnect command jti replay seen-set scoped by mode and issuer'),
    ('nip_fi_disconnects', 'deployment-wide durable NIP-FI disconnect records scoped by mode and issuer across all communities')
ON CONFLICT (table_name) DO NOTHING;
