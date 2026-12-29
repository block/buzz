INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('backfill_audit', 'Deployment-wide audit of operator backfill controls')
ON CONFLICT DO NOTHING;
