use crate::rules::{
    desired_state_file_violations, forbidden_schema_objects, migration_data_writes,
    scoped_constraint_violations, scoped_tables, starts_with_bounded_lock_timeout, ConstraintKind,
};
use crate::sql::{create_table_definitions, table_has_not_null_community_id};
use std::path::Path;

/// The repository itself passes, so `cargo nextest --workspace` catches a
/// violation as well as `just migration-lint`.
#[test]
fn repository_passes_migration_lint() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let violations = crate::lint(&repo_root);
    assert!(
        violations.is_empty(),
        "docs/database.md migration rules (run `just migration-lint`):\n{}",
        violations.join("\n")
    );
}

#[test]
fn migration_lint_detects_tables_missing_community_id_by_default() {
    let sql = r#"
        CREATE TABLE communities (id UUID PRIMARY KEY);
        CREATE TABLE widgets (id UUID PRIMARY KEY);
        CREATE TABLE _operator_global_tables (table_name TEXT PRIMARY KEY, reason TEXT NOT NULL);
        INSERT INTO _operator_global_tables (table_name, reason) VALUES
            ('communities', 'tenant registry'),
            ('_operator_global_tables', 'registry');
    "#;

    let definitions = create_table_definitions(sql);
    let scoped = scoped_tables(sql);
    let missing = definitions
        .into_iter()
        .filter(|(table, _)| scoped.contains(table))
        .filter(|(_, definitions)| !table_has_not_null_community_id(definitions))
        .map(|(table, _)| table)
        .collect::<Vec<_>>();

    assert_eq!(missing, vec!["widgets"]);
}

#[test]
fn migration_lint_detects_scoped_key_constraints_not_led_by_community_id() {
    let sql = r#"
        CREATE TABLE widgets (
            community_id UUID NOT NULL,
            id UUID PRIMARY KEY,
            slug TEXT,
            CONSTRAINT widgets_name_unique UNIQUE (slug)
        );
        CREATE UNIQUE INDEX idx_widgets_slug ON widgets (slug);
        ALTER TABLE widgets ADD CONSTRAINT widgets_alter_slug_unique UNIQUE (slug);
        CREATE TABLE _operator_global_tables (table_name TEXT PRIMARY KEY, reason TEXT NOT NULL);
        INSERT INTO _operator_global_tables (table_name, reason) VALUES
            ('_operator_global_tables', 'registry');
    "#;

    let violations = scoped_constraint_violations(sql);

    assert!(violations
        .iter()
        .any(|violation| violation.kind == ConstraintKind::PrimaryKey));
    assert_eq!(
        violations
            .iter()
            .filter(|violation| violation.kind == ConstraintKind::Unique)
            .count(),
        3
    );
}

#[test]
fn migration_lint_accepts_scoped_key_constraints_led_by_community_id() {
    let sql = r#"
        CREATE TABLE widgets (
            community_id UUID NOT NULL,
            id UUID NOT NULL,
            slug TEXT NOT NULL,
            PRIMARY KEY (community_id, id),
            UNIQUE (community_id, slug)
        );
        CREATE UNIQUE INDEX idx_widgets_slug ON widgets (community_id, slug);
        ALTER TABLE widgets ADD CONSTRAINT widgets_alter_slug_unique UNIQUE (community_id, slug);
        CREATE TABLE _operator_global_tables (table_name TEXT PRIMARY KEY, reason TEXT NOT NULL);
        INSERT INTO _operator_global_tables (table_name, reason) VALUES
            ('_operator_global_tables', 'registry');
    "#;

    assert!(scoped_constraint_violations(sql).is_empty());
}

