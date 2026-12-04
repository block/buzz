//! Checks one SQL text: every tenant table it reads or writes must be
//! filtered on `community_id`.
//!
//! A table reference is *anchored* when a top-level `AND` term of its query
//! block (the `WHERE` clause or a join's `ON` clause) does one of these:
//!
//! - compares its `community_id` with a parameter, a literal, a function
//!   or a subquery (`=`, `IS NOT DISTINCT FROM`, `IN (…)`, `= ANY(…)`, or a
//!   tuple that contains the column);
//! - compares its `community_id` with a column of an enclosing query (a
//!   correlated subquery; the enclosing block is checked on its own);
//! - joins its `community_id` to the `community_id` of an anchored table, a
//!   CTE or a derived table (CTE and derived bodies are checked on their own).
//!
//! An `INSERT` into a tenant table must name the `community_id` column.
//! Terms under `OR` or `NOT` do not anchor anything.
//!
//! Before parsing, [`normalize`] rewrites a few Postgres forms the parser
//! does not accept. None of the rewrites changes which tables a statement
//! touches or how it filters them.

use std::collections::HashSet;
use std::ops::ControlFlow;

use regex::Regex;
use sqlparser::ast::{
    BinaryOperator, Delete, Expr, FromTable, Insert, Join, JoinConstraint, JoinOperator, Query,
    Select, SetExpr, Statement, TableFactor, TableObject, TableWithJoins, UpdateTableFromKind,
    Visit, Visitor,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

/// The column every tenant statement filters on.
pub const KEY: &str = "community_id";

/// The result of checking one SQL text.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every tenant table is filtered on its key.
    Filtered,
    /// These tenant tables are not filtered on their key.
    Unfiltered(Vec<String>),
    /// The text did not parse, so the lint cannot check it.
    Unparsed(String),
}

/// Checks `sql` against the set of tenant table names.
pub fn check(sql: &str, tenant: &HashSet<String>) -> Verdict {
    let sql = normalize(sql);
    let statements = match Parser::parse_sql(&PostgreSqlDialect {}, &sql) {
        Ok(statements) => statements,
        Err(error) => return Verdict::Unparsed(error.to_string()),
    };
    let mut checker = Checker {
        tenant,
        ctes: Vec::new(),
        missing: Vec::new(),
    };
    for statement in &statements {
        let _ = statement.visit(&mut checker);
    }
    if checker.missing.is_empty() {
        Verdict::Filtered
    } else {
        Verdict::Unfiltered(checker.missing)
    }
}

/// Rewrites Postgres forms the parser rejects into forms it accepts:
///
/// - `FOR NO KEY UPDATE` and `FOR KEY SHARE` become `FOR UPDATE` and
///   `FOR SHARE`;
/// - a locking clause written before `LIMIT` moves after it;
/// - an `ON CONFLICT` target (columns, expressions and an index `WHERE`)
///   is dropped, so `ON CONFLICT (…) WHERE … DO` becomes `ON CONFLICT DO`.
pub fn normalize(sql: &str) -> String {
    static RULES: std::sync::OnceLock<[(Regex, &str); 3]> = std::sync::OnceLock::new();
    let rules = RULES.get_or_init(|| {
        let rule = |pattern: &str, replacement| (Regex::new(pattern).expect("valid rule"), replacement);
        [
            rule(r"\bFOR\s+NO\s+KEY\s+UPDATE\b", "FOR UPDATE"),
            rule(r"\bFOR\s+KEY\s+SHARE\b", "FOR SHARE"),
            rule(
                r"(?P<lock>\bFOR\s+(?:UPDATE|SHARE)(?:\s+OF\s+\w+(?:\s*,\s*\w+)*)?(?:\s+SKIP\s+LOCKED|\s+NOWAIT)?)\s+(?P<limit>LIMIT\s+(?:\$\d+|\d+))",
                "$limit $lock",
            ),
        ]
    });
    let mut sql = sql.to_owned();
    for (pattern, replacement) in rules {
        sql = pattern.replace_all(&sql, *replacement).into_owned();
    }
    drop_conflict_targets(&sql)
}

