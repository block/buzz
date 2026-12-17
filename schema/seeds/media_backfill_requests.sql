INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('media_backfill_requests', 'Operator progress for the upload record import')
ON CONFLICT DO NOTHING;
