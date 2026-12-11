INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('backfills', 'Deployment-wide durable data backfill lifecycle and progress')
ON CONFLICT DO NOTHING;
