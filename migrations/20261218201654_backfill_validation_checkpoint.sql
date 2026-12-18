SET LOCAL lock_timeout = '5s';

ALTER TABLE backfills ADD COLUMN IF NOT EXISTS validation_checkpoint JSONB;
