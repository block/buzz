# Webhook gateway migrations

Read [the database guide](../../../docs/database.md) before adding a migration.
Keep the gateway's migrations in this directory and its desired schema in
`../schema/`. Add each table definition under `../schema/tables/public/` and
include it from `../schema/schema.sql`.
