SET LOCAL lock_timeout = '5s';

-- Validate the pair-nullability check constraint added NOT VALID in
-- 20261218232000_channel_import_skipped_map.sql under a lighter ShareUpdateExclusiveLock.
ALTER TABLE channel_import_event_map
    VALIDATE CONSTRAINT chk_channel_import_event_map_event_pair;
