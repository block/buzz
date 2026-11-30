SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- Older workers poll next_attempt_at. Leave it NULL for caller-selected work
-- so only a worker that implements channel routing and agent signing claims it.
ALTER TABLE webhook_gateway_deliveries ADD COLUMN caller_due_at TIMESTAMPTZ;
ALTER TABLE webhook_gateway_messages
    ADD COLUMN caller_due_at TIMESTAMPTZ,
    ADD COLUMN source_agent TEXT,
    ADD CONSTRAINT webhook_direct_pending CHECK (caller_due_at IS NULL OR state = 'queued') NOT VALID;
