SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

-- Allow the exact index from an out-of-band build without taking the
-- writer-conflicting lock that even CREATE INDEX IF NOT EXISTS needs.
DO $$
BEGIN
    IF to_regclass('public.scheduled_messages_expiry') IS NULL THEN
        CREATE INDEX scheduled_messages_expiry ON public.scheduled_messages
            ((GREATEST(send_at, ceil(extract(epoch FROM updated_at AT TIME ZONE 'UTC'))::bigint)))
            WHERE status IN ('cancelled', 'sent');
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        WHERE i.indexrelid = 'public.scheduled_messages_expiry'::regclass
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX scheduled_messages_expiry ON public.scheduled_messages USING btree (GREATEST(send_at, (ceil(EXTRACT(epoch FROM (updated_at AT TIME ZONE ''UTC''::text))))::bigint)) WHERE (status = ANY (ARRAY[''cancelled''::text, ''sent''::text]))'
    ) THEN
        RAISE EXCEPTION 'scheduled_messages_expiry invalid or wrong definition; see docs/scheduled-messages.md';
    END IF;
END $$;
