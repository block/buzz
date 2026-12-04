//! Checks one SQL text: every tenant table it reads or writes must be
//! filtered on `community_id`.
//!
//! The check fails closed: a table counts as filtered only when the lint can
//! prove it. A table reference is *anchored* when a top-level `AND` term of
//! its query block does one of these:
//!
//! - compares its `community_id` with a *value*: a parameter (`$1`), a
//!   literal, or a cast of one (`=`, `IS NOT DISTINCT FROM`, `IN (…)` of
//!   values, `= ANY(<value>)`, or a tuple that contains the column);
//!
//! The key must be the column itself, or a cast of it to `uuid`. A quoted
//! name matches only when it is exactly `community_id`. A table reference
//! whose alias renames its columns (`channels AS c(a, b)`) cannot be
//! anchored, because the name `community_id` may then name another column.
//!
//! - compares its `community_id` with a subquery whose output key is proven;
//! - compares its `community_id` with the `community_id` of an anchored
//!   relation: one in the same block, or one of an enclosing block (a
//!   correlated subquery).
//!
//! A CTE or derived table is anchored when its output `community_id` column
//! is proven: in every branch, it is a value or the key of an anchored
//! relation. Terms under `OR` or `NOT` anchor nothing. The `ON` clause of a
//! `LEFT` or `RIGHT` join anchors only the side it filters (the side that
//! can be null-extended), and keys flow only from the preserved side to it.
//! A `FULL` join's `ON` clause anchors nothing.
//!
//! An `INSERT` into a tenant table must list `community_id` and prove the
//! value it writes. `ON CONFLICT … DO UPDATE` must name `community_id` in its
//! conflict target. `EXPLAIN` is checked through the statement it explains.
//! Any other statement kind (`TRUNCATE`, `MERGE`, `COPY`, …) fails for each
//! tenant table its text names.
//!
//! Proofs through nested subqueries stop at [`MAX_PROOF_DEPTH`]; a deeper
//! proof fails. A statement nested deeper than [`MAX_QUERY_DEPTH`] fails.
//!
//! When the text does not parse as written, [`normalize`] rewrites a few
//! Postgres forms the parser does not accept and the check parses again.

use std::collections::{HashMap, HashSet};
use std::ops::{ControlFlow, Range};

use regex::Regex;
use sqlparser::ast::{
    BinaryOperator, ConflictTarget, DataType, Delete, Expr, FromTable, FunctionArg,
    FunctionArgExpr, Ident, Insert, JoinConstraint, JoinOperator, ObjectName, OnConflictAction,
    OnInsert, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement,
    TableAlias, TableFactor, TableFunctionArgs, TableObject, TableWithJoins, UpdateTableFromKind,
    Value, Visit, Visitor,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

/// The column every tenant statement filters on.
pub const KEY: &str = "community_id";

/// How many subqueries deep a key proof may reach. A deeper proof fails, so
/// the work for one statement stays bounded.
pub const MAX_PROOF_DEPTH: usize = 4;

/// How many query blocks deep the check reads. A statement nested deeper
/// fails, so the check's recursion stays bounded.
pub const MAX_QUERY_DEPTH: usize = 10;

/// The result of checking one SQL text.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every tenant table is filtered on its key.
    Filtered,
    /// These tenant tables are not proven to be filtered on their key.
    Unfiltered(Vec<String>),
    /// The text did not parse, so the lint cannot check it.
    Unparsed(String),
}

/// Checks `sql` against the set of tenant table names.
pub fn check(sql: &str, tenant: &HashSet<String>) -> Verdict {
    let statements = match parse(sql) {
        Ok(statements) => statements,
        Err(error) => return Verdict::Unparsed(error),
    };
    let mut checker = Checker::new(tenant);
    for statement in &statements {
        checker.statement(statement, &Env::default());
    }
    if checker.missing.is_empty() {
        Verdict::Filtered
    } else {
        Verdict::Unfiltered(checker.missing)
    }
}

/// Parses `sql` as written, or after [`normalize`] when that fails.
pub fn parse(sql: &str) -> Result<Vec<Statement>, String> {
    let dialect = PostgreSqlDialect {};
    Parser::parse_sql(&dialect, sql).or_else(|error| {
        Parser::parse_sql(&dialect, &normalize(sql)).map_err(|_| error.to_string())
    })
}

/// Rewrites Postgres forms the parser rejects into forms it accepts:
///
/// - `FOR NO KEY UPDATE` and `FOR KEY SHARE` become `FOR UPDATE` and
///   `FOR SHARE`;
/// - a locking clause written before `LIMIT` moves after it;
/// - an `ON CONFLICT (…)` target keeps only its plain column names and
///   drops expressions and its index `WHERE` predicate.
///
/// None of the rewrites can add `community_id` to a statement. They apply
/// only to SQL tokens: string literals and quoted names are set aside first
/// and put back after, and comments are dropped.
pub fn normalize(sql: &str) -> String {
    let (protected, names) = protect(sql);
    let mut sql = rewrite(&protected);
    // Later placeholders first, so `q1` does not match inside `q12`.
    for (index, name) in names.iter().enumerate().rev() {
        sql = sql.replace(&placeholder(index), name);
    }
    sql
}

fn placeholder(index: usize) -> String {
    format!("__scope_lint_q{index}__")
}

/// Replaces each string literal and quoted name with a [`placeholder`] and
/// each comment with a space. Returns the text and the replaced originals,
/// by placeholder index. Text the tokenizer cannot split exactly is
/// returned unchanged.
fn protect(sql: &str) -> (String, Vec<String>) {
    let unchanged = || (sql.to_owned(), Vec::new());
    let Ok(tokens) = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location() else {
        return unchanged();
    };
    let lines: Vec<usize> = std::iter::once(0)
        .chain(sql.match_indices('\n').map(|(index, _)| index + 1))
        .collect();
    let offset = |location: sqlparser::tokenizer::Location| -> Option<usize> {
        let line = *lines.get(usize::try_from(location.line).ok()?.checked_sub(1)?)?;
        let column = usize::try_from(location.column).ok()?.checked_sub(1)?;
        Some(
            sql[line..]
                .char_indices()
                .nth(column)
                .map_or(sql.len(), |(index, _)| line + index),
        )
    };
    let mut out = String::with_capacity(sql.len());
    let mut originals = Vec::new();
    let mut at = 0;
    for token in tokens {
        let (Some(start), Some(end)) = (offset(token.span.start), offset(token.span.end)) else {
            return unchanged();
        };
        if start != at || end < start {
            return unchanged();
        }
        at = end;
        let text = &sql[start..end];
        match token.token {
            Token::Whitespace(Whitespace::SingleLineComment { .. })
            | Token::Whitespace(Whitespace::MultiLineComment(_)) => out.push(' '),
            Token::SingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::DoubleQuotedByteStringLiteral(_) => {
                out.push_str(&placeholder(originals.len()));
                originals.push(text.to_owned());
            }
            Token::Word(word) if word.quote_style.is_some() => {
                out.push_str(&placeholder(originals.len()));
                originals.push(text.to_owned());
            }
            _ => out.push_str(text),
        }
    }
    if at != sql.len() {
        return unchanged();
    }
    (out, originals)
}

fn rewrite(sql: &str) -> String {
    static RULES: std::sync::OnceLock<[(Regex, &str); 3]> = std::sync::OnceLock::new();
    let rules = RULES.get_or_init(|| {
        let rule = |pattern: &str, replacement| (Regex::new(pattern).expect("valid rule"), replacement);
        [
            rule(r"(?i)\bFOR\s+NO\s+KEY\s+UPDATE\b", "FOR UPDATE"),
            rule(r"(?i)\bFOR\s+KEY\s+SHARE\b", "FOR SHARE"),
            rule(
                r"(?i)(?P<lock>\bFOR\s+(?:UPDATE|SHARE)(?:\s+OF\s+\w+(?:\s*,\s*\w+)*)?(?:\s+SKIP\s+LOCKED|\s+NOWAIT)?)\s+(?P<limit>LIMIT\s+(?:\$\d+|\d+))",
                "$limit $lock",
            ),
        ]
    });
    let mut sql = sql.to_owned();
    for (pattern, replacement) in rules {
        sql = pattern.replace_all(&sql, *replacement).into_owned();
    }
    rewrite_conflict_targets(&sql)
}

