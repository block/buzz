-- Deployment-wide NIP-FI admin disconnect command jti replay seen-set.
-- Scoped by (mode, issuer, jti) so shadow claims never consume enforce claims.
CREATE TABLE nip_fi_command_replays (
    mode TEXT NOT NULL CHECK (mode IN ('enforce', 'shadow')),
    issuer TEXT NOT NULL CHECK (length(issuer) >= 1 AND length(issuer) <= 2048),
    jti TEXT NOT NULL CHECK (length(jti) >= 1),
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (mode, issuer, jti)
);
CREATE INDEX idx_nip_fi_command_replays_mode_issuer_expires
    ON nip_fi_command_replays (mode, issuer, expires_at);
CREATE INDEX idx_nip_fi_command_replays_expires_at
    ON nip_fi_command_replays (expires_at);
