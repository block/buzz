//! A small SQL reader and the text helpers the lint rules share.
//!
//! This is not a SQL parser. It reads the way the rules need: comments are
//! whitespace, quoted text is data, and dollar-quoted bodies are SQL.

use std::collections::BTreeSet;

/// `sql` with each `--` line comment removed.
pub fn strip_sql_comments(sql: &str) -> String {
    sql.lines()
        .map(|line| line.split_once("--").map_or(line, |(before, _)| before))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `sql` without line comments, with whitespace collapsed and in lower case.
pub fn normalize_sql(sql: &str) -> String {
    strip_sql_comments(sql)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// The top-level statements of `sql`, split on `;` outside quotes and parentheses.
pub fn split_sql_statements(sql: &str) -> Vec<String> {
    let sql = strip_sql_comments(sql);
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut start = 0usize;
    let mut idx = 0usize;
    let mut in_single_quote = false;
    let mut in_dollar_quote = false;

    while idx < bytes.len() {
        match bytes[idx] {
            b'\'' if !in_dollar_quote => {
                in_single_quote = !in_single_quote;
                idx += 1;
            }
            b'$' if !in_single_quote && idx + 1 < bytes.len() && bytes[idx + 1] == b'$' => {
                in_dollar_quote = !in_dollar_quote;
                idx += 2;
            }
            b';' if !in_single_quote && !in_dollar_quote => {
                let statement = sql[start..idx].trim();
                if !statement.is_empty() {
                    statements.push(statement.to_owned());
                }
                start = idx + 1;
                idx += 1;
            }
            _ => idx += 1,
        }
    }

    let tail = sql[start..].trim();
    if !tail.is_empty() {
        statements.push(tail.to_owned());
    }

    statements
}

/// The byte index of the `)` that closes the `(` at `open`.
pub fn find_matching_paren(sql: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, byte) in sql.as_bytes()[open..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// The comma-separated items of `input`, ignoring commas inside parentheses.
pub fn split_top_level_csv(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    for (idx, byte) in input.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(input[start..idx].trim().to_owned());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_owned());
    }
    parts
}

/// The lower-case identifier after `keyword` in `statement`, if any.
pub fn identifier_after_keyword(statement: &str, keyword: &str) -> Option<String> {
    let lower = statement.to_ascii_lowercase();
    let keyword_pos = lower.find(keyword)?;
    let mut remainder = statement[keyword_pos + keyword.len()..].trim_start();
    for prefix in ["if not exists", "if exists", "only"] {
        if remainder.to_ascii_lowercase().starts_with(prefix) {
            remainder = remainder[prefix.len()..].trim_start();
        }
    }

    let identifier = remainder
        .split(|ch: char| ch.is_whitespace() || ch == '(')
        .next()?
        .trim_matches('"')
        .rsplit('.')
        .next()?
        .trim_matches('"')
        .to_ascii_lowercase();
    (!identifier.is_empty()).then_some(identifier)
}

pub(crate) fn first_parenthesized_columns(input: &str) -> Vec<String> {
    let Some(open) = input.find('(') else {
        return Vec::new();
    };
    let Some(close) = find_matching_paren(input, open) else {
        return Vec::new();
    };

    split_top_level_csv(&input[open + 1..close])
        .into_iter()
        .filter_map(|column| {
            let name = column
                .trim()
                .trim_matches('"')
                .split_whitespace()
                .next()?
                .trim_matches('"')
                .to_ascii_lowercase();
            (!name.is_empty()).then_some(name)
        })
        .collect()
}

/// The column name a table-body item defines, or `None` for a table constraint.
pub fn column_definition_name(definition: &str) -> Option<String> {
    let trimmed = definition.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("constraint ")
        || lower.starts_with("primary key")
        || lower.starts_with("foreign key")
        || lower.starts_with("unique")
        || lower.starts_with("check ")
        || lower.starts_with("exclude ")
    {
        return None;
    }

    let name = trimmed
        .split_whitespace()
        .next()?
        .trim_matches('"')
        .to_ascii_lowercase();
    (!name.is_empty()).then_some(name)
}

/// The table name and body items of a `CREATE TABLE` statement.
pub fn create_table_body(statement: &str) -> Option<(String, Vec<String>)> {
    let table = identifier_after_keyword(statement, "create table")?;
    let open = statement.find('(')?;
    let close = find_matching_paren(statement, open)?;
    Some((table, split_top_level_csv(&statement[open + 1..close])))
}

pub(crate) fn create_table_definitions(sql: &str) -> Vec<(String, Vec<String>)> {
    split_sql_statements(sql)
        .into_iter()
        .filter_map(|statement| {
            let normalized = statement.trim_start().to_ascii_lowercase();
            if !normalized.starts_with("create table") || normalized.contains(" partition of ") {
                return None;
            }
            create_table_body(&statement)
        })
        .collect()
}

/// The names of the tables `sql` creates, excluding partitions.
pub fn create_tables(sql: &str) -> BTreeSet<String> {
    create_table_definitions(sql)
        .into_iter()
        .map(|(table, _)| table)
        .collect()
}

pub(crate) fn table_has_not_null_community_id(definitions: &[String]) -> bool {
    definitions.iter().any(|definition| {
        column_definition_name(definition).as_deref() == Some("community_id")
            && normalize_sql(definition).contains("not null")
    })
}

/// The words of `sql` as `(line, WORD)`, read the way PostgreSQL reads
/// them. `--` and nested `/* */` comments are whitespace. Quoted
/// identifiers and string literals are data, except a literal passed to
/// `EXECUTE` or `format(`, which is SQL. Dollar-quoted bodies, such as a
/// `DO` block, are SQL. Each `;` is a word too, and the words of a nested
/// body sit between [`BODY_START`] and [`BODY_END`], so a check can find
/// where a statement ends and tell top-level SQL from a `DO` block.
pub(crate) fn sql_words(sql: &str, first_line: usize) -> Vec<(usize, String)> {
    let chars: Vec<char> = sql.chars().collect();
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut words: Vec<(usize, String)> = Vec::new();
    let mut line = first_line;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c == '-' && next == Some('-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                match (chars[i], chars.get(i + 1)) {
                    ('/', Some('*')) => {
                        depth += 1;
                        i += 2;
                    }
                    ('*', Some('/')) => {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    }
                    (ch, _) => {
                        line += usize::from(ch == '\n');
                        i += 1;
                    }
                }
            }
        } else if c == '\'' || c == '"' {
            // `E'...'` strings take backslash escapes.
            let escapes = c == '\''
                && i > 0
                && chars[i - 1].eq_ignore_ascii_case(&'e')
                && words.last().is_some_and(|(_, word)| word == "E");
            if escapes {
                words.pop();
            }
            let start_line = line;
            let mut body = String::new();
            i += 1;
            while i < chars.len() {
                let ch = chars[i];
                line += usize::from(ch == '\n');
                if escapes && ch == '\\' {
                    body.extend(chars.get(i + 1));
                    i += 2;
                } else if ch == c && chars.get(i + 1) == Some(&c) {
                    body.push(c);
                    i += 2;
                } else if ch == c {
                    i += 1;
                    break;
                } else {
                    body.push(ch);
                    i += 1;
                }
            }
            let runs_as_sql = c == '\''
                && words
                    .last()
                    .is_some_and(|(_, word)| word == "EXECUTE" || word == "FORMAT");
            if runs_as_sql {
                words.push((start_line, BODY_START.to_owned()));
                words.extend(sql_words(&body, start_line));
                words.push((line, BODY_END.to_owned()));
            }
        } else if c == '$' {
            // A `$tag$ ... $tag$` body is read as SQL on its own, so a
            // stray quote inside it cannot hide the rest of the file.
            let end = chars[i + 1..]
                .iter()
                .position(|&ch| !is_word(ch))
                .map_or(chars.len(), |offset| i + 1 + offset);
            if chars.get(end) == Some(&'$') {
                let delimiter = &chars[i..=end];
                let body_start = end + 1;
                let body_end = (body_start..chars.len())
                    .find(|&j| chars[j..].starts_with(delimiter))
                    .unwrap_or(chars.len());
                let body: String = chars[body_start..body_end].iter().collect();
                words.push((line, BODY_START.to_owned()));
                words.extend(sql_words(&body, line));
                line += body.matches('\n').count();
                words.push((line, BODY_END.to_owned()));
                i = (body_end + delimiter.len()).min(chars.len());
            } else {
                i += 1;
            }
        } else if is_word(c) {
            let start = i;
            while i < chars.len() && is_word(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            words.push((line, word.to_ascii_uppercase()));
        } else {
            if c == ';' {
                words.push((line, ";".to_owned()));
            }
            i += 1;
        }
    }
    words
}

/// The [`sql_words`] marker before the words of a dollar-quoted body or
/// an `EXECUTE` string.
pub(crate) const BODY_START: &str = "$(";
/// The [`sql_words`] marker after them.
pub(crate) const BODY_END: &str = "$)";