/// Rewrites each `ON CONFLICT (<target>) [WHERE …] DO` to
/// `ON CONFLICT (<plain columns>) DO`, or `ON CONFLICT DO` when the target
/// has no plain column.
fn rewrite_conflict_targets(sql: &str) -> String {
    static MARK: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static COLUMN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let mark = MARK.get_or_init(|| Regex::new(r"(?i)\bON\s+CONFLICT\s*\(").expect("valid rule"));
    let column = COLUMN.get_or_init(|| Regex::new(r#"^\s*"?\w+"?\s*$"#).expect("valid rule"));
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(found) = mark.find(rest) {
        let open = found.end() - 1;
        let Some(close) = matching_paren(rest, open) else {
            break;
        };
        let Some(action) = word_at_depth_zero(rest, close + 1, "DO") else {
            break;
        };
        let columns: Vec<&str> = split_depth_zero(&rest[open + 1..close])
            .into_iter()
            .filter(|item| column.is_match(item))
            .map(str::trim)
            .collect();
        out.push_str(&rest[..open]);
        if !columns.is_empty() {
            out.push('(');
            out.push_str(&columns.join(", "));
            out.push_str(") ");
        }
        rest = &rest[action..];
    }
    out.push_str(rest);
    out
}

fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (index, ch) in text[open..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The index of the first `word` at parenthesis depth zero from `start`.
fn word_at_depth_zero(text: &str, start: usize, word: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (offset, ch) in text[start..].char_indices() {
        let index = start + offset;
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return None;
        }
        if depth == 0 && is_word_at(text, index, word) {
            return Some(index);
        }
    }
    None
}

fn split_depth_zero(text: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                items.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    items.push(&text[start..]);
    items
}

fn is_word_at(text: &str, index: usize, word: &str) -> bool {
    let boundary = |ch: Option<char>| ch.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
    text.get(index..index + word.len())
        .is_some_and(|found| found.eq_ignore_ascii_case(word))
        && boundary(text[..index].chars().next_back())
        && boundary(text[index + word.len()..].chars().next())
}

/// What is in scope for a query block.
#[derive(Clone, Default)]
struct Env {
    /// CTE names in scope, and whether each one's `community_id` is proven.
    ctes: HashMap<String, bool>,
    /// Relations of the enclosing blocks, innermost last, and whether each
    /// one is anchored.
    outer: Vec<(String, bool)>,
}

impl Env {
    /// The scope for the subqueries of a block with these relations.
    fn enclosing(&self, frame: &Frame, anchored: &[bool]) -> Self {
        let mut env = self.clone();
        for (relation, &anchored) in frame.relations.iter().zip(anchored) {
            env.outer.push((relation.binding.clone(), anchored));
        }
        env
    }

    /// Whether the enclosing relation with this binding is anchored.
    fn outer_anchored(&self, binding: &str) -> bool {
        self.outer
            .iter()
            .rev()
            .find(|(name, _)| name == binding)
            .is_some_and(|(_, anchored)| *anchored)
    }
}

/// One output column of a query block.
#[derive(Clone, Copy, Debug)]
enum Column<'q> {
    /// A column with this name (if it has one) that is or is not a proven
    /// key.
    Named(Option<&'q Ident>, bool),
    /// A wildcard: unknown columns, whose `community_id` is or is not
    /// proven.
    Rest(bool),
}

/// What a query block proves about its output columns.
#[derive(Debug)]
struct Output<'q>(Vec<Column<'q>>);

impl<'q> Output<'q> {
    fn unknown() -> Self {
        Self(vec![Column::Rest(false)])
    }

    /// Whether the output column named `community_id` is proven.
    fn key(&self) -> bool {
        let mut found = false;
        for column in &self.0 {
            match *column {
                Column::Named(Some(name), proven) if is_key(name) => {
                    found = true;
                    if !proven {
                        return false;
                    }
                }
                Column::Rest(proven) => {
                    found = true;
                    if !proven {
                        return false;
                    }
                }
                Column::Named(..) => {}
            }
        }
        found
    }

    /// Whether the output column at `index` is proven.
    fn key_at(&self, index: usize) -> bool {
        match self.0.get(..=index) {
            Some(columns) if columns.iter().all(|c| matches!(c, Column::Named(..))) => {
                matches!(columns[index], Column::Named(_, true))
            }
            _ => false,
        }
    }

    /// Whether the key is proven when the block's columns are renamed to
    /// `aliases` (a CTE or derived table column list).
    fn key_as(&self, aliases: &[&Ident]) -> bool {
        if aliases.is_empty() {
            return self.key();
        }
        aliases
            .iter()
            .position(|alias| is_key(alias))
            .is_some_and(|index| self.key_at(index))
    }

    /// The output of a set operation: a column is proven only when it is
    /// proven in both branches.
    fn both(self, other: Self) -> Self {
        let (left, right) = (self.0, other.0);
        let positional = left.len() == right.len()
            && left
                .iter()
                .chain(&right)
                .all(|column| matches!(column, Column::Named(..)));
        if positional {
            let columns = left
                .into_iter()
                .zip(right)
                .map(|pair| match pair {
                    (Column::Named(name, a), Column::Named(_, b)) => Column::Named(name, a && b),
                    _ => Column::Rest(false),
                })
                .collect();
            return Self(columns);
        }
        // Two wildcards can list their columns in different orders, so a
        // branch's key can line up with another column.
        Self::unknown()
    }
}

struct Checker<'a> {
    tenant: &'a HashSet<String>,
    missing: Vec<String>,
    /// How many [`output_of`](Self::output_of) proofs are in progress.
    depth: usize,
    /// How many query blocks the check visited.
    visits: usize,
    /// How many query blocks enclose the one being checked.
    nesting: usize,
}

impl<'a> Checker<'a> {
    fn new(tenant: &'a HashSet<String>) -> Self {
        Self {
            tenant,
            missing: Vec::new(),
            depth: 0,
            visits: 0,
            nesting: 0,
        }
    }

