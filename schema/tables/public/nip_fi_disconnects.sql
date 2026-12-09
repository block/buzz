-- Deployment-wide durable NIP-FI disconnect records.
-- At most one active row exists per (mode, issuer, target_pubkey): active
-- commands merge into it in place, while expired records stay immutable as
-- historical rows (is_active = false) until pruned.
CREATE TABLE nip_fi_disconnects (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    mode TEXT NOT NULL CHECK (mode IN ('enforce', 'shadow')),
    issuer TEXT NOT NULL CHECK (length(issuer) >= 1 AND length(issuer) <= 2048),
    target_pubkey BYTEA NOT NULL CHECK (octet_length(target_pubkey) = 32),
    is_active BOOLEAN NOT NULL,
    revoke_through BIGINT CHECK (revoke_through IS NULL OR (revoke_through >= -8334601228800 AND revoke_through <= 8210266876799)),
    recorded_at_secs BIGINT NOT NULL CHECK (recorded_at_secs >= 0 AND recorded_at_secs <= 8210266876799),
    recorded_at_nanos INTEGER NOT NULL CHECK (recorded_at_nanos >= 0 AND recorded_at_nanos < 1000000000),
    until_secs BIGINT NOT NULL CHECK (until_secs >= -8334601228800 AND until_secs <= 8210266876799),
    until_nanos INTEGER NOT NULL CHECK (until_nanos >= 0 AND until_nanos < 1000000000),
    retain_until_secs BIGINT NOT NULL CHECK (retain_until_secs >= 0 AND retain_until_secs <= 8210266876799)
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
    ON nip_fi_disconnects (mode, issuer, retain_until_secs)
    WHERE NOT is_active;
CREATE INDEX idx_nip_fi_disconnects_sweep_recorded
    ON nip_fi_disconnects (mode, recorded_at_secs, recorded_at_nanos, id);