/// Drops everything between `ON CONFLICT` and its `DO` at the same
/// parenthesis depth.
fn drop_conflict_targets(sql: &str) -> String {
    const MARK: &str = "ON CONFLICT";
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(start) = rest.find(MARK) {
        let after = start + MARK.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let mut depth = 0i32;
        let mut end = None;
        for (index, ch) in tail.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            if depth == 0 && is_word_at(tail, index, "DO") {
                end = Some(index);
                break;
            }
            if depth < 0 {
                break;
            }
        }
        match end {
            Some(end) => {
                out.push(' ');
                rest = &tail[end..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

fn is_word_at(text: &str, index: usize, word: &str) -> bool {
    let boundary = |ch: Option<char>| ch.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
    text[index..].starts_with(word)
        && boundary(text[..index].chars().next_back())
        && boundary(text[index + word.len()..].chars().next())
}

struct Checker<'a> {
    tenant: &'a HashSet<String>,
    /// CTE names in scope, one entry per enclosing query.
    ctes: Vec<Vec<String>>,
    missing: Vec<String>,
}

impl Visitor for Checker<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let names = query
            .with
            .iter()
            .flat_map(|with| &with.cte_tables)
            .map(|cte| cte.alias.name.value.to_lowercase())
            .collect();
        self.ctes.push(names);
        self.set_expr(&query.body);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
        self.ctes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        match statement {
            Statement::Insert(insert) => self.insert(insert),
            Statement::Update {
                table,
                from,
                selection,
                ..
            } => {
                let mut frame = Frame::new(self.tenant, self.cte_names());
                frame.add_table_with_joins(table);
                if let Some(from) = from {
                    let from = match from {
                        UpdateTableFromKind::BeforeSet(from)
                        | UpdateTableFromKind::AfterSet(from) => from,
                    };
                    for table in from {
                        frame.add_table_with_joins(table);
                    }
                }
                frame.add_condition(selection.as_ref());
                self.missing.extend(frame.unanchored());
            }
            Statement::Delete(delete) => self.delete(delete),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

impl Checker<'_> {
    fn cte_names(&self) -> HashSet<String> {
        self.ctes.iter().flatten().cloned().collect()
    }

    fn set_expr(&mut self, body: &SetExpr) {
        match body {
            SetExpr::Select(select) => self.select(select),
            SetExpr::SetOperation { left, right, .. } => {
                self.set_expr(left);
                self.set_expr(right);
            }
            // Nested queries and DML bodies are visited on their own.
            _ => {}
        }
    }

    fn select(&mut self, select: &Select) {
        let mut frame = Frame::new(self.tenant, self.cte_names());
        for table in &select.from {
            frame.add_table_with_joins(table);
        }
        frame.add_condition(select.selection.as_ref());
        self.missing.extend(frame.unanchored());
    }

    fn delete(&mut self, delete: &Delete) {
        let mut frame = Frame::new(self.tenant, self.cte_names());
        let from = match &delete.from {
            FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from) => from,
        };
        for table in from {
            frame.add_table_with_joins(table);
        }
        for table in delete.using.iter().flatten() {
            frame.add_table_with_joins(table);
        }
        frame.add_condition(delete.selection.as_ref());
        self.missing.extend(frame.unanchored());
    }

    fn insert(&mut self, insert: &Insert) {
        let TableObject::TableName(name) = &insert.table else {
            return;
        };
        let table = last_name(&name.to_string());
        if !self.tenant.contains(&table) {
            return;
        }
        // No column list means every column, in table order.
        let names_key = insert.columns.is_empty()
            || insert
                .columns
                .iter()
                .any(|column| column.value.eq_ignore_ascii_case(KEY));
        if !names_key {
            self.missing
                .push(format!("{table} (INSERT does not write {KEY})"));
        }
    }
}

/// One query block: its table references and its top-level `AND` terms.
struct Frame<'a> {
    tenant: &'a HashSet<String>,
    ctes: HashSet<String>,
    relations: Vec<Relation>,
    terms: Vec<Expr>,
    /// Pairs of relations joined with `USING (community_id)` or `NATURAL`.
    links: Vec<(usize, usize)>,
}

struct Relation {
    /// The alias, or the table name when there is no alias.
    binding: String,
    /// The tenant table name, or `None` for any other relation.
    tenant_table: Option<String>,
    /// A CTE, derived table or table function rather than a base table.
    /// Its body is checked where the visitor reaches it, so its rows count
    /// as anchored. A base table outside the tenant set does not, so a join
    /// through it cannot hide a missing filter.
    derived: bool,
}

impl<'a> Frame<'a> {
    fn new(tenant: &'a HashSet<String>, ctes: HashSet<String>) -> Self {
        Self {
            tenant,
            ctes,
            relations: Vec::new(),
            terms: Vec::new(),
            links: Vec::new(),
        }
    }

    fn add_table_with_joins(&mut self, table: &TableWithJoins) {
        self.add_factor(&table.relation);
        for join in &table.joins {
            self.add_join(join);
        }
    }

    fn add_join(&mut self, join: &Join) {
        let before = self.relations.len();
        self.add_factor(&join.relation);
        let after = self.relations.len();
        match join_constraint(&join.join_operator) {
            Some(JoinConstraint::On(condition)) => self.add_condition(Some(condition)),
            Some(JoinConstraint::Using(columns))
                if columns
                    .iter()
                    .any(|column| last_name(&column.to_string()) == KEY) =>
            {
                self.link_all(before, after);
            }
            Some(JoinConstraint::Natural) => self.link_all(before, after),
            _ => {}
        }
    }

    fn link_all(&mut self, before: usize, after: usize) {
        for joined in before..after {
            for earlier in 0..before {
                self.links.push((earlier, joined));
            }
        }
    }

    fn add_factor(&mut self, factor: &TableFactor) {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let table = last_name(&name.to_string());
                let binding = alias
                    .as_ref()
                    .map(|alias| alias.name.value.to_lowercase())
                    .unwrap_or_else(|| table.clone());
                let tenant_table = self.tenant.contains(&table).then_some(table.clone());
                let derived = self.ctes.contains(&table);
                self.relations.push(Relation {
                    binding,
                    tenant_table: if derived { None } else { tenant_table },
                    derived,
                });
            }
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => self.add_table_with_joins(table_with_joins),
            other => {
                // Derived tables, table functions and the like. Their own
                // bodies are checked where they are visited.
                let binding = factor_alias(other).unwrap_or_default();
                self.relations.push(Relation {
                    binding,
                    tenant_table: None,
                    derived: true,
                });
            }
        }
    }

    fn add_condition(&mut self, condition: Option<&Expr>) {
        if let Some(condition) = condition {
            collect_terms(condition, &mut self.terms);
        }
    }

    /// Returns the tenant tables no term anchors.
    fn unanchored(&self) -> Vec<String> {
        let count = self.relations.len();
        let mut anchored: Vec<bool> = self
            .relations
            .iter()
            .map(|relation| relation.derived)
            .collect();
        let mut edges = self.links.clone();
        for term in &self.terms {
            self.classify(term, &mut anchored, &mut edges);
        }
        // Spread anchors along key-to-key joins until nothing changes.
        let mut changed = true;
        while changed {
            changed = false;
            for &(left, right) in &edges {
                if left < count && right < count && anchored[left] != anchored[right] {
                    anchored[left] = true;
                    anchored[right] = true;
                    changed = true;
                }
            }
        }
        self.relations
            .iter()
            .zip(anchored)
            .filter_map(
                |(relation, anchored)| match (&relation.tenant_table, anchored) {
                    (Some(table), false) if *table == relation.binding => Some(table.clone()),
                    (Some(table), false) => Some(format!("{table} AS {}", relation.binding)),
                    _ => None,
                },
            )
            .collect()
    }

    fn classify(&self, term: &Expr, anchored: &mut [bool], edges: &mut Vec<(usize, usize)>) {
        match term {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            }
            | Expr::IsNotDistinctFrom(left, right) => {
                self.classify_equal(left, right, anchored, edges);
                self.classify_equal(right, left, anchored, edges);
            }
            Expr::InList {
                expr,
                negated: false,
                ..
            }
            | Expr::InSubquery {
                expr,
                negated: false,
                ..
            }
            | Expr::AnyOp {
                left: expr,
                compare_op: BinaryOperator::Eq,
                ..
            } => self.anchor_keys_in(expr, anchored),
            Expr::Nested(inner) => self.classify(inner, anchored, edges),
            _ => {}
        }
    }

    /// Handles `key = other`, one side at a time.
    fn classify_equal(
        &self,
        key: &Expr,
        other: &Expr,
        anchored: &mut [bool],
        edges: &mut Vec<(usize, usize)>,
    ) {
        if let (Expr::Tuple(keys), Expr::Tuple(others)) = (strip(key), strip(other)) {
            for (key, other) in keys.iter().zip(others) {
                self.classify_equal(key, other, anchored, edges);
            }
            return;
        }
        let Some(qualifier) = key_column(key) else {
            return;
        };
        let targets = self.resolve(qualifier.as_deref());
        match column(other) {
            // A column of a relation in this block: a join, or a plain
            // column that does not fix the key.
            Some(other_qualifier) if self.in_frame(other_qualifier.as_deref()) => {
                if key_column(other).is_some() {
                    for source in self.resolve(other_qualifier.as_deref()) {
                        for &target in &targets {
                            edges.push((source, target));
                        }
                    }
                }
            }
            // A column of an enclosing query: a correlated subquery.
            Some(_) => anchor(&targets, anchored),
            // A parameter, literal, function call or subquery.
            None => anchor(&targets, anchored),
        }
    }

    fn anchor_keys_in(&self, expr: &Expr, anchored: &mut [bool]) {
        match strip(expr) {
            Expr::Tuple(items) => {
                for item in items {
                    self.anchor_keys_in(item, anchored);
                }
            }
            expr => {
                if let Some(qualifier) = key_column(expr) {
                    anchor(&self.resolve(qualifier.as_deref()), anchored);
                }
            }
        }
    }

    /// Relations a column with this qualifier can name. An unqualified
    /// column names the only tenant table, or every tenant table when the
    /// block has several (the database rejects a truly ambiguous name).
    fn resolve(&self, qualifier: Option<&str>) -> Vec<usize> {
        match qualifier {
            Some(qualifier) => self
                .relations
                .iter()
                .enumerate()
                .filter(|(_, relation)| relation.binding == qualifier)
                .map(|(index, _)| index)
                .collect(),
            None => {
                let tenant: Vec<usize> = self
                    .relations
                    .iter()
                    .enumerate()
                    .filter(|(_, relation)| relation.tenant_table.is_some())
                    .map(|(index, _)| index)
                    .collect();
                if tenant.is_empty() {
                    (0..self.relations.len()).collect()
                } else {
                    tenant
                }
            }
        }
    }

    fn in_frame(&self, qualifier: Option<&str>) -> bool {
        match qualifier {
            None => true,
            Some(qualifier) => self
                .relations
                .iter()
                .any(|relation| relation.binding == qualifier),
        }
    }
}

