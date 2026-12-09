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

/// A copy of the repository's migration and schema inputs in a temporary
/// directory, so a test can plant a violation and run the whole lint on it.
struct Fixture {
    root: std::path::PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root =
            std::env::temp_dir().join(format!("buzz-migration-lint-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "migrations",
            "schema",
            "crates/buzz-push-gateway/migrations",
            "crates/buzz-push-gateway/schema",
            "crates/buzz-webhook-gateway/migrations",
        ] {
            copy_dir(&repo.join(dir), &root.join(dir));
        }
        Self { root }
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.root.join(relative)
    }

    /// The one file in `dir` whose name starts with `prefix`.
    fn file_with_prefix(&self, dir: &str, prefix: &str) -> std::path::PathBuf {
        let mut matches: Vec<_> = std::fs::read_dir(self.path(dir))
            .expect("read fixture directory")
            .map(|entry| entry.expect("fixture entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(prefix))
            })
            .collect();
        assert_eq!(matches.len(), 1, "{dir}/{prefix}*: expected one file");
        matches.remove(0)
    }

    fn write(&self, relative: &str, text: &str) {
        std::fs::write(self.path(relative), text).expect("write fixture file");
    }

    fn prepend(path: &Path, text: &str) {
        let old = std::fs::read_to_string(path).expect("read fixture file");
        std::fs::write(path, format!("{text}{old}")).expect("write fixture file");
    }

    fn append(path: &Path, text: &str) {
        let old = std::fs::read_to_string(path).expect("read fixture file");
        std::fs::write(path, format!("{old}\n{text}\n")).expect("write fixture file");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create fixture directory");
    for entry in std::fs::read_dir(from).expect("read source directory") {
        let path = entry.expect("source entry").path();
        let target = to.join(path.file_name().expect("entry name"));
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            std::fs::copy(&path, &target).expect("copy fixture file");
        }
    }
}

const LOCK: &str = "SET LOCAL lock_timeout = '5s';\n";

