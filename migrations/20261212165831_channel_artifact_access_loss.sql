SET LOCAL lock_timeout = '5s';

-- NULL means the relay has not recorded a loss for this audience.
ALTER TABLE channels
    ADD COLUMN IF NOT EXISTS artifact_listed_access_lost_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS artifact_open_access_lost_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS artifact_member_access_lost_at TIMESTAMPTZ;

