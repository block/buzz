SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';
ALTER TABLE webhook_gateway_messages VALIDATE CONSTRAINT webhook_direct_pending;

-- A large installation can prebuild the two due indexes concurrently. Check
-- the actual definition before accepting a prebuilt index.
DO $$
DECLARE
    queue_name text;
    index_name text;
    expected text;
BEGIN
    FOREACH queue_name IN ARRAY ARRAY['webhook_gateway_deliveries', 'webhook_gateway_messages'] LOOP
        index_name := queue_name || '_routing_due';
        IF to_regclass('public.' || index_name) IS NULL THEN
            EXECUTE format('CREATE INDEX %I ON public.%I (COALESCE(next_attempt_at, caller_due_at)) WHERE state = %L',
                           index_name, queue_name, 'queued');
        END IF;
        expected := format('CREATE INDEX %I ON public.%I USING btree (COALESCE(next_attempt_at, caller_due_at)) WHERE (state = ''queued''::text)',
                           index_name, queue_name);
        IF NOT EXISTS (
            SELECT 1 FROM pg_index
            WHERE indexrelid = to_regclass('public.' || index_name)
              AND indisvalid AND indisready AND indislive
              AND pg_get_indexdef(indexrelid) = expected
        ) THEN
            RAISE EXCEPTION 'invalid index definition for %', index_name;
        END IF;
    END LOOP;
END $$;