    fn statement<'q>(&mut self, statement: &'q Statement, env: &Env) -> Output<'q> {
        match statement {
            Statement::Query(query) => self.query(query, env),
            Statement::Explain { statement, .. } => {
                self.statement(statement, env);
                Output::unknown()
            }
            Statement::Insert(insert) => self.insert(insert, env),
            Statement::Update {
                table,
                from,
                selection,
                returning,
                ..
            } => {
                let from = match from {
                    Some(
                        UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                    ) => from.iter().collect(),
                    None => Vec::new(),
                };
                self.dml(
                    statement,
                    vec![table],
                    from,
                    selection.as_ref(),
                    returning,
                    env,
                )
            }
            Statement::Delete(delete) => self.delete(statement, delete, env),
            other => {
                self.unchecked(other);
                Output::unknown()
            }
        }
    }

    /// Reports every tenant table that the text of a statement kind the
    /// lint does not model names. The text is read token by token, so a
    /// table counts wherever it appears, even where the parser's visitor
    /// does not look (such as the table of a `COPY`).
    fn unchecked(&mut self, statement: &Statement) {
        let text = statement.to_string();
        let kind = text
            .split_whitespace()
            .next()
            .unwrap_or("statement")
            .to_uppercase();
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &text)
            .tokenize()
            .unwrap_or_default();
        let mut named = Vec::new();
        for token in tokens {
            if let Token::Word(word) = token {
                let name = ident_name(&Ident {
                    value: word.value,
                    quote_style: word.quote_style,
                    span: sqlparser::tokenizer::Span::empty(),
                });
                if self.tenant.contains(&name) && !named.contains(&name) {
                    named.push(name);
                }
            }
        }
        for table in named {
            self.missing
                .push(format!("{table} ({kind} is not checked)"));
        }
    }

    fn query<'q>(&mut self, query: &'q Query, env: &Env) -> Output<'q> {
        self.visits += 1;
        if self.nesting >= MAX_QUERY_DEPTH {
            let message = format!("query nested deeper than {MAX_QUERY_DEPTH} levels");
            if !self.missing.contains(&message) {
                self.missing.push(message);
            }
            return Output::unknown();
        }
        self.nesting += 1;
        let output = self.query_block(query, env);
        self.nesting -= 1;
        output
    }

    fn query_block<'q>(&mut self, query: &'q Query, env: &Env) -> Output<'q> {
        let mut env = env.clone();
        if let Some(with) = &query.with {
            if with.recursive {
                for cte in &with.cte_tables {
                    env.ctes.insert(ident_name(&cte.alias.name), false);
                }
            }
            // A CTE sees the CTEs before it, not itself or later ones.
            for cte in &with.cte_tables {
                let output = self.query(&cte.query, &env);
                let aliases: Vec<&Ident> = cte.alias.columns.iter().map(|c| &c.name).collect();
                let proven = !with.recursive && output.key_as(&aliases);
                env.ctes.insert(ident_name(&cte.alias.name), proven);
            }
        }
        let output = self.set_expr(&query.body, &env);
        for subquery in self.report_only(&query.order_by) {
            self.query(&subquery, &env);
        }
        for subquery in self.report_only(&query.limit_clause) {
            self.query(&subquery, &env);
        }
        output
    }

    /// The subqueries of `node` whose check only reports. Inside a proof the
    /// reports are dropped, so they are skipped: one proof per nested level,
    /// not one per level and per check, keeps the work linear in the depth.
    fn report_only(&self, node: &impl Visit) -> Vec<Query> {
        if self.depth > 0 {
            Vec::new()
        } else {
            subqueries(node)
        }
    }

    /// Checks `query` for its output only: what it reports is dropped,
    /// because the query is checked again where it sits. Past
    /// [`MAX_PROOF_DEPTH`] nested proofs, nothing is proven.
    fn output_of(&mut self, query: &Query, env: &Env) -> (bool, Vec<bool>) {
        if self.depth >= MAX_PROOF_DEPTH {
            return (false, Vec::new());
        }
        self.depth += 1;
        let reported = self.missing.len();
        let output = self.query(query, env);
        self.missing.truncate(reported);
        self.depth -= 1;
        let positions = (0..output.0.len())
            .map(|index| output.key_at(index))
            .collect();
        (output.key(), positions)
    }

    fn set_expr<'q>(&mut self, body: &'q SetExpr, env: &Env) -> Output<'q> {
        match body {
            SetExpr::Select(select) => self.select(select, env),
            SetExpr::Query(query) => self.query(query, env),
            SetExpr::SetOperation { left, right, .. } => {
                let left = self.set_expr(left, env);
                let right = self.set_expr(right, env);
                left.both(right)
            }
            SetExpr::Values(values) => {
                for subquery in self.report_only(values) {
                    self.query(&subquery, env);
                }
                let width = values.rows.first().map_or(0, Vec::len);
                Output(
                    (0..width)
                        .map(|index| {
                            let proven = values
                                .rows
                                .iter()
                                .all(|row| row.get(index).is_some_and(is_value));
                            Column::Named(None, proven)
                        })
                        .collect(),
                )
            }
            SetExpr::Insert(statement)
            | SetExpr::Update(statement)
            | SetExpr::Delete(statement)
            | SetExpr::Merge(statement) => self.statement(statement, env),
            SetExpr::Table(table) => {
                if let Some(name) = &table.table_name {
                    let name = name.to_lowercase();
                    // A CTE shadows only an unqualified name.
                    let cte = table.schema_name.is_none() && env.ctes.contains_key(&name);
                    if self.tenant.contains(&name) && !cte {
                        self.missing.push(name);
                    }
                }
                Output::unknown()
            }
        }
    }

    fn select<'q>(&mut self, select: &'q Select, env: &Env) -> Output<'q> {
        let mut frame = Frame::default();
        for table in &select.from {
            self.add_table_with_joins(&mut frame, table, env, false);
        }
        frame.add_condition(select.selection.as_ref(), None);
        let anchored = self.lateral(&mut frame, env);
        self.report(&frame, &anchored);
        let inner = env.enclosing(&frame, &anchored);
        for subquery in self.report_only(select) {
            self.query(&subquery, &inner);
        }
        frame.output(&select.projection, &anchored, env)
    }

    /// UPDATE and DELETE: the targets, the FROM or USING tables and the
    /// WHERE clause. A target is always a table, never a CTE of that name.
    fn dml<'q>(
        &mut self,
        statement: &Statement,
        targets: Vec<&TableWithJoins>,
        tables: Vec<&TableWithJoins>,
        selection: Option<&Expr>,
        returning: &'q Option<Vec<SelectItem>>,
        env: &Env,
    ) -> Output<'q> {
        let mut frame = Frame::default();
        for target in targets {
            self.add_table_with_joins(&mut frame, target, env, true);
        }
        for table in tables {
            self.add_table_with_joins(&mut frame, table, env, false);
        }
        frame.add_condition(selection, None);
        let anchored = self.lateral(&mut frame, env);
        self.report(&frame, &anchored);
        let inner = env.enclosing(&frame, &anchored);
        for subquery in subqueries(statement) {
            self.query(&subquery, &inner);
        }
        frame.output(returning.as_deref().unwrap_or_default(), &anchored, env)
    }

    fn delete<'q>(&mut self, statement: &Statement, delete: &'q Delete, env: &Env) -> Output<'q> {
        let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = &delete.from;
        self.dml(
            statement,
            from.iter().collect(),
            delete.using.iter().flatten().collect(),
            delete.selection.as_ref(),
            &delete.returning,
            env,
        )
    }

    fn insert<'q>(&mut self, insert: &'q Insert, env: &Env) -> Output<'q> {
        let source = insert.source.as_ref().map(|source| {
            let output = self.query(source, env);
            (0..output.0.len())
                .map(|index| output.key_at(index))
                .collect::<Vec<bool>>()
        });
        let TableObject::TableName(name) = &insert.table else {
            return Output::unknown();
        };
        let table = last_name(name);
        let position = insert.columns.iter().position(is_key);
        let proven = position
            .zip(source.as_ref())
            .is_some_and(|(index, source)| source.get(index).copied().unwrap_or(false));
        if self.tenant.contains(&table) {
            if position.is_none() {
                self.missing
                    .push(format!("{table} (INSERT does not list {KEY})"));
            } else if !proven {
                self.missing.push(format!(
                    "{table} (INSERT does not prove the {KEY} it writes)"
                ));
            }
            if let Some(OnInsert::OnConflict(conflict)) = &insert.on {
                let keyed_target = matches!(
                    &conflict.conflict_target,
                    Some(ConflictTarget::Columns(columns))
                        if columns.iter().any(is_key)
                );
                if matches!(conflict.action, OnConflictAction::DoUpdate(_)) && !keyed_target {
                    self.missing.push(format!(
                        "{table} (ON CONFLICT DO UPDATE target does not include {KEY})"
                    ));
                }
            }
        }
        let mut frame = Frame::default();
        frame.relations.push(Relation {
            binding: insert
                .table_alias
                .as_ref()
                .map_or_else(|| table.clone(), ident_name),
            tenant_table: None,
            keyed: true,
            proven,
        });
        let anchored = vec![proven];
        let inner = env.enclosing(&frame, &anchored);
        for subquery in subqueries(&insert.on)
            .into_iter()
            .chain(subqueries(&insert.returning))
        {
            self.query(&subquery, &inner);
        }
        frame.output(
            insert.returning.as_deref().unwrap_or_default(),
            &anchored,
            env,
        )
    }

    fn report(&mut self, frame: &Frame, anchored: &[bool]) {
        for (relation, &anchored) in frame.relations.iter().zip(anchored) {
            match &relation.tenant_table {
                Some(table) if !anchored && *table == relation.binding => {
                    self.missing.push(table.clone());
                }
                Some(table) if !anchored => {
                    self.missing
                        .push(format!("{table} AS {}", relation.binding));
                }
                _ => {}
            }
        }
    }

    /// Adds a FROM item and its joins. `target` marks an UPDATE or DELETE
    /// target, which names a table even when a CTE has its name.
    fn add_table_with_joins(
        &mut self,
        frame: &mut Frame,
        table: &TableWithJoins,
        env: &Env,
        target: bool,
    ) {
        let start = frame.relations.len();
        self.add_factor(frame, &table.relation, env, target);
        for join in &table.joins {
            let before = frame.relations.len();
            self.add_factor(frame, &join.relation, env, false);
            let after = frame.relations.len();
            let (outer, constraint) = match &join.join_operator {
                JoinOperator::Join(constraint)
                | JoinOperator::Inner(constraint)
                | JoinOperator::CrossJoin(constraint) => (None, constraint),
                JoinOperator::Left(constraint) | JoinOperator::LeftOuter(constraint) => (
                    Some(OuterJoin {
                        preserved: start..before,
                        nullable: before..after,
                    }),
                    constraint,
                ),
                JoinOperator::Right(constraint) | JoinOperator::RightOuter(constraint) => (
                    Some(OuterJoin {
                        preserved: before..after,
                        nullable: start..before,
                    }),
                    constraint,
                ),
                // FULL joins and dialect-specific joins anchor nothing.
                _ => continue,
            };
            match constraint {
                JoinConstraint::On(condition) => frame.add_condition(Some(condition), outer),
                JoinConstraint::Using(columns) if columns.iter().any(names_key) => {
                    for earlier in start..before {
                        for joined in before..after {
                            frame.link(earlier, joined, outer.as_ref());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn add_factor(&mut self, frame: &mut Frame, factor: &TableFactor, env: &Env, target: bool) {
        let relation = match factor {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                // sqlparser reads Postgres `ONLY events` as a table named
                // `only` with the alias `events`, and `ONLY (events)` as a
                // call. Either way the table is `events`, and ONLY never
                // names a CTE.
                let only = only_table(name, alias.as_ref(), args.as_ref());
                let (table, alias, args) = match &only {
                    Some(table) => (table.clone(), None, None),
                    None => (last_name(name), alias.as_ref(), args.as_ref()),
                };
                let binding = alias.map_or_else(|| table.clone(), |alias| ident_name(&alias.name));
                // A column list can give another column the key's name.
                let keyed = alias.is_none_or(|alias| alias.columns.is_empty());
                let cte = match name.0.as_slice() {
                    [part] if !target && only.is_none() => part
                        .as_ident()
                        .and_then(|ident| env.ctes.get(&ident_name(ident)).copied()),
                    _ => None,
                };
                match cte {
                    Some(proven) => Relation {
                        binding,
                        tenant_table: None,
                        keyed,
                        proven: proven && keyed,
                    },
                    None => Relation {
                        binding,
                        tenant_table: (args.is_none() && self.tenant.contains(&table))
                            .then_some(table),
                        keyed,
                        proven: false,
                    },
                }
            }
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
            } => {
                let aliases: Vec<&Ident> = alias
                    .iter()
                    .flat_map(|alias| &alias.columns)
                    .map(|column| &column.name)
                    .collect();
                // A LATERAL body sees this block's relations, so it is
                // checked once they are known (see `lateral`).
                let proven = if *lateral {
                    frame.lateral.push((
                        frame.relations.len(),
                        (**subquery).clone(),
                        aliases.into_iter().cloned().collect(),
                    ));
                    false
                } else {
                    self.query(subquery, env).key_as(&aliases)
                };
                Relation {
                    binding: alias
                        .as_ref()
                        .map(|alias| ident_name(&alias.name))
                        .unwrap_or_default(),
                    tenant_table: None,
                    keyed: true,
                    proven,
                }
            }
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => return self.add_table_with_joins(frame, table_with_joins, env, false),
            // Table functions and the like prove nothing.
            other => Relation {
                binding: factor_alias(other).unwrap_or_default(),
                tenant_table: None,
                keyed: true,
                proven: false,
            },
        };
        frame.relations.push(relation);
    }

    /// Checks the block's LATERAL bodies with its other relations in scope,
    /// then returns which relations are anchored.
    fn lateral(&mut self, frame: &mut Frame, env: &Env) -> Vec<bool> {
        let mut anchored = self.anchored(frame, env);
        for (index, body, aliases) in std::mem::take(&mut frame.lateral) {
            let inner = env.enclosing(frame, &anchored);
            let aliases: Vec<&Ident> = aliases.iter().collect();
            frame.relations[index].proven = self.query(&body, &inner).key_as(&aliases);
            anchored = self.anchored(frame, env);
        }
        anchored
    }

    /// Which relations of `frame` its terms anchor.
    fn anchored(&mut self, frame: &Frame, env: &Env) -> Vec<bool> {
        let mut anchored: Vec<bool> = frame.relations.iter().map(|r| r.proven).collect();
        let mut links = frame.links.clone();
        for term in &frame.terms {
            let mut found = Found {
                frame,
                join: term.join.as_ref(),
                anchored: &mut anchored,
                links: &mut links,
            };
            self.classify(&term.expr, env, &mut found);
        }
        // Follow key-to-key links until nothing changes.
        let mut changed = true;
        while changed {
            changed = false;
            for &(from, to) in &links {
                if anchored[from] && !anchored[to] && frame.relations[to].keyed {
                    anchored[to] = true;
                    changed = true;
                }
            }
        }
        anchored
    }

    fn classify(&mut self, term: &Expr, env: &Env, found: &mut Found) {
        match term {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            }
            | Expr::IsNotDistinctFrom(left, right) => {
                self.equal(left, right, env, found);
                self.equal(right, left, env, found);
            }
            Expr::InList {
                expr,
                list,
                negated: false,
            } => {
                for (index, width, key) in keys(expr) {
                    let values = list.iter().all(|item| match (width, strip(item)) {
                        (None, item) => is_value(item),
                        (Some(width), Expr::Tuple(items)) if items.len() == width => {
                            is_value(&items[index])
                        }
                        _ => false,
                    });
                    if values {
                        found.anchor_key(key);
                    }
                }
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated: false,
            } => {
                let (_, positions) = self.output_of(subquery, env);
                for (index, _, key) in keys(expr) {
                    if positions.get(index).copied().unwrap_or(false) {
                        found.anchor_key(key);
                    }
                }
            }
            Expr::AnyOp {
                left,
                compare_op: BinaryOperator::Eq,
                right,
                ..
            } if is_value(right) => found.anchor_key(left),
            Expr::Nested(inner) => self.classify(inner, env, found),
            _ => {}
        }
    }

    /// Handles `key = other`, one side at a time.
    fn equal(&mut self, key: &Expr, other: &Expr, env: &Env, found: &mut Found) {
        if let (Expr::Tuple(keys), Expr::Tuple(others)) = (strip(key), strip(other)) {
            if keys.len() == others.len() {
                for (key, other) in keys.iter().zip(others) {
                    self.equal(key, other, env, found);
                }
            }
            return;
        }
        let Some(qualifier) = key_column(key) else {
            return;
        };
        let targets = found.frame.resolve(qualifier.as_deref());
        let value = is_value(other)
            || found.frame.outer_key(other, env)
            || matches!(strip(other), Expr::Subquery(query) if self.output_of(query, env).1.first() == Some(&true));
        if value {
            found.anchor(&targets);
        } else if let Some(other) = key_column(other) {
            if found.frame.in_frame(other.as_deref()) {
                for source in found.frame.resolve(other.as_deref()) {
                    for &target in &targets {
                        found.link(source, target);
                    }
                }
            }
        }
    }
}

/// The relations of one query block and its `AND` terms.
#[derive(Default)]
struct Frame {
    relations: Vec<Relation>,
    terms: Vec<Term>,
    /// Directed key-to-key links: when `from` is anchored, so is `to`.
    links: Vec<(usize, usize)>,
    /// LATERAL derived tables still to check: relation index, body and
    /// column aliases.
    lateral: Vec<(usize, Query, Vec<Ident>)>,
}

struct Relation {
    /// The alias, or the table name when there is no alias.
    binding: String,
    /// The tenant table name, or `None` for any other relation.
    tenant_table: Option<String>,
    /// Its `community_id` column is the one the name says: no alias column
    /// list renames its columns. Only a keyed relation can be anchored.
    keyed: bool,
    /// Anchored before any term: a CTE or derived table whose key is
    /// proven.
    proven: bool,
}

struct Term {
    expr: Expr,
    /// The outer join whose `ON` clause holds the term, if any.
    join: Option<OuterJoin>,
}

#[derive(Clone)]
struct OuterJoin {
    preserved: Range<usize>,
    nullable: Range<usize>,
}

impl Frame {
    fn add_condition(&mut self, condition: Option<&Expr>, join: Option<OuterJoin>) {
        let mut terms = Vec::new();
        if let Some(condition) = condition {
            collect_terms(condition, &mut terms);
        }
        self.terms.extend(terms.into_iter().map(|expr| Term {
            expr,
            join: join.clone(),
        }));
    }

    /// Records that `a` and `b` share a key. In an outer join's `ON`
    /// clause, the key flows only from the preserved side to the nullable
    /// side.
    fn link(&mut self, a: usize, b: usize, join: Option<&OuterJoin>) {
        push_links(&mut self.links, a, b, join);
    }

    /// Relations a column with this qualifier can name. An unqualified
    /// column names the only tenant table, or every tenant table when the
    /// block has several (the database rejects a truly ambiguous name).
    fn resolve(&self, qualifier: Option<&str>) -> Vec<usize> {
        let matching = |keep: &dyn Fn(&Relation) -> bool| -> Vec<usize> {
            self.relations
                .iter()
                .enumerate()
                .filter(|(_, relation)| keep(relation))
                .map(|(index, _)| index)
                .collect()
        };
        match qualifier {
            Some(qualifier) => matching(&|relation| relation.binding == qualifier),
            None => {
                let tenant = matching(&|relation| relation.tenant_table.is_some());
                if tenant.is_empty() {
                    matching(&|_| true)
                } else {
                    tenant
                }
            }
        }
    }

    fn in_frame(&self, qualifier: Option<&str>) -> bool {
        qualifier.is_none_or(|qualifier| {
            self.relations
                .iter()
                .any(|relation| relation.binding == qualifier)
        })
    }

    /// Whether `expr` is the key of an anchored relation of an enclosing
    /// block.
    fn outer_key(&self, expr: &Expr, env: &Env) -> bool {
        match key_column(expr) {
            Some(Some(qualifier)) if !self.in_frame(Some(&qualifier)) => {
                env.outer_anchored(&qualifier)
            }
            _ => false,
        }
    }

    /// Whether `expr` is a proven key in this block.
    fn proven(&self, expr: &Expr, anchored: &[bool], env: &Env) -> bool {
        if is_value(expr) || self.outer_key(expr, env) {
            return true;
        }
        match key_column(expr) {
            Some(qualifier) if self.in_frame(qualifier.as_deref()) => {
                let targets = self.resolve(qualifier.as_deref());
                !targets.is_empty() && targets.iter().all(|&index| anchored[index])
            }
            _ => false,
        }
    }

    fn output<'q>(&self, items: &'q [SelectItem], anchored: &[bool], env: &Env) -> Output<'q> {
        let all = |targets: Vec<usize>| -> bool {
            !targets.is_empty() && targets.iter().all(|&index| anchored[index])
        };
        Output(
            items
                .iter()
                .map(|item| match item {
                    SelectItem::UnnamedExpr(expr) => {
                        Column::Named(column_name(expr), self.proven(expr, anchored, env))
                    }
                    SelectItem::ExprWithAlias { expr, alias } => {
                        Column::Named(Some(alias), self.proven(expr, anchored, env))
                    }
                    SelectItem::QualifiedWildcard(
                        SelectItemQualifiedWildcardKind::ObjectName(name),
                        _,
                    ) => Column::Rest(all(self.resolve(Some(&last_name(name))))),
                    SelectItem::QualifiedWildcard(..) => Column::Rest(false),
                    SelectItem::Wildcard(_) => {
                        Column::Rest(all((0..self.relations.len()).collect()))
                    }
                })
                .collect(),
        )
    }
}