fn anchor(targets: &[usize], anchored: &mut [bool]) {
    for &target in targets {
        anchored[target] = true;
    }
}

fn collect_terms(expr: &Expr, terms: &mut Vec<Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            collect_terms(left, terms);
            collect_terms(right, terms);
        }
        Expr::Nested(inner) => collect_terms(inner, terms),
        other => terms.push(other.clone()),
    }
}

/// Removes parentheses and casts.
fn strip(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => strip(inner),
        Expr::Cast { expr, .. } => strip(expr),
        other => other,
    }
}

/// If `expr` is a column reference, returns its qualifier (lowercase).
fn column(expr: &Expr) -> Option<Option<String>> {
    match strip(expr) {
        Expr::Identifier(_) => Some(None),
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            Some(Some(parts[parts.len() - 2].value.to_lowercase()))
        }
        _ => None,
    }
}

/// If `expr` is a `community_id` column reference, returns its qualifier.
fn key_column(expr: &Expr) -> Option<Option<String>> {
    let name = match strip(expr) {
        Expr::Identifier(ident) => &ident.value,
        Expr::CompoundIdentifier(parts) => &parts.last()?.value,
        _ => return None,
    };
    if name.eq_ignore_ascii_case(KEY) {
        column(expr)
    } else {
        None
    }
}