/// Each case plants one change in a copy of the repository and runs the whole
/// lint, so it also proves `lint()` dispatches every rule to the right files,
/// on the right side of each exemption cutoff, with the right layout. Each
/// rejected case uses the first enforced version, so raising a cutoff by one
/// fails the test. A rejected case expects exactly one violation that starts
/// with the first string and contains the second.
#[test]
fn lint_reports_planted_violations_and_honors_each_cutoff() {
    type Plant = fn(&Fixture);
    /// `(prefix, fragment)` of the one expected violation, or `None`.
    type Expected = Option<(&'static str, &'static str)>;
    const GATEWAY: &str = "crates/buzz-push-gateway/migrations";
    const WEBHOOK: &str = "crates/buzz-webhook-gateway/migrations";
    const FOREIGN_KEY: &str = "ALTER TABLE push_gateway_delegations ADD COLUMN planted UUID \
         REFERENCES push_gateway_installations (id);";
    let cases: [(&str, Plant, Expected); 22] = [
        ("unchanged", |_| {}, None),
        (
            "function in 0104 is exempt",
            |f| {
                Fixture::append(
                    &f.file_with_prefix("migrations", "0104_"),
                    "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';",
                )
            },
            None,
        ),
        (
            "trigger in 0105",
            |f| {
                Fixture::append(
                    &f.file_with_prefix("migrations", "0105_"),
                    "CREATE TRIGGER t AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION f();",
                )
            },
            Some(("migrations/0105_", ": CREATE TRIGGER")),
        ),
        (
            "data write in 0055 is exempt",
            |f| {
                Fixture::append(
                    &f.file_with_prefix("migrations", "0055_"),
                    "UPDATE communities SET host = host;",
                )
            },
            None,
        ),
        (
            "data write in 0056",
            |f| {
                Fixture::append(
                    &f.file_with_prefix("migrations", "0056_"),
                    "UPDATE communities SET host = host;",
                )
            },
            Some(("migrations/0056_", ": UPDATE")),
        ),
        (
            "missing lock_timeout in 0066 is exempt",
            |f| Fixture::prepend(&f.file_with_prefix("migrations", "0066_"), "SELECT 1;\n"),
            None,
        ),
        (
            "missing lock_timeout in 0067",
            |f| Fixture::prepend(&f.file_with_prefix("migrations", "0067_"), "SELECT 1;\n"),
            Some(("migrations/0067_", ": docs/database.md Rule 6")),
        ),
        (
            "missing lock_timeout in gateway 0006 is exempt",
            |f| Fixture::prepend(&f.file_with_prefix(GATEWAY, "0006_"), "SELECT 1;\n"),
            None,
        ),
        (
            "missing lock_timeout in gateway 0007",
            |f| Fixture::prepend(&f.file_with_prefix(GATEWAY, "0007_"), "SELECT 1;\n"),
            Some((
                "crates/buzz-push-gateway/migrations/0007_",
                ": docs/database.md Rule 6",
            )),
        ),
        (
            "foreign key in gateway 0008 is exempt",
            |f| Fixture::append(&f.file_with_prefix(GATEWAY, "0008_"), FOREIGN_KEY),
            None,
        ),
        (
            "foreign key in gateway 0009",
            |f| Fixture::append(&f.file_with_prefix(GATEWAY, "0009_"), FOREIGN_KEY),
            Some(("crates/buzz-push-gateway/migrations/0009_", ": REFERENCES")),
        ),
        (
            "foreign key in a gateway table file",
            |f| {
                let path = f.path(
                    "crates/buzz-push-gateway/schema/tables/public/push_gateway_delegations.sql",
                );
                let text = std::fs::read_to_string(&path).expect("read table file");
                let planted = text.replacen(
                    "installation_id UUID NOT NULL",
                    "installation_id UUID NOT NULL REFERENCES push_gateway_installations (id)",
                    1,
                );
                assert_ne!(planted, text, "plant the foreign key");
                std::fs::write(&path, planted).expect("write table file");
            },
            Some((
                "crates/buzz-push-gateway/schema/tables/public/push_gateway_delegations.sql:",
                ": REFERENCES",
            )),
        ),
        (
            "community_id in a gateway migration",
            |f| {
                Fixture::append(
                    &f.file_with_prefix(GATEWAY, "0009_"),
                    "ALTER TABLE push_gateway_delegations ADD COLUMN community_id UUID;",
                )
            },
            Some((
                "crates/buzz-push-gateway/migrations/0009_",
                "must not mention community_id",
            )),
        ),
        (
            "community_id in a webhook gateway migration",
            |f| {
                Fixture::append(
                    &f.file_with_prefix(WEBHOOK, "0001_"),
                    "CREATE TABLE planted (community_id UUID);",
                )
            },
            Some((
                "crates/buzz-webhook-gateway/migrations/0001_",
                "must not mention community_id",
            )),
        ),
        (
            "community_id outside a gateway's SQL files is allowed",
            |f| f.write(&format!("{WEBHOOK}/NOTES.md"), "community_id\n"),
            None,
        ),
        (
            "webhook gateway migration without a lock_timeout",
            |f| Fixture::prepend(&f.file_with_prefix(WEBHOOK, "0001_"), "SELECT 1;\n"),
            Some((
                "crates/buzz-webhook-gateway/migrations/0001_",
                ": docs/database.md Rule 6",
            )),
        ),
        (
            "duplicate migration version",
            |f| f.write("migrations/0105_duplicate.sql", LOCK),
            Some(("migrations/0105_", "duplicate migration version 105")),
        ),
        (
            "new sequential migration in gateway is rejected",
            |f| f.write(&format!("{GATEWAY}/0099_gap.sql"), LOCK),
            Some((
                "crates/buzz-push-gateway/migrations/0099_gap.sql",
                "14-digit UTC timestamp prefix",
            )),
        ),
        (
            "CREATE EXTENSION in the relay manifest is allowed",
            |f| {
                Fixture::append(
                    &f.path("schema/schema.sql"),
                    "CREATE EXTENSION IF NOT EXISTS pgcrypto;",
                )
            },
            None,
        ),
        (
            "CREATE EXTENSION in the gateway manifest",
            |f| {
                Fixture::append(
                    &f.path("crates/buzz-push-gateway/schema/schema.sql"),
                    "CREATE EXTENSION IF NOT EXISTS pgcrypto;",
                )
            },
            Some((
                "crates/buzz-push-gateway/schema/schema.sql",
                ": may only hold \\i includes",
            )),
        ),
        (
            "tenant table without community_id",
            |f| {
                Fixture::append(
                    &f.file_with_prefix("migrations", "0105_"),
                    "CREATE TABLE widgets (id UUID);",
                )
            },
            Some((
                "migrations: widgets",
                "every table not listed in _operator_global_tables",
            )),
        ),
        (
            "tenant key not led by community_id",
            |f| {
                Fixture::append(
                    &f.file_with_prefix("migrations", "0105_"),
                    "CREATE TABLE gadgets (community_id UUID NOT NULL, id UUID PRIMARY KEY);",
                )
            },
            Some((
                "migrations: gadgets",
                "PrimaryKey constraint must lead with community_id",
            )),
        ),
    ];
    for (index, (name, plant, expected)) in cases.into_iter().enumerate() {
        let fixture = Fixture::new(&format!("case-{index}"));
        plant(&fixture);
        let violations = crate::lint(&fixture.root);
        match expected {
            None => assert!(
                violations.is_empty(),
                "{name}: expected no violations, got:\n{}",
                violations.join("\n")
            ),
            Some((prefix, fragment)) => assert!(
                violations.len() == 1
                    && violations[0].starts_with(prefix)
                    && violations[0].contains(fragment),
                "{name}: expected one violation starting with {prefix:?} and containing \
                 {fragment:?}, got:\n{}",
                violations.join("\n")
            ),
        }
    }
}