fn push_links(links: &mut Vec<(usize, usize)>, a: usize, b: usize, join: Option<&OuterJoin>) {
    match join {
        None => links.extend([(a, b), (b, a)]),
        Some(join) => {
            let (a_kept, a_null) = (join.preserved.contains(&a), join.nullable.contains(&a));
            let (b_kept, b_null) = (join.preserved.contains(&b), join.nullable.contains(&b));
            if a_kept && b_null {
                links.push((a, b));
            }
            if b_kept && a_null {
                links.push((b, a));
            }
            if a_null && b_null {
                links.extend([(a, b), (b, a)]);
            }
        }
    }
}

/// What one term found, applied with its join's rules.
struct Found<'f> {
    frame: &'f Frame,
    join: Option<&'f OuterJoin>,
    anchored: &'f mut Vec<bool>,
    links: &'f mut Vec<(usize, usize)>,
}

impl Found<'_> {
    /// Anchors `targets`. In an outer join's `ON` clause, only the nullable
    /// side's rows are filtered.
    fn anchor(&mut self, targets: &[usize]) {
        for &target in targets {
            if self.frame.relations[target].keyed
                && self.join.is_none_or(|join| join.nullable.contains(&target))
            {
                self.anchored[target] = true;
            }
        }
    }

    fn anchor_key(&mut self, expr: &Expr) {
        if let Some(qualifier) = key_column(expr) {
            let targets = self.frame.resolve(qualifier.as_deref());
            self.anchor(&targets);
        }
    }

    fn link(&mut self, a: usize, b: usize) {
        push_links(self.links, a, b, self.join);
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

/// A value the statement binds or writes literally: a parameter, a
/// non-null literal, a typed literal, or an array or cast of those.
fn is_value(expr: &Expr) -> bool {
    match strip(expr) {
        Expr::Value(value) => !matches!(value.value, Value::Null),
        Expr::TypedString(_) => true,
        Expr::Array(array) => array.elem.iter().all(is_value),
        _ => false,
    }
}

/// Removes parentheses and casts to `uuid`, which keep the key's value.
fn strip_key(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => strip_key(inner),
        Expr::Cast {
            expr,
            data_type: DataType::Uuid,
            ..
        } => strip_key(expr),
        other => other,
    }
}

