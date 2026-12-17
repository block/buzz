SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

-- A reader's recent wakes, newest first, for the push-wakes read on
-- POST /query. Operators who apply schema out of band can build this index
-- concurrently before applying the migration, which then verifies it.
DO $$
BEGIN
    IF to_regclass('public.push_wake_outbox_author_recent') IS NULL THEN
        CREATE INDEX push_wake_outbox_author_recent ON public.push_wake_outbox
            (community_id, author, expires_at)
            WHERE state IN ('sending', 'delivered');
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index
        WHERE indexrelid = to_regclass('public.push_wake_outbox_author_recent')
          AND indisvalid AND indisready AND indislive
          AND pg_get_indexdef(indexrelid) =
              'CREATE INDEX push_wake_outbox_author_recent ON public.push_wake_outbox USING btree (community_id, author, expires_at) WHERE (state = ANY (ARRAY[''sending''::text, ''delivered''::text]))'
    ) THEN
        RAISE EXCEPTION 'push_wake_outbox_author_recent is invalid or has a different definition';
    END IF;
END $$;