/// The last dotted part of a name, lowercase and unquoted.
fn last_name(name: &str) -> String {
    name.rsplit('.')
        .next()
        .unwrap_or(name)
        .trim_matches('"')
        .to_lowercase()
}

fn factor_alias(factor: &TableFactor) -> Option<String> {
    let alias = match factor {
        TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. } => alias.as_ref(),
        _ => None,
    }?;
    Some(alias.name.value.to_lowercase())
}

fn join_constraint(operator: &JoinOperator) -> Option<&JoinConstraint> {
    match operator {
        JoinOperator::Join(constraint)
        | JoinOperator::Inner(constraint)
        | JoinOperator::Left(constraint)
        | JoinOperator::LeftOuter(constraint)
        | JoinOperator::Right(constraint)
        | JoinOperator::RightOuter(constraint)
        | JoinOperator::FullOuter(constraint)
        | JoinOperator::CrossJoin(constraint)
        | JoinOperator::Semi(constraint)
        | JoinOperator::LeftSemi(constraint)
        | JoinOperator::RightSemi(constraint)
        | JoinOperator::Anti(constraint)
        | JoinOperator::LeftAnti(constraint)
        | JoinOperator::RightAnti(constraint) => Some(constraint),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant() -> HashSet<String> {
        ["events", "reactions", "channels", "channel_members"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    fn verdict(sql: &str) -> Verdict {
        check(sql, &tenant())
    }

    fn unfiltered(sql: &str) -> Vec<String> {
        match verdict(sql) {
            Verdict::Unfiltered(tables) => tables,
            other => panic!("expected unfiltered tables for {sql}, got {other:?}"),
        }
    }

    #[test]
    fn normalize_rewrites_postgres_forms_the_parser_rejects() {
        assert_eq!(
            normalize("SELECT id FROM events FOR NO KEY UPDATE"),
            "SELECT id FROM events FOR UPDATE"
        );
        assert_eq!(
            normalize("SELECT id FROM events FOR KEY SHARE"),
            "SELECT id FROM events FOR SHARE"
        );
        assert_eq!(
            normalize("SELECT id FROM events r FOR UPDATE OF r SKIP LOCKED LIMIT 1"),
            "SELECT id FROM events r LIMIT 1 FOR UPDATE OF r SKIP LOCKED"
        );
        assert_eq!(
            normalize(
                "INSERT INTO t (a) VALUES ($1) ON CONFLICT ((lower(a))) WHERE b IS NULL DO NOTHING"
            ),
            "INSERT INTO t (a) VALUES ($1) ON CONFLICT DO NOTHING"
        );
        // Text without these forms is unchanged, including a `DO` inside a
        // conflict target's own expression.
        let plain = "SELECT community_id FROM events WHERE community_id = $1 LIMIT 1";
        assert_eq!(normalize(plain), plain);
        assert_eq!(
            normalize("INSERT INTO t (a) VALUES (1) ON CONFLICT (a, (DOx(b))) DO UPDATE SET a = 1"),
            "INSERT INTO t (a) VALUES (1) ON CONFLICT DO UPDATE SET a = 1"
        );
    }

    #[test]
    fn normalized_statements_are_checked() {
        assert_eq!(
            verdict(
                "SELECT id FROM events WHERE community_id = $1 FOR NO KEY UPDATE SKIP LOCKED LIMIT $2"
            ),
            Verdict::Filtered
        );
        assert_eq!(
            unfiltered("SELECT id FROM events WHERE id = $1 FOR UPDATE SKIP LOCKED LIMIT 1"),
            ["events"]
        );
        assert_eq!(
            verdict(
                "INSERT INTO events (community_id, id) VALUES ($1, $2) \
                 ON CONFLICT (community_id, id) WHERE deleted_at IS NULL DO NOTHING"
            ),
            Verdict::Filtered
        );
    }

    #[test]
    fn a_filtered_read_passes() {
        assert_eq!(
            verdict("SELECT id FROM events WHERE community_id = $1 AND id = $2"),
            Verdict::Filtered
        );
        assert_eq!(
            verdict("SELECT id FROM events e WHERE e.community_id = $1::uuid"),
            Verdict::Filtered
        );
    }

    #[test]
    fn a_read_without_the_key_fails() {
        assert_eq!(
            unfiltered("SELECT id FROM events WHERE id = $1"),
            ["events"]
        );
        assert_eq!(
            unfiltered("SELECT id FROM events e WHERE e.id = $1"),
            ["events AS e"]
        );
    }

    #[test]
    fn a_key_under_or_does_not_count() {
        assert_eq!(
            unfiltered("SELECT id FROM events WHERE community_id = $1 OR id = $2"),
            ["events"]
        );
    }

    #[test]
    fn in_any_and_tuples_anchor_the_key() {
        for sql in [
            "SELECT id FROM events WHERE community_id IN ($1, $2)",
            "SELECT id FROM events WHERE community_id = ANY($1)",
            "SELECT id FROM events WHERE community_id IN (SELECT community_id FROM channels WHERE community_id = $1)",
            "SELECT id FROM events WHERE (community_id, id) IN (($1, $2))",
            "SELECT id FROM events WHERE (community_id, id) = ($1, $2)",
            "SELECT id FROM events WHERE community_id IS NOT DISTINCT FROM $1",
        ] {
            assert_eq!(verdict(sql), Verdict::Filtered, "{sql}");
        }
    }

    #[test]
    fn a_join_on_the_key_carries_the_anchor() {
        assert_eq!(
            verdict(
                "SELECT e.id FROM events e JOIN channels c \
                 ON c.community_id = e.community_id AND c.id = e.channel_id \
                 WHERE e.community_id = $1"
            ),
            Verdict::Filtered
        );
        assert_eq!(
            verdict(
                "SELECT e.id FROM events e JOIN channels c USING (community_id) \
                 WHERE c.community_id = $1"
            ),
            Verdict::Filtered
        );
    }

    #[test]
    fn a_join_without_the_key_leaves_the_joined_table_unfiltered() {
        assert_eq!(
            unfiltered(
                "SELECT e.id FROM events e JOIN channels c ON c.id = e.channel_id \
                 WHERE e.community_id = $1"
            ),
            ["channels AS c"]
        );
    }

    #[test]
    fn a_join_through_a_non_tenant_table_does_not_anchor() {
        assert_eq!(
            unfiltered(
                "SELECT e.id FROM events e JOIN communities c ON e.community_id = c.id \
                 WHERE c.host = $1"
            ),
            ["events AS e"]
        );
    }

    #[test]
    fn a_correlated_subquery_may_take_the_key_from_the_outer_row() {
        assert_eq!(
            verdict(
                "SELECT e.id FROM events e WHERE e.community_id = $1 AND EXISTS \
                 (SELECT 1 FROM reactions r WHERE r.community_id = e.community_id \
                 AND r.event_id = e.id)"
            ),
            Verdict::Filtered
        );
        assert_eq!(
            unfiltered(
                "SELECT e.id FROM events e WHERE e.community_id = $1 AND EXISTS \
                 (SELECT 1 FROM reactions r WHERE r.event_id = e.id)"
            ),
            ["reactions AS r"]
        );
    }

    #[test]
    fn cte_bodies_are_checked_and_their_rows_count_as_anchored() {
        assert_eq!(
            verdict(
                "WITH picked AS (SELECT community_id, id FROM events WHERE community_id = $1) \
                 SELECT r.id FROM picked p JOIN reactions r \
                 ON r.community_id = p.community_id AND r.event_id = p.id"
            ),
            Verdict::Filtered
        );
        assert_eq!(
            unfiltered(
                "WITH picked AS (SELECT community_id, id FROM events WHERE id = $1) \
                 SELECT id FROM picked"
            ),
            ["events"]
        );
    }

    #[test]
    fn every_branch_of_a_union_is_checked() {
        assert_eq!(
            unfiltered(
                "SELECT id FROM events WHERE community_id = $1 \
                 UNION ALL SELECT id FROM reactions WHERE id = $2"
            ),
            ["reactions"]
        );
    }

    #[test]
    fn updates_and_deletes_must_filter_their_target() {
        assert_eq!(
            verdict("UPDATE events SET kind = 1 WHERE community_id = $1 AND id = $2"),
            Verdict::Filtered
        );
        assert_eq!(
            unfiltered("UPDATE events SET kind = 1 WHERE id = $1"),
            ["events"]
        );
        assert_eq!(
            verdict("DELETE FROM reactions WHERE community_id = $1 AND event_id = $2"),
            Verdict::Filtered
        );
        assert_eq!(
            unfiltered("DELETE FROM reactions WHERE event_id = $1"),
            ["reactions"]
        );
        assert_eq!(
            unfiltered(
                "DELETE FROM reactions r USING events e \
                 WHERE r.community_id = $1 AND e.id = r.event_id"
            ),
            ["events AS e"]
        );
    }

    #[test]
    fn inserts_must_write_the_key() {
        assert_eq!(
            verdict(
                "INSERT INTO reactions (community_id, event_id) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING"
            ),
            Verdict::Filtered
        );
        assert_eq!(
            unfiltered("INSERT INTO reactions (event_id) VALUES ($1)"),
            ["reactions (INSERT does not write community_id)"]
        );
        assert_eq!(
            unfiltered(
                "INSERT INTO reactions (community_id, event_id) \
                 SELECT community_id, id FROM events WHERE id = $1"
            ),
            ["events"]
        );
    }

    #[test]
    fn tables_outside_the_tenant_set_are_ignored() {
        assert_eq!(
            verdict("SELECT id FROM communities WHERE host = $1"),
            Verdict::Filtered
        );
    }

    #[test]
    fn unparseable_text_is_reported() {
        assert!(matches!(
            verdict("SELECT id FROM events WHERE {predicate}"),
            Verdict::Unparsed(_)
        ));
    }
}
