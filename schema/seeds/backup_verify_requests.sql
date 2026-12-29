INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('backup_verify_requests', 'Deployment-wide operator backup verify requests')
ON CONFLICT DO NOTHING;