/// A listed schema file that cannot be opened, such as a dangling symlink,
/// fails the lint: a clean checkout could not load it.
#[cfg(unix)]
#[test]
fn layout_reports_a_listed_file_that_cannot_be_read() {
    for (dir, file) in [
        ("schema", "tables/public/api_tokens.sql"),
        (
            "crates/buzz-push-gateway/schema",
            "tables/public/push_gateway_installations.sql",
        ),
    ] {
        let fixture = Fixture::new(&format!("dangling-{}", dir.replace('/', "-")));
        let path = fixture.path(&format!("{dir}/{file}"));
        assert!(path.is_file(), "{dir}/{file} must exist in the repository");
        std::fs::remove_file(&path).expect("remove table file");
        std::os::unix::fs::symlink(fixture.path("does-not-exist.sql"), &path)
            .expect("plant dangling symlink");
        let violations = crate::lint(&fixture.root);
        let expected = format!("{dir}/{file}: cannot read");
        assert!(
            violations.len() == 1 && violations[0].starts_with(&expected),
            "expected one violation starting with {expected:?}, got:\n{}",
            violations.join("\n")
        );
    }
}

#[test]
fn utc_timestamp_and_description_validators_cover_edge_cases() {
    let unix_timestamp_cases = [
        (0_u64, 19700101000000_u64),     // 1970-01-01T00:00:00Z
        (1_767_225_599, 20251231235959), // 2025-12-31T23:59:59Z
        (1_767_225_600, 20260101000000), // 2026-01-01T00:00:00Z
        (1_796_829_295, 20261209151455), // 2026-12-09T15:14:55Z
        (1_798_761_599, 20261231235959), // 2026-12-31T23:59:59Z
        (1_798_761_600, 20270101000000), // 2027-01-01T00:00:00Z
        (1_835_438_400, 20280229120000), // 2028-02-29T12:00:00Z (leap day)
        (1_861_919_999, 20281231235959), // 2028-12-31T23:59:59Z
        (1_861_920_000, 20290101000000), // 2029-01-01T00:00:00Z
        (4_070_908_800, 20990101000000), // 2099-01-01T00:00:00Z
    ];
    for (secs, expected_ts) in unix_timestamp_cases {
        assert_eq!(
            crate::utc_timestamp_from_unix_secs(secs),
            expected_ts,
            "unexpected UTC timestamp for unix timestamp {secs}"
        );
    }

    let max_dec_10 = 20261210151455_u64; // 2026-12-09T15:14:55Z + 1 day
    let max_year_rollover = 20270101120000_u64; // 2026-12-31T12:00:00Z + 1 day
    let max_far = 24001231235959_u64;
    let timestamp_cases = [
        ("20260101000000", max_dec_10, true),
        ("20261208153000", max_dec_10, true),
        ("20261210151455", max_dec_10, true), // exact upper bound (now + 1 day)
        ("20261210151456", max_dec_10, false), // 1 second past upper bound
        ("20261231235959", max_dec_10, false), // future date in same year rejected
        ("20270101000000", max_dec_10, false), // future year rejected
        ("20990101000000", max_dec_10, false), // far-future typo rejected
        ("20270101120000", max_year_rollover, true), // +1 day across Dec 31 -> Jan 1
        ("20270101120001", max_year_rollover, false), // 1 second past year-boundary +1 day
        ("20280229120000", max_far, true),    // 2028 is a leap year
        ("21000229120000", max_far, false),   // 2100 is not a leap year
        ("24000229120000", max_far, true),    // 2400 is a leap year
        ("20260229120000", max_dec_10, false), // 2026 is not a leap year
        ("20260431120000", max_dec_10, false), // April has 30 days
        ("20260001000000", max_dec_10, false), // month 00
        ("20261301000000", max_dec_10, false), // month 13
        ("20261200000000", max_dec_10, false), // day 00
        ("20261208240000", max_dec_10, false), // hour 24
        ("20261208126000", max_dec_10, false), // minute 60
        ("20261208120060", max_dec_10, false), // second 60
        ("20251231235959", max_dec_10, false), // predates 2026 cutover
        ("00000000000125", max_dec_10, false), // zero-padded sequential number
        ("20261208", max_dec_10, false),      // too short
        ("20261208153000123", max_dec_10, false), // too long (milliseconds)
        ("2026-12-08T153", max_dec_10, false), // non-digits
    ];
    for (prefix, max_timestamp, expected) in timestamp_cases {
        assert_eq!(
            crate::is_valid_utc_timestamp(prefix, max_timestamp),
            expected,
            "unexpected result for timestamp prefix {prefix:?} with max_timestamp={max_timestamp}"
        );
    }

    let description_cases = [
        ("add_widgets", true),
        ("v2_sessions", true),
        ("30078_index", true),
        ("a", true),
        ("", false),
        ("_leading", false),
        ("trailing_", false),
        ("double__underscore", false),
        ("UpperCase", false),
        ("kebab-case", false),
        ("has space", false),
        ("reversible.up", false),
        ("12345", false),
    ];
    for (description, expected) in description_cases {
        assert_eq!(
            crate::is_valid_migration_description(description),
            expected,
            "unexpected result for description {description:?}"
        );
    }
}

