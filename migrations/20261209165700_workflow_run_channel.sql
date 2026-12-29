-- Workflow runs, approvals and scheduled fires get the channel of their
-- workflow, or the home channel (the all-zero UUID) when the workflow has
-- none. Nullable columns that older relays never write; a later backfill fills
-- old rows. It locks no existing object for long.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE workflow_runs ADD COLUMN channel_id UUID;
ALTER TABLE workflow_approvals ADD COLUMN channel_id UUID;
ALTER TABLE scheduled_workflow_fires ADD COLUMN channel_id UUID;
