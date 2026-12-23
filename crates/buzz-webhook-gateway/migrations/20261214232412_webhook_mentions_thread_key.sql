SET LOCAL lock_timeout = '5s';

ALTER TABLE webhook_gateway_integrations
    ADD COLUMN mentions_expr TEXT CHECK (mentions_expr IS NULL OR length(mentions_expr) BETWEEN 1 AND 4096),
    ADD COLUMN thread_key_expr TEXT CHECK (thread_key_expr IS NULL OR length(thread_key_expr) BETWEEN 1 AND 4096);

ALTER TABLE webhook_gateway_messages
    ADD COLUMN mentions TEXT[],
    ADD COLUMN thread_group_id TEXT;