/// How Postgres folds a name: an unquoted name is lower case, a quoted one
/// is kept as written.
fn ident_name(ident: &Ident) -> String {
    match ident.quote_style {
        Some(_) => ident.value.clone(),
        None => ident.value.to_lowercase(),
    }
}

/// True when `ident` names the key column.
fn is_key(ident: &Ident) -> bool {
    ident_name(ident) == KEY
}

/// True when a one-part name names the key column.
fn names_key(name: &ObjectName) -> bool {
    matches!(name.0.as_slice(), [part] if part.as_ident().is_some_and(is_key))
}

/// The name a column reference gives its output column.
fn column_name(expr: &Expr) -> Option<&Ident> {
    match expr {
        Expr::Identifier(ident) => Some(ident),
        Expr::CompoundIdentifier(parts) => parts.last(),
        _ => None,
    }
}

/// If `expr` is a `community_id` column reference, or a cast of one to
/// `uuid`, returns its qualifier.
fn key_column(expr: &Expr) -> Option<Option<String>> {
    match strip_key(expr) {
        Expr::Identifier(ident) if is_key(ident) => Some(None),
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 && is_key(&parts[parts.len() - 1]) => {
            Some(Some(ident_name(&parts[parts.len() - 2])))
        }
        _ => None,
    }
}

/// The key columns of an `IN` or `= ANY` left side: each one's position,
/// the tuple width (`None` for a single column) and the column.
fn keys(expr: &Expr) -> Vec<(usize, Option<usize>, &Expr)> {
    match strip_key(expr) {
        Expr::Tuple(items) => items
            .iter()
            .enumerate()
            .filter(|(_, item)| key_column(item).is_some())
            .map(|(index, item)| (index, Some(items.len()), item))
            .collect(),
        single if key_column(single).is_some() => vec![(0, None, single)],
        _ => Vec::new(),
    }
}

/// The last dotted part of a name, lowercase and unquoted.
fn last_name(name: &impl std::fmt::Display) -> String {
    let name = name.to_string();
    name.rsplit('.')
        .next()
        .unwrap_or(&name)
        .trim_matches('"')
        .to_lowercase()
}