#[test]
fn schema_object_lint_reports_each_construct_with_its_line() {
    let sql = "-- A comment may say REFERENCES or CREATE FUNCTION.\n\
               CREATE TABLE widgets (community_id UUID NOT NULL, parent UUID);\n\
               CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;\n\
               create or replace\n\
               procedure p() LANGUAGE sql AS $$ $$;\n\
               CREATE CONSTRAINT TRIGGER t AFTER INSERT ON widgets FOR EACH ROW EXECUTE FUNCTION f();\n\
               CREATE EVENT TRIGGER e ON ddl_command_start EXECUTE FUNCTION f();\n\
               CREATE RULE r AS ON INSERT TO widgets DO INSTEAD NOTHING;\n\
               ALTER TABLE widgets ADD COLUMN owner UUID REFERENCES widgets (parent);\n\
               ALTER TABLE widgets ADD CONSTRAINT fk FOREIGN KEY (parent) REFERENCES widgets (parent);\n\
               DO $$ BEGIN EXECUTE 'CREATE TRIGGER t2 BEFORE INSERT ON widgets FOR EACH ROW EXECUTE FUNCTION f()'; END $$;\n\
               CREATE OR REPLACE VIEW v AS SELECT 1;\n\
               CREATE INDEX idx_widgets ON widgets (community_id);\n\
               CREATE /* a helper for this migration */ FUNCTION g() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;\n\
               ALTER TABLE widgets ADD CONSTRAINT fk2 FOREIGN /* the parent */ KEY (parent)\n\
               /* a block comment\n\
               over two lines, /* nested */ CREATE FUNCTION h() */ DROP FUNCTION g();\n\
               ALTER TABLE widgets ADD COLUMN section text DEFAULT 'references';\n\
               COMMENT ON TABLE widgets IS 'Never CREATE TRIGGER here; it''s FOREIGN KEY free';\n\
               ALTER TABLE widgets ADD COLUMN \"references\" text;\n\
               DO $body$ BEGIN EXECUTE format('CREATE TRIGGER %I AFTER INSERT ON widgets', 't3'); END $body$;\n\
               DO $$ BEGIN EXECUTE E'CREATE RULE r2 AS ON INSERT TO widgets DO INSTEAD NOTHING'; END $$;\n\
               COMMENT ON COLUMN widgets.owner IS $$Owner's id$$;\n\
               ALTER TABLE widgets ADD COLUMN owner2 UUID REFERENCES widgets (parent);\n\
               DO $outer$ BEGIN EXECUTE $inner$CREATE FUNCTION i() RETURNS int LANGUAGE sql AS 'SELECT 1'$inner$;\n\
               END $outer$;\n\
               SELECT $1 FROM widgets; CREATE RULE r3 AS ON INSERT TO widgets DO INSTEAD NOTHING;\n";
    let found = forbidden_schema_objects(sql);
    let found: Vec<_> = found.iter().map(|(line, c)| (*line, c.as_str())).collect();
    assert_eq!(
        found,
        [
            (3, "CREATE FUNCTION"),
            (4, "CREATE OR REPLACE PROCEDURE"),
            (6, "CREATE CONSTRAINT TRIGGER"),
            (7, "CREATE EVENT TRIGGER"),
            (8, "CREATE RULE"),
            (9, "REFERENCES"),
            (10, "FOREIGN KEY"),
            (10, "REFERENCES"),
            (11, "CREATE TRIGGER"),
            (14, "CREATE FUNCTION"),
            (15, "FOREIGN KEY"),
            (21, "CREATE TRIGGER"),
            (22, "CREATE RULE"),
            (24, "REFERENCES"),
            (25, "CREATE FUNCTION"),
            (27, "CREATE RULE"),
        ]
    );
}

#[test]
fn data_write_lint_reports_each_write_with_its_line() {
    let sql = "-- A comment may say UPDATE widgets SET x = 1 or DELETE FROM widgets.\n\
               UPDATE widgets SET owner = NULL WHERE owner = '';\n\
               update only public.widgets as w\n\
               set owner = NULL;\n\
               DELETE FROM widgets WHERE owner IS NULL;\n\
               INSERT INTO widget_counts (community_id, n) SELECT community_id, count(*) FROM widgets GROUP BY 1;\n\
               INSERT INTO widget_counts WITH c AS (SELECT 1) SELECT * FROM c;\n\
               INSERT INTO _operator_global_tables (table_name, reason) VALUES ('widgets', 'global');\n\
               INSERT INTO replica_heartbeat DEFAULT VALUES;\n\
               INSERT INTO seeds (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET id = EXCLUDED.id;\n\
               MERGE INTO widgets USING other ON true WHEN MATCHED THEN DELETE;\n\
               TRUNCATE widgets;\n\
               CREATE TABLE widget_copy AS SELECT * FROM widgets;\n\
               CREATE UNLOGGED TABLE IF NOT EXISTS public.widget_copy2 AS TABLE widgets;\n\
               CREATE MATERIALIZED VIEW widget_view AS SELECT 1;\n\
               DO $$ BEGIN EXECUTE format('UPDATE %I SET owner = NULL', 'widgets'); END $$;\n\
               GRANT SELECT, UPDATE, DELETE, TRUNCATE ON widgets TO reader;\n\
               GRANT UPDATE (owner) ON widgets TO writer;\n\
               SELECT 1 FROM widgets FOR UPDATE;\n\
               SELECT 1 FROM widgets FOR NO KEY UPDATE;\n\
               ALTER TABLE widgets ALTER COLUMN owner SET DEFAULT '';\n\
               CREATE TABLE widget_log (community_id UUID NOT NULL, note text DEFAULT 'DELETE FROM widgets');\n\
               CREATE OR REPLACE VIEW widget_names AS SELECT 1;\n\
               COMMENT ON TABLE widgets IS 'Never UPDATE widgets SET owner here';\n\
               DO $$ BEGIN IF EXISTS (SELECT 1 FROM widgets) THEN RAISE EXCEPTION 'backfill first'; END IF; END $$;\n\
               INSERT INTO seeds (id) VALUES ((SELECT max(id) FROM widgets));\n\
               SELECT * INTO widget_backup FROM widgets;\n\
               DO $$ DECLARE n int; BEGIN SELECT count(*) INTO n FROM widgets; END $$;\n\
               DO $$ DECLARE populated boolean; BEGIN EXECUTE format('SELECT EXISTS(SELECT 1 FROM %I)', 'widgets') INTO populated; END $$;\n\
               WITH ids AS (SELECT 1) INSERT INTO seeds SELECT * FROM ids;\n";
    let found = migration_data_writes(sql);
    let found: Vec<_> = found.iter().map(|(line, w)| (*line, w.as_str())).collect();
    assert_eq!(
        found,
        [
            (2, "UPDATE"),
            (3, "UPDATE"),
            (5, "DELETE FROM"),
            (6, "INSERT INTO … SELECT"),
            (7, "INSERT INTO … WITH"),
            (10, "UPDATE"),
            (11, "MERGE INTO"),
            (12, "TRUNCATE"),
            (13, "CREATE TABLE … AS"),
            (14, "CREATE TABLE … AS"),
            (15, "CREATE MATERIALIZED VIEW"),
            (16, "UPDATE"),
            (26, "INSERT INTO … VALUES (SELECT …)"),
            (27, "SELECT … INTO"),
            (30, "INSERT INTO … SELECT"),
        ]
    );
}

