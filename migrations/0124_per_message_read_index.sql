-- Index for "mark unread from here" (docs/buzz-v1-activity.md): it unreads
-- the mentions of one person in one channel that were read on their own
-- since a message's arrival. Only those rows have read_at set, so the index
-- holds few rows and ingest never writes it. Separate from 0123 so a
-- deployment that applies migrations out of band can prebuild it between the
-- two:
--
--   CREATE INDEX CONCURRENTLY idx_event_mentions_read_own
--       ON public.event_mentions (community_id, pubkey_hex, channel_id, received_at DESC)
--       WHERE read_at IS NOT NULL;
--
-- A prebuilt index is skipped; otherwise it is built inline under the budgets
-- below. Either way it is then verified (docs/database.md Rule 6).
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

DO $$
BEGIN
    IF to_regclass('public.idx_event_mentions_read_own') IS NULL THEN
        CREATE INDEX idx_event_mentions_read_own
            ON public.event_mentions (community_id, pubkey_hex, channel_id, received_at DESC)
            WHERE read_at IS NOT NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'idx_event_mentions_read_own'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX idx_event_mentions_read_own ON public.event_mentions USING btree (community_id, pubkey_hex, channel_id, received_at DESC) WHERE (read_at IS NOT NULL)'
    ) THEN
        RAISE EXCEPTION 'idx_event_mentions_read_own invalid or wrong definition';
    END IF;
END $$;