/// The table that a misparsed Postgres `ONLY events` or `ONLY (events)`
/// names (see [`Checker::add_factor`]).
fn only_table(
    name: &ObjectName,
    alias: Option<&TableAlias>,
    args: Option<&TableFunctionArgs>,
) -> Option<String> {
    let [part] = name.0.as_slice() else {
        return None;
    };
    let ident = part.as_ident()?;
    if ident.quote_style.is_some() || !ident.value.eq_ignore_ascii_case("only") {
        return None;
    }
    match (alias, args) {
        (Some(alias), None) if alias.columns.is_empty() => Some(ident_name(&alias.name)),
        (None, Some(args)) => match args.args.as_slice() {
            [FunctionArg::Unnamed(FunctionArgExpr::Expr(table))] => match table {
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => Some(last_name(table)),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn factor_alias(factor: &TableFactor) -> Option<String> {
    let alias = match factor {
        TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. } => alias.as_ref(),
        _ => None,
    }?;
    Some(ident_name(&alias.name))
}

/// The outermost subqueries in `node`, leaving out derived tables (their
/// bodies are checked as `FROM` items).
fn subqueries(node: &impl Visit) -> Vec<Query> {
    #[derive(Default)]
    struct Subqueries {
        found: Vec<Query>,
        depth: usize,
        skip_next: bool,
    }
    impl Visitor for Subqueries {
        type Break = ();

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            if self.depth == 0 && matches!(factor, TableFactor::Derived { .. }) {
                self.skip_next = true;
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            if self.depth == 0 && !std::mem::take(&mut self.skip_next) {
                self.found.push(query.clone());
            }
            self.depth += 1;
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
    }
    let mut collector = Subqueries::default();
    let _ = node.visit(&mut collector);
    collector.found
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

    fn filtered(cases: &[&str]) {
        for sql in cases {
            assert_eq!(verdict(sql), Verdict::Filtered, "{sql}");
        }
    }

    #[test]
    fn normalize_rewrites_postgres_forms_the_parser_rejects() {
        assert_eq!(
            normalize("SELECT id FROM events FOR NO KEY UPDATE"),
            "SELECT id FROM events FOR UPDATE"
        );
        assert_eq!(
            normalize("select id from events for key share"),
            "select id from events FOR SHARE"
        );
        assert_eq!(
            normalize("SELECT id FROM events r FOR UPDATE OF r SKIP LOCKED LIMIT 1"),
            "SELECT id FROM events r LIMIT 1 FOR UPDATE OF r SKIP LOCKED"
        );
        // A conflict target keeps its plain columns and drops expressions
        // and the index predicate.
        assert_eq!(
            normalize(
                "INSERT INTO t (a) VALUES ($1) ON CONFLICT ((lower(a))) WHERE b IS NULL DO NOTHING"
            ),
            "INSERT INTO t (a) VALUES ($1) ON CONFLICT DO NOTHING"
        );
        assert_eq!(
            normalize(
                "INSERT INTO t (a) VALUES (1) ON CONFLICT (community_id, (DOx(b))) \
                 WHERE deleted_at IS NULL DO UPDATE SET a = 1"
            ),
            "INSERT INTO t (a) VALUES (1) ON CONFLICT (community_id) DO UPDATE SET a = 1"
        );
        let plain = "SELECT community_id FROM events WHERE community_id = $1 LIMIT 1";
        assert_eq!(normalize(plain), plain);
    }

    #[test]
    fn text_that_parses_is_not_normalized() {
        // Normalizing first would rewrite these string literals.
        for (sql, literal) in [
            (
                "SELECT 'FOR NO KEY UPDATE' FROM events WHERE community_id = $1",
                "'FOR NO KEY UPDATE'",
            ),
            (
                "SELECT 'ON CONFLICT (a, (b)) WHERE c DO' FROM events WHERE community_id = $1",
                "'ON CONFLICT (a, (b)) WHERE c DO'",
            ),
        ] {
            let statements = parse(sql).expect("parses");
            assert!(statements[0].to_string().contains(literal), "{sql}");
            assert_eq!(verdict(sql), Verdict::Filtered, "{sql}");
        }
        // When the text needs normalizing, strings, quoted names and
        // comments are left alone.
        assert_eq!(
            normalize(
                "SELECT 'FOR NO KEY UPDATE', \"ON CONFLICT (a\" FROM events -- FOR KEY SHARE\n\
                 WHERE community_id = $1 FOR NO KEY UPDATE"
            ),
            "SELECT 'FOR NO KEY UPDATE', \"ON CONFLICT (a\" FROM events  \
             WHERE community_id = $1 FOR UPDATE"
        );
    }

    #[test]
    fn normalized_statements_are_checked() {
        filtered(&[
            "SELECT id FROM events WHERE community_id = $1 FOR NO KEY UPDATE SKIP LOCKED LIMIT $2",
            "INSERT INTO events (community_id, id) VALUES ($1, $2) \
             ON CONFLICT (community_id, id) WHERE deleted_at IS NULL DO NOTHING",
            "INSERT INTO events (community_id, id) VALUES ($1, $2) \
             ON CONFLICT (community_id, (lower(id))) WHERE deleted_at IS NULL DO UPDATE SET id = $2",
        ]);
        assert_eq!(
            unfiltered("SELECT id FROM events WHERE id = $1 FOR UPDATE SKIP LOCKED LIMIT 1"),
            ["events"]
        );
    }

    #[test]
    fn a_filtered_read_passes() {
        filtered(&[
            "SELECT id FROM events WHERE community_id = $1 AND id = $2",
            "SELECT id FROM events e WHERE e.community_id = $1::uuid",
            "select id from events where community_id = 'c1'",
        ]);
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
    fn a_key_under_or_or_not_does_not_count() {
        for sql in [
            "SELECT id FROM events WHERE community_id = $1 OR id = $2",
            "SELECT id FROM events WHERE NOT (community_id = $1)",
            "SELECT id FROM events WHERE community_id NOT IN ($1)",
        ] {
            assert_eq!(unfiltered(sql), ["events"], "{sql}");
        }
    }

    #[test]
    fn only_values_and_proven_keys_anchor() {
        filtered(&[
            "SELECT id FROM events WHERE community_id IN ($1, $2)",
            "SELECT id FROM events WHERE community_id = ANY($1)",
            "SELECT id FROM events WHERE community_id = ANY(ARRAY[$1, $2])",
            "SELECT id FROM events WHERE community_id IN \
             (SELECT community_id FROM channels WHERE community_id = $1)",
            "SELECT id FROM events WHERE community_id = \
             (SELECT community_id FROM channels WHERE community_id = $1 AND id = $2)",
            "SELECT id FROM events WHERE (community_id, id) IN (($1, $2))",
            "SELECT id FROM events WHERE (community_id, id) = ($1, $2)",
            "SELECT id FROM events WHERE community_id IS NOT DISTINCT FROM $1",
        ]);
        for sql in [
            "SELECT id FROM events e WHERE e.community_id = e.community_id + 0",
            "SELECT id FROM events e WHERE e.community_id = coalesce(e.community_id, $1)",
            "SELECT id FROM events e WHERE e.community_id = e.id",
            "SELECT id FROM events e WHERE e.community_id = NULL",
            "SELECT id FROM events e WHERE e.community_id IN ($1, e.id)",
            "SELECT id FROM events e WHERE e.community_id = ANY(e.tags)",
            "SELECT id FROM events e WHERE (e.community_id, e.id) IN ((e.id, $1))",
            "SELECT id FROM events e WHERE e.community_id IN (SELECT o.community_id FROM other o)",
            "SELECT id FROM events e WHERE e.community_id = (SELECT id FROM other WHERE id = $1)",
        ] {
            assert_eq!(unfiltered(sql), ["events AS e"], "{sql}");
        }
    }

    #[test]
    fn an_inner_join_on_the_key_carries_the_anchor() {
        filtered(&[
            "SELECT e.id FROM events e JOIN channels c \
             ON c.community_id = e.community_id AND c.id = e.channel_id \
             WHERE e.community_id = $1",
            "SELECT e.id FROM events e JOIN channels c USING (community_id) \
             WHERE c.community_id = $1",
            "SELECT e.id FROM events e, channels c \
             WHERE c.community_id = e.community_id AND e.community_id = $1",
        ]);
        assert_eq!(
            unfiltered(
                "SELECT e.id FROM events e JOIN channels c ON c.id = e.channel_id \
                 WHERE e.community_id = $1"
            ),
            ["channels AS c"]
        );
    }

    #[test]
    fn using_links_only_its_own_join_chain() {
        assert_eq!(
            unfiltered(
                "SELECT 1 FROM channels c, events e JOIN reactions r USING (community_id) \
                 WHERE c.community_id = $1"
            ),
            ["events AS e", "reactions AS r"]
        );
    }

    #[test]
    fn an_outer_join_anchors_only_the_side_it_filters() {
        filtered(&[
            "SELECT e.id FROM events e LEFT JOIN reactions r \
             ON r.community_id = e.community_id AND r.event_id = e.id \
             WHERE e.community_id = $1",
            "SELECT e.id FROM events e LEFT JOIN reactions r ON r.community_id = $1 \
             WHERE e.community_id = $1",
            "SELECT e.id FROM reactions r RIGHT JOIN events e \
             ON r.community_id = e.community_id WHERE e.community_id = $1",
            "SELECT e.id FROM events e LEFT JOIN reactions r USING (community_id) \
             WHERE e.community_id = $1",
        ]);
        // ON filters only the nullable side, so it cannot anchor the
        // preserved side, and a key does not flow back to it.
        assert_eq!(
            unfiltered(
                "SELECT 1 FROM events e LEFT JOIN reactions r \
                 ON e.community_id = $1 AND r.community_id = e.community_id"
            ),
            ["events AS e", "reactions AS r"]
        );
        assert_eq!(
            unfiltered(
                "SELECT 1 FROM events e LEFT JOIN reactions r \
                 ON r.community_id = $1 AND r.community_id = e.community_id"
            ),
            ["events AS e"]
        );
        assert_eq!(
            unfiltered(
                "SELECT 1 FROM events e FULL JOIN reactions r \
                 ON r.community_id = e.community_id AND e.community_id = $1"
            ),
            ["events AS e", "reactions AS r"]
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
        assert_eq!(
            unfiltered("SELECT e.id FROM events e JOIN other o ON e.community_id = o.community_id"),
            ["events AS e"]
        );
    }

    #[test]
    fn a_correlated_subquery_needs_an_anchored_outer_key() {
        filtered(&[
            "SELECT e.id FROM events e WHERE e.community_id = $1 AND EXISTS \
             (SELECT 1 FROM reactions r WHERE r.community_id = e.community_id \
             AND r.event_id = e.id)",
        ]);
        assert_eq!(
            unfiltered(
                "SELECT e.id FROM events e WHERE e.community_id = $1 AND EXISTS \
                 (SELECT 1 FROM reactions r WHERE r.event_id = e.id)"
            ),
            ["reactions AS r"]
        );
        // The outer column must be a key, of an anchored relation.
        for sql in [
            "SELECT 1 FROM communities c WHERE EXISTS \
             (SELECT 1 FROM reactions r WHERE r.community_id = c.id)",
            "SELECT 1 FROM other o WHERE EXISTS \
             (SELECT 1 FROM reactions r WHERE r.community_id = o.community_id)",
        ] {
            assert_eq!(unfiltered(sql), ["reactions AS r"], "{sql}");
        }
        assert_eq!(
            unfiltered(
                "SELECT 1 FROM events o WHERE o.id = $1 AND EXISTS \
                 (SELECT 1 FROM reactions r WHERE r.community_id = o.community_id)"
            ),
            ["events AS o", "reactions AS r"]
        );
    }

    #[test]
    fn a_cte_or_derived_table_anchors_only_with_a_proven_key() {
        filtered(&[
            "WITH picked AS (SELECT community_id, id FROM events WHERE community_id = $1) \
             SELECT r.id FROM picked p JOIN reactions r \
             ON r.community_id = p.community_id AND r.event_id = p.id",
            "WITH picked AS (SELECT community_id FROM events WHERE community_id = $1 \
             UNION SELECT $1) \
             SELECT r.id FROM picked p JOIN reactions r ON r.community_id = p.community_id",
            "SELECT r.id FROM (SELECT * FROM events WHERE community_id = $1) p \
             JOIN reactions r ON r.community_id = p.community_id",
            "WITH gone AS (DELETE FROM events WHERE community_id = $1 RETURNING community_id, id) \
             DELETE FROM reactions r USING gone g \
             WHERE r.community_id = g.community_id AND r.event_id = g.id",
        ]);
        for sql in [
            // The key comes from another source.
            "WITH picked AS (SELECT o.community_id, e.id FROM events e, other o \
             WHERE e.community_id = $1) \
             SELECT r.id FROM picked p JOIN reactions r ON r.community_id = p.community_id",
            // One branch does not prove it.
            "WITH picked AS (SELECT community_id FROM events WHERE community_id = $1 \
             UNION SELECT community_id FROM other) \
             SELECT r.id FROM picked p JOIN reactions r ON r.community_id = p.community_id",
            // A column list renames another column to the key.
            "WITH picked (x, community_id) AS \
             (SELECT community_id, id FROM events WHERE community_id = $1) \
             SELECT r.id FROM picked p JOIN reactions r ON r.community_id = p.community_id",
            "SELECT r.id FROM (SELECT id AS community_id FROM events WHERE community_id = $1) p \
             JOIN reactions r ON r.community_id = p.community_id",
        ] {
            assert_eq!(unfiltered(sql), ["reactions AS r"], "{sql}");
        }
    }

    #[test]
    fn a_lateral_body_sees_the_relations_before_it() {
        filtered(&["SELECT 1 FROM channel_members cm CROSS JOIN LATERAL \
             (SELECT c.id FROM channels c WHERE c.community_id = cm.community_id LIMIT 2) c \
             WHERE cm.community_id = $1"]);
        assert_eq!(
            unfiltered(
                "SELECT 1 FROM channel_members cm CROSS JOIN LATERAL \
                 (SELECT c.id FROM channels c WHERE c.community_id = cm.community_id) c \
                 WHERE cm.pubkey = $1"
            ),
            ["channels AS c", "channel_members AS cm"]
        );
    }

    #[test]
    fn cte_bodies_are_checked_with_their_own_scope() {
        assert_eq!(
            unfiltered(
                "WITH picked AS (SELECT community_id, id FROM events WHERE id = $1) \
                 SELECT id FROM picked"
            ),
            ["events"]
        );
        // A CTE does not see itself: this body reads the base table.
        assert_eq!(
            unfiltered("WITH events AS (SELECT * FROM events) SELECT * FROM events"),
            ["events"]
        );
        assert_eq!(
            unfiltered(
                "WITH x AS (UPDATE events SET kind = 1 WHERE id = $1 RETURNING id) SELECT * FROM x"
            ),
            ["events"]
        );
    }

    #[test]
    fn wildcard_branches_of_a_union_prove_no_key() {
        // `*` over different sources can put another column where the
        // key is.
        assert_eq!(
            unfiltered(
                "WITH p AS (SELECT * FROM events WHERE community_id = $1 \
                 UNION SELECT * FROM events WHERE community_id = $1) \
                 SELECT r.id FROM p JOIN reactions r ON r.community_id = p.community_id"
            ),
            ["reactions AS r"]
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
        filtered(&[
            "UPDATE events SET kind = 1 WHERE community_id = $1 AND id = $2",
            "DELETE FROM reactions WHERE community_id = $1 AND event_id = $2",
        ]);
        assert_eq!(
            unfiltered("UPDATE events SET kind = 1 WHERE id = $1"),
            ["events"]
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
        assert_eq!(
            unfiltered(
                "UPDATE events SET kind = 1 WHERE community_id = $1 AND id IN \
                 (SELECT event_id FROM reactions WHERE event_id = $2)"
            ),
            ["reactions"]
        );
    }

    #[test]
    fn only_names_its_table() {
        filtered(&[
            "SELECT id FROM ONLY events WHERE community_id = $1",
            "DELETE FROM ONLY events WHERE community_id = $1 AND id = $2",
            "UPDATE ONLY events SET kind = 1 WHERE community_id = $1",
        ]);
        for sql in [
            "SELECT id FROM ONLY events WHERE id = $1",
            "SELECT id FROM only (events) WHERE id = $1",
            "DELETE FROM ONLY events WHERE id = $1",
            "UPDATE ONLY events SET kind = 1 WHERE id = $1",
            // ONLY never reads a CTE.
            "WITH events AS (SELECT id FROM events WHERE community_id = $1) \
             SELECT id FROM ONLY events",
        ] {
            assert_eq!(unfiltered(sql), ["events"], "{sql}");
        }
        // A table that is really named `only` is still just a table.
        filtered(&["SELECT id FROM \"only\" events WHERE id = $1"]);
    }

    #[test]
    fn a_dml_target_is_never_a_cte() {
        let cte = "WITH events AS (SELECT id FROM channels WHERE community_id = $1)";
        assert_eq!(
            unfiltered(&format!("{cte} DELETE FROM events WHERE id = $2")),
            ["events"]
        );
        assert_eq!(
            unfiltered(&format!("{cte} UPDATE events SET kind = 1 WHERE id = $2")),
            ["events"]
        );
        // A USING item can still read the CTE.
        filtered(&[
            "WITH gone AS (SELECT community_id, id FROM events WHERE community_id = $1) \
             DELETE FROM reactions r USING gone g \
             WHERE r.community_id = g.community_id AND r.event_id = g.id",
        ]);
    }

    #[test]
    fn inserts_must_list_and_prove_the_key() {
        filtered(&[
            "INSERT INTO reactions (community_id, event_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            "INSERT INTO reactions (community_id, event_id) \
             SELECT e.community_id, e.id FROM events e WHERE e.community_id = $1",
            "INSERT INTO reactions (event_id, community_id) SELECT id, $1 FROM other",
        ]);
        assert_eq!(
            unfiltered("INSERT INTO reactions (event_id) VALUES ($1)"),
            ["reactions (INSERT does not list community_id)"]
        );
        assert_eq!(
            unfiltered("INSERT INTO reactions VALUES ($1, $2)"),
            ["reactions (INSERT does not list community_id)"]
        );
        assert_eq!(
            unfiltered(
                "INSERT INTO reactions (community_id, event_id) SELECT o.community_id, $1 FROM other o"
            ),
            ["reactions (INSERT does not prove the community_id it writes)"]
        );
        assert_eq!(
            unfiltered(
                "INSERT INTO reactions (community_id, event_id) \
                 SELECT community_id, id FROM events WHERE id = $1"
            ),
            [
                "events",
                "reactions (INSERT does not prove the community_id it writes)"
            ]
        );
    }

    #[test]
    fn an_upsert_must_name_the_key_in_its_conflict_target() {
        filtered(&[
            "INSERT INTO reactions (community_id, event_id) VALUES ($1, $2) \
             ON CONFLICT (community_id, event_id) DO UPDATE SET event_id = EXCLUDED.event_id",
        ]);
        for sql in [
            "INSERT INTO reactions (community_id, event_id) VALUES ($1, $2) \
             ON CONFLICT (event_id) DO UPDATE SET event_id = EXCLUDED.event_id",
            "INSERT INTO reactions (community_id, event_id) VALUES ($1, $2) \
             ON CONFLICT ON CONSTRAINT reactions_pkey DO UPDATE SET event_id = $2",
            "INSERT INTO reactions (community_id, event_id) VALUES ($1, $2) \
             ON CONFLICT ((lower(event_id))) DO UPDATE SET event_id = $2",
        ] {
            assert_eq!(
                unfiltered(sql),
                ["reactions (ON CONFLICT DO UPDATE target does not include community_id)"],
                "{sql}"
            );
        }
    }

    #[test]
    fn other_statement_kinds_fail_on_tenant_tables() {
        assert_eq!(
            unfiltered("TRUNCATE events"),
            ["events (TRUNCATE is not checked)"]
        );
        assert_eq!(
            unfiltered(
                "MERGE INTO events e USING other o ON e.id = o.id \
                 WHEN MATCHED THEN UPDATE SET kind = 1"
            ),
            ["events (MERGE is not checked)"]
        );
        filtered(&["TRUNCATE other", "SET LOCAL statement_timeout = 1000"]);
    }

    #[test]
    fn copy_and_explain_are_checked() {
        assert_eq!(
            unfiltered("COPY events TO STDOUT"),
            ["events (COPY is not checked)"]
        );
        assert_eq!(unfiltered("EXPLAIN SELECT id FROM events"), ["events"]);
        filtered(&[
            "COPY other TO STDOUT",
            "EXPLAIN SELECT id FROM events WHERE community_id = $1",
        ]);
    }

    #[test]
    fn table_reads_a_cte_only_by_its_bare_name() {
        let cte = "WITH events AS (SELECT id FROM events WHERE community_id = $1)";
        filtered(&[&format!("{cte} TABLE events")]);
        assert_eq!(
            unfiltered(&format!("{cte} TABLE public.events")),
            ["events"]
        );
    }

    #[test]
    fn the_key_must_be_the_real_column() {
        filtered(&[
            "SELECT id FROM events e WHERE e.community_id::uuid = $1",
            "SELECT id FROM events WHERE \"community_id\" = $1",
            "SELECT c.id FROM channels AS c WHERE c.community_id = $1",
        ]);
        // channels' first column is its id: the column list names it
        // community_id.
        assert_eq!(
            unfiltered("SELECT c.x FROM channels AS c(community_id, x) WHERE c.community_id = $1"),
            ["channels AS c"]
        );
        for sql in [
            "SELECT id FROM events e WHERE e.community_id::varchar(4) = $1",
            "SELECT id FROM events e WHERE CAST(e.community_id AS text) = $1",
            "SELECT id FROM events e WHERE e.\"Community_ID\" = $1",
            "SELECT id FROM events e WHERE e.community_id::text IN ($1)",
            "SELECT id FROM events e WHERE e.community_id::text = ANY($1)",
        ] {
            assert_eq!(unfiltered(sql), ["events AS e"], "{sql}");
        }
        // A CTE reference with a column list cannot carry the key either.
        assert_eq!(
            unfiltered(
                "WITH p AS (SELECT community_id, id FROM events WHERE community_id = $1) \
                 SELECT 1 FROM p AS q(community_id) JOIN reactions r \
                 ON r.community_id = q.community_id"
            ),
            ["reactions AS r"]
        );
    }

    #[test]
    fn nested_proofs_are_bounded() {
        let visits = |levels: usize| {
            let mut sql = "$1".to_owned();
            for _ in 0..levels {
                sql = format!("(SELECT community_id FROM events WHERE community_id = {sql})");
            }
            let sql = format!("SELECT id FROM events WHERE community_id = {sql}");
            let statements = parse(&sql).expect("parses");
            let tenant = tenant();
            let mut checker = Checker::new(&tenant);
            checker.statement(&statements[0], &Env::default());
            (checker.visits, checker.missing.is_empty())
        };
        let runs: Vec<(usize, bool)> = (6..=9).map(visits).collect();
        // Each level adds the same work: its own check and a bounded proof.
        // Without the proof bound, each level's proof is one level longer.
        let added: Vec<usize> = runs.windows(2).map(|pair| pair[1].0 - pair[0].0).collect();
        assert!(added.windows(2).all(|pair| pair[0] == pair[1]), "{added:?}");
        // Proofs deeper than the bound fail closed.
        assert!(runs.iter().all(|(_, filtered)| !filtered));
        // A statement nested past the depth limit fails.
        let mut sql = "SELECT 1".to_owned();
        for _ in 0..MAX_QUERY_DEPTH + 2 {
            sql = format!("SELECT ({sql})");
        }
        assert_eq!(
            unfiltered(&sql),
            [format!("query nested deeper than {MAX_QUERY_DEPTH} levels")]
        );
    }

    #[test]
    fn tables_outside_the_tenant_set_are_ignored() {
        filtered(&["SELECT id FROM communities WHERE host = $1"]);
    }

    #[test]
    fn unparseable_text_is_reported() {
        assert!(matches!(
            verdict("SELECT id FROM events WHERE {predicate}"),
            Verdict::Unparsed(_)
        ));
    }
}
