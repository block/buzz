SET LOCAL lock_timeout = '5s';

-- Allow recording skipped source_message_ids (where a previously imported reply
-- under a tombstoned parent publishes no event) in channel_import_event_map so
-- job-wide duplicate checks and cross-batch parent resolution stay exact.
ALTER TABLE channel_import_event_map
    ALTER COLUMN event_id DROP NOT NULL,
    ALTER COLUMN event_created_at DROP NOT NULL,
    ADD CONSTRAINT chk_channel_import_event_map_event_pair
        CHECK ((event_id IS NULL) = (event_created_at IS NULL)) NOT VALID;