#[test]
fn lint_enforces_timestamp_naming_scheme_across_all_migration_dirs() {
    type Plant = fn(&Fixture);
    type Expected = Option<(&'static str, &'static str)>;
    const GATEWAY: &str = "crates/buzz-push-gateway/migrations";
    const WEBHOOK: &str = "crates/buzz-webhook-gateway/migrations";

    let cases: [(&str, Plant, Expected); 26] = [
        (
            "valid timestamped relay migration",
            |f| f.write("migrations/20261208153000_add_widget_index.sql", LOCK),
            None,
        ),
        (
            "near-future timestamp within +1 day clock-skew allowance is accepted",
            |f| {
                let near_future =
                    crate::utc_timestamp_from_unix_secs(crate::current_utc_unix_secs() + 3_600);
                f.write(&format!("migrations/{near_future:014}_skew_ok.sql"), LOCK);
            },
            None,
        ),
        (
            "multiple independent timestamped relay migrations",
            |f| {
                f.write("migrations/20261208153000_feature_a.sql", LOCK);
                f.write("migrations/20261208160000_feature_b.sql", LOCK);
            },
            None,
        ),
        (
            "valid timestamped push gateway migration",
            |f| f.write(&format!("{GATEWAY}/20261208153000_gateway_index.sql"), LOCK),
            None,
        ),
        (
            "valid timestamped webhook gateway migration",
            |f| f.write(&format!("{WEBHOOK}/20261208153000_webhook_index.sql"), LOCK),
            None,
        ),
        (
            "new sequential relay migration is rejected",
            |f| f.write("migrations/0127_sequential.sql", LOCK),
            Some((
                "migrations/0127_sequential.sql",
                "use `just new-migration <name>`",
            )),
        ),
        (
            "new sequential push gateway migration is rejected with gateway target hint",
            |f| f.write(&format!("{GATEWAY}/0010_sequential.sql"), LOCK),
            Some((
                "crates/buzz-push-gateway/migrations/0010_sequential.sql",
                "use `just new-migration <name> push-gateway`",
            )),
        ),
        (
            "new sequential webhook gateway migration is rejected with webhook target hint",
            |f| f.write(&format!("{WEBHOOK}/0003_sequential.sql"), LOCK),
            Some((
                "crates/buzz-webhook-gateway/migrations/0003_sequential.sql",
                "use `just new-migration <name> webhook-gateway`",
            )),
        ),
        (
            "future timestamp beyond +1 day allowance is rejected",
            |f| {
                let two_days_ahead = crate::utc_timestamp_from_unix_secs(
                    crate::current_utc_unix_secs() + 2 * 86_400,
                );
                f.write(
                    &format!("migrations/{two_days_ahead:014}_too_far_ahead.sql"),
                    LOCK,
                );
            },
            Some(("migrations/", "current UTC time + 1 day")),
        ),
        (
            "far-future year timestamp is rejected",
            |f| f.write("migrations/20990101000000_future_year.sql", LOCK),
            Some((
                "migrations/20990101000000_future_year.sql",
                "invalid UTC timestamp prefix",
            )),
        ),
        (
            "date-only 8-digit timestamp is rejected",
            |f| f.write("migrations/20261208_short_ts.sql", LOCK),
            Some((
                "migrations/20261208_short_ts.sql",
                "14-digit UTC timestamp prefix",
            )),
        ),
        (
            "zero-padded sequential disguised as 14 digits is rejected",
            |f| f.write("migrations/00000000000127_disguised.sql", LOCK),
            Some((
                "migrations/00000000000127_disguised.sql",
                "invalid UTC timestamp prefix",
            )),
        ),
        (
            "invalid calendar date is rejected",
            |f| f.write("migrations/20260229120000_bad_leap_day.sql", LOCK),
            Some((
                "migrations/20260229120000_bad_leap_day.sql",
                "invalid UTC timestamp prefix",
            )),
        ),
        (
            "missing underscore separator is rejected",
            |f| f.write("migrations/20261208153000.sql", LOCK),
            Some((
                "migrations/20261208153000.sql",
                "must be <YYYYMMDDHHMMSS>_<name>.sql",
            )),
        ),
        (
            "non-digit prefix is rejected",
            |f| f.write("migrations/abc_not_a_timestamp.sql", LOCK),
            Some((
                "migrations/abc_not_a_timestamp.sql",
                "must start with a 14-digit UTC timestamp",
            )),
        ),
        (
            "uppercase description is rejected",
            |f| f.write("migrations/20261208153000_AddWidgets.sql", LOCK),
            Some((
                "migrations/20261208153000_AddWidgets.sql",
                "must be lowercase snake_case",
            )),
        ),
        (
            "reversible .up.sql suffix is rejected",
            |f| f.write("migrations/20261208153000_add_widgets.up.sql", LOCK),
            Some((
                "migrations/20261208153000_add_widgets.up.sql",
                "must be lowercase snake_case",
            )),
        ),
        (
            "duplicate timestamp versions are rejected",
            |f| {
                f.write("migrations/20261208153000_first.sql", LOCK);
                f.write("migrations/20261208153000_second.sql", LOCK);
            },
            Some((
                "migrations/20261208153000_second.sql",
                "duplicate migration version 20261208153000",
            )),
        ),
        (
            "deleting a frozen sequential relay migration is rejected",
            |f| {
                std::fs::remove_file(f.file_with_prefix("migrations", "0005_"))
                    .expect("remove migration");
            },
            Some((
                "migrations: missing frozen sequential migration 0005",
                "1..=126",
            )),
        ),
        (
            "deleting a frozen sequential gateway migration is rejected",
            |f| {
                std::fs::remove_file(f.file_with_prefix(GATEWAY, "0002_"))
                    .expect("remove gateway migration");
            },
            Some((
                "crates/buzz-push-gateway/migrations: missing frozen sequential migration 0002",
                "1..=9",
            )),
        ),
        (
            "unpadded frozen sequential migration is rejected",
            |f| {
                let old = f.file_with_prefix(GATEWAY, "0009_");
                let new = f.path(&format!("{GATEWAY}/9_delivery_request_in_flight.sql"));
                std::fs::rename(old, new).expect("rename migration");
            },
            Some((
                "crates/buzz-push-gateway/migrations/9_delivery_request_in_flight.sql",
                "must use a 4-digit zero-padded prefix",
            )),
        ),
        (
            "timestamped migration without lock_timeout fails Rule 6",
            |f| f.write("migrations/20261208153000_no_timeout.sql", "SELECT 1;\n"),
            Some((
                "migrations/20261208153000_no_timeout.sql",
                "docs/database.md Rule 6",
            )),
        ),
        (
            "timestamped migration with trigger fails Rules 1 and 2",
            |f| {
                f.write(
                    "migrations/20261208153000_bad_trigger.sql",
                    "SET LOCAL lock_timeout = '5s';\nCREATE TRIGGER t AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION f();\n",
                );
            },
            Some((
                "migrations/20261208153000_bad_trigger.sql:2",
                "CREATE TRIGGER",
            )),
        ),
        (
            "timestamped migration with data write fails Rule 3",
            |f| {
                f.write(
                    "migrations/20261208153000_bad_update.sql",
                    "SET LOCAL lock_timeout = '5s';\nUPDATE communities SET host = host;\n",
                );
            },
            Some(("migrations/20261208153000_bad_update.sql:2", "UPDATE")),
        ),
        (
            "timestamped migration adding unscoped table fails tenant rule",
            |f| {
                f.write(
                    "migrations/20261208153000_unscoped.sql",
                    "SET LOCAL lock_timeout = '5s';\nCREATE TABLE widgets (id UUID);\n",
                );
            },
            Some((
                "migrations: widgets",
                "every table not listed in _operator_global_tables",
            )),
        ),
        (
            "timestamped gateway migration mentioning community_id fails gateway tenancy rule",
            |f| {
                f.write(
                    &format!("{WEBHOOK}/20261208153000_tenant_leak.sql"),
                    "SET LOCAL lock_timeout = '5s';\nCREATE TABLE leaked (community_id UUID);\n",
                );
            },
            Some((
                "crates/buzz-webhook-gateway/migrations/20261208153000_tenant_leak.sql:2",
                "must not mention community_id",
            )),
        ),
    ];

    for (index, (name, plant, expected)) in cases.into_iter().enumerate() {
        let fixture = Fixture::new(&format!("ts-case-{index}"));
        plant(&fixture);
        let violations = crate::lint(&fixture.root);
        match expected {
            None => assert!(
                violations.is_empty(),
                "{name}: expected no violations, got:\n{}",
                violations.join("\n")
            ),
            Some((prefix, fragment)) => assert!(
                violations.len() == 1
                    && violations[0].starts_with(prefix)
                    && violations[0].contains(fragment),
                "{name}: expected one violation starting with {prefix:?} and containing \
                 {fragment:?}, got:\n{}",
                violations.join("\n")
            ),
        }
    }
}