#[test]
fn desired_state_file_check_rejects_forbidden_directories_and_objects() {
    let cases = [
        ("functions/placeholder.sql", "-- empty", 1),
        ("triggers/placeholder.sql", "", 1),
        (
            "tables/public/widgets.sql",
            "CREATE TABLE widgets (\n  parent uuid REFERENCES widgets (id)\n);",
            1,
        ),
        (
            "seeds/widgets.sql",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;",
            1,
        ),
        (
            "tables/public/widgets.sql",
            "CREATE TABLE widgets (id uuid, section text DEFAULT 'references');",
            0,
        ),
        (
            "types/widget_kind.sql",
            "CREATE TYPE widget_kind AS ENUM ('a');",
            0,
        ),
        (
            "sequences/widget_number.sql",
            "CREATE SEQUENCE widget_number AS BIGINT;",
            0,
        ),
        ("schema.sql", "\\i tables/public/widgets.sql", 0),
    ];
    for (file, text, expected) in cases {
        let violations = desired_state_file_violations(file, text);
        assert_eq!(violations.len(), expected, "{file}: {violations:?}");
    }
    assert_eq!(
        desired_state_file_violations(
            "tables/public/widgets.sql",
            "CREATE TABLE widgets (\n  parent uuid REFERENCES widgets (id)\n);"
        ),
        ["schema/tables/public/widgets.sql:2: REFERENCES"]
    );
}

#[test]
fn lock_timeout_guard_handles_comments_and_rejects_unbounded_values() {
    let cases = [
        ("SET LOCAL lock_timeout = '5s'; SELECT 1;", true),
        ("set local lock_timeout to '500ms';", true),
        ("SET LOCAL lock_timeout = 5000;", true),
        ("SET LOCAL lock_timeout = '1ms';", true),
        ("SET LOCAL lock_timeout = '1000us';", true),
        (
            "/* block header\n /* nested comment */ */\n-- line comment\nSET LOCAL lock_timeout = '5s';\nALTER TABLE t ADD COLUMN x INT;",
            true,
        ),
        ("SET /* inline */ LOCAL lock_timeout = '10s';", true),
        ("SET LOCAL lock_timeout = 0;", false),
        ("SET LOCAL lock_timeout = '0';", false),
        ("SET LOCAL lock_timeout = '0ms';", false),
        ("SET LOCAL lock_timeout = '0s';", false),
        ("SET LOCAL lock_timeout = '1us';", false),
        ("SET LOCAL lock_timeout = '500us';", false),
        ("SET LOCAL lock_timeout = '0.4ms';", false),
        ("SET LOCAL lock_timeout = DEFAULT;", false),
        ("SET LOCAL lock_timeout TO default;", false),
        ("SET LOCAL lock_timeout = '-5s';", false),
        ("SET lock_timeout = '5s';", false),
        (
            "-- no-transaction\nSET LOCAL lock_timeout = '5s';",
            false,
        ),
        ("ALTER TABLE t ADD COLUMN x INT;\nSET LOCAL lock_timeout = '5s';", false),
        ("/* only a comment */", false),
    ];
    for (sql, expected) in cases {
        assert_eq!(
            starts_with_bounded_lock_timeout(sql),
            expected,
            "unexpected result for SQL: {sql:?}"
        );
    }
}
