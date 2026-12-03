-- Deployment-wide durable NIP-FI disconnect records.
-- At most one active row exists per (mode, issuer, target_pubkey): active
-- commands merge into it in place, while expired and past-until records stay
-- immutable as historical rows (is_active = false) until pruned.
CREATE TABLE nip_fi_disconnects (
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
CREATE UNIQUE INDEX idx_nip_fi_disconnects_active_target
    ON nip_fi_disconnects (mode, issuer, target_pubkey)
    WHERE is_active;
CREATE INDEX idx_nip_fi_disconnects_active_until
    ON nip_fi_disconnects (mode, issuer, until_secs, until_nanos)
    WHERE is_active;
CREATE INDEX idx_nip_fi_disconnects_target
    ON nip_fi_disconnects (mode, issuer, target_pubkey, id);
CREATE INDEX idx_nip_fi_disconnects_retain_until
    ON nip_fi_disconnects (retain_until_secs, id);
CREATE INDEX idx_nip_fi_disconnects_mode_issuer_retained
    ON nip_fi_disconnects (mode, issuer)
    WHERE NOT is_active;
CREATE INDEX idx_nip_fi_disconnects_sweep_recorded
    ON nip_fi_disconnects (mode, recorded_at_secs, recorded_at_nanos, id);
