INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('backup_verifications', 'Deployment-wide backup verify results')
ON CONFLICT DO NOTHING;
