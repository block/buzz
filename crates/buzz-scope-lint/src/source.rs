//! Finds the SQL a crate sends: string literals, `include_str!` files and the
//! call sites that build SQL at run time.
//!
//! The walk starts at `src/lib.rs` and follows `mod` declarations, so it sees
//! exactly the production modules. Items behind `#[cfg(test)]` (or a `cfg`
//! that needs `test`) are skipped, together with any module file they
//! declare.
//!
//! A `sqlx` query call counts only by its full path (`sqlx::query(…)`), so
//! a `use` that imports one of those functions fails. Comments inside
//! skipped test code are not read.
//!
//! A string literal is SQL when it is the text argument of a `sqlx`
//! query call, or when it starts with a statement keyword (after comments
//! and opening parentheses) and either the keyword is upper case or the
//! text parses as SQL. A `const` passed by name to a `sqlx` query call is
//! SQL too, whatever its text looks like.
//!
//! The text argument of a `sqlx` query call (or of `AssertSqlSafe` in one) is
//! SQL as a whole when the walk can resolve it to static text: a literal, an
//! `include_str!` file, a `concat!` or `format!` of static parts, a call of a
//! crate-local `macro_rules!` macro, a `const` or `static` of one of those
//! (the one with that name in the file, and no `use … as` gives an item
//! that name), a `let` that is not `mut` and is bound once in the function,
//! or an `if` or `match` whose branches are all one of those (or `return`). The `expand` module
//! lists what joins. The walk still visits the argument, so a query run inside
//! it is found too. Any other argument (a function call, a field, a
//! parameter) is a dynamic site.
//!
//! A `concat!`, `format!` or local macro call that joins to static text is one
//! statement, checked as a whole where it is written; the literals inside it
//! are not statements of their own. The body of a `macro_rules!` macro is a
//! template, not SQL: its text is checked where a call expands it. A call
//! that does not expand is a dynamic site when the macro's body names SQL, or
//! when a `sqlx` call sends it. A `concat!` with a part that does not join
//! is a dynamic site when it is the text of a `sqlx` query call or its first
//! part looks like SQL.
//!
//! The walk runs twice, so a name or macro may be declared after, or in
//! another module than, the statement that uses it.
//!
//! The walk also records every string literal, `include_str!` file and path
//! segment it reads as a [`Mention`], whether or not it is SQL, for guards
//! that ask which production code names a table.
//!
//! A function whose first statement is `scope.fleet_key()?;`, on a parameter
//! of type `Scope` and with no attributes, has declared `Scope::Fleet` work,
//! so its sites are marked [`Site::fleet`].
//!
//! Text passed to `QueryBuilder::new` or `with_arguments`, and text passed
//! to `push` on a `QueryBuilder` binding (a parameter, or a `let` from
//! `QueryBuilder::new` or a method of a builder), is a fragment of a dynamic
//! statement, not a statement of its own: the `QueryBuilder` site already
//! needs a `manual` comment. A function that takes a `QueryBuilder` is a
//! site of its own.
//!
//! Only the private `static MIGRATOR` in [`MIGRATOR_HOME`] may embed or
//! build a SQLx migrator: `run_migrations` there holds the relay's
//! schema/destruction lock for the whole run, so a migrator anywhere else
//! could change the schema while a community deletion checks and drops its
//! data. Anywhere else, that file included, a `migrate!` call, a `Migrator`
//! path (its type, `Migrator::new`, `with_migrations` or a struct literal)
//! or a `use` of `sqlx::migrate` or `Migrator` is an error.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use proc_macro2::{Span, TokenStream, TokenTree};
use syn::parse::Parser as _;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ExprCall, ExprMethodCall, Item, ItemMod, LitStr, Macro, Meta, Token};

use crate::expand::{self, ConstDef, Globals, MacroDef, Texts, BLOCK_GLOB};

/// Something the lint must check or see annotated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub file: PathBuf,
    pub line: usize,
    pub kind: SiteKind,
    /// The site comes after `scope.fleet_key()?;` in its function: the
    /// store call takes `Scope::Fleet`, so it may work across communities.
    pub fleet: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteKind {
    /// SQL text the lint can parse and check.
    Sql(String),
    /// A call that builds SQL at run time: `AssertSqlSafe(…)` or a
    /// `QueryBuilder`. The lint cannot see the final text.
    Dynamic(&'static str),
}

/// A place production code names something by text: a string literal (an
/// `include_str!` file is one, at the macro's line) or a segment of a path.
///
/// Test-only items are skipped, as for sites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub file: PathBuf,
    pub line: usize,
    /// The innermost function, `const` or `static` it sits in; empty at
    /// module level.
    pub item: String,
    /// The literal's text, or the path segment's identifier.
    pub text: String,
}

impl Mention {
    /// True when `word` appears in the text as a whole identifier, so
    /// `list_relay_operators` does not name `relay_operators`.
    pub fn names(&self, word: &str) -> bool {
        let part_of_name = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        self.text.match_indices(word).any(|(at, _)| {
            !part_of_name(self.text[..at].chars().next_back())
                && !part_of_name(self.text[at + word.len()..].chars().next())
        })
    }
}

/// A `// scope-lint: <mark>: <reason>` comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub file: PathBuf,
    pub line: usize,
    pub mark: Mark,
    pub reason: String,
    /// The last line the annotation covers (see [`covers`](Self::covers)).
    pub end_line: usize,
    /// The annotation sits inside a block or above a function (any item but
    /// a `const`, `static` or macro). A `manual` one then covers only SQL
    /// the lint cannot check, and only the first dynamic site after it.
    pub narrow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mark {
    /// The author checked by hand that SQL the lint cannot check filters
    /// on the community key.
    Manual,
    /// The statement works across communities by design.
    Fleet,
    /// The statement reads active `channel_members` rows for something other
    /// than read access (rosters, write authority, DMs), so `writer` rows
    /// belong in it. See [`crate::reads_membership_for_access`].
    Roster,
}

impl Mark {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "manual" => Some(Self::Manual),
            "fleet" => Some(Self::Fleet),
            "roster" => Some(Self::Roster),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Fleet => "fleet",
            Self::Roster => "roster",
        }
    }
}

impl Annotation {
    /// An annotation covers the lines after it up to the end of the block
    /// it sits in. Outside any block (above an item at module or `impl`
    /// level) it covers the next item.
    pub fn covers(&self, site: &Site) -> bool {
        site.file == self.file && site.line > self.line && site.line <= self.end_line
    }
}

/// Everything the walk found.
#[derive(Debug, Default)]
pub struct Scan {
    pub sites: Vec<Site>,
    /// Every literal and path segment in production code (see [`Mention`]).
    pub mentions: Vec<Mention>,
    pub annotations: Vec<Annotation>,
    /// Problems with the source itself: unreadable files, malformed
    /// annotations.
    pub errors: Vec<String>,
}

/// Walks the crate whose `src/lib.rs` is at `lib`.
///
/// The walk runs twice. The first learns every `const` and `macro_rules!`
/// macro, so the second can expand a name or macro that is declared after
/// (or in another module than) the statement that uses it (see
/// the `expand` module).
pub fn scan(lib: &Path) -> Scan {
    let (_, mut globals) = walk(lib, Rc::default());
    globals.finish();
    walk(lib, Rc::new(globals)).0
}

fn walk(lib: &Path, globals: Rc<Globals>) -> (Scan, Globals) {
    let mut scan = Scan::default();
    let mut collected = Globals::default();
    let mut queue = vec![(lib.to_path_buf(), module_dir(lib), Vec::<String>::new())];
    let mut seen = BTreeSet::new();
    let mut executed = BTreeSet::new();
    let mut consts = Vec::new();
    let mut resolved = BTreeSet::new();
    let mut opaque = BTreeSet::new();
    let mut unresolved = Vec::new();
    while let Some((file, dir, module)) = queue.pop() {
        if !seen.insert(file.clone()) {
            continue;
        }
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) => {
                scan.errors
                    .push(format!("{}: cannot read: {error}", file.display()));
                continue;
            }
        };
        let parsed = match syn::parse_file(&text) {
            Ok(parsed) => parsed,
            Err(error) => {
                scan.errors
                    .push(format!("{}: cannot parse Rust: {error}", file.display()));
                continue;
            }
        };
        let mut walker = Walker {
            file: file.clone(),
            dirs: vec![dir],
            module,
            sites: Vec::new(),
            mentions: Vec::new(),
            items: Vec::new(),
            spans: Vec::new(),
            tests: Vec::new(),
            modules: Vec::new(),
            errors: Vec::new(),
            fragment: 0,
            functions: Vec::new(),
            blocks: 0,
            executed: BTreeSet::new(),
            consts: Vec::new(),
            resolved: BTreeSet::new(),
            opaque: BTreeSet::new(),
            unresolved: Vec::new(),
            in_migrator_static: false,
            globals: Rc::clone(&globals),
            collected: Globals::default(),
            quiet: 0,
            template: 0,
            forced: false,
        };
        walker.visit_file(&parsed);
        scan.annotations
            .extend(annotations(&file, &text, &walker, &mut scan.errors));
        scan.sites.extend(walker.sites);
        scan.mentions.extend(walker.mentions);
        scan.errors.extend(walker.errors);
        queue.extend(walker.modules);
        executed.extend(walker.executed);
        consts.extend(walker.consts);
        resolved.extend(walker.resolved);
        opaque.extend(walker.opaque);
        unresolved.extend(walker.unresolved);
        collected.merge(walker.collected);
    }
    // A const that a sqlx call sends is SQL, even when its text does not
    // look like it.
    for (name, site) in consts {
        if executed.contains(&name) {
            scan.sites.push(site);
        }
    }
    // A name is resolved only when every const or static with that name has
    // static text; anything else is a value the lint cannot see.
    for (name, site) in unresolved {
        if !resolved.contains(&name) || opaque.contains(&name) {
            scan.sites.push(site);
        }
    }
    scan.sites
        .sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    (scan, collected)
}

/// Where `mod x;` declared in `file` looks for `x.rs` and `x/mod.rs`.
fn module_dir(file: &Path) -> PathBuf {
    let parent = file.parent().unwrap_or(Path::new("")).to_path_buf();
    match file.file_name().and_then(|name| name.to_str()) {
        Some("lib.rs" | "main.rs" | "mod.rs") => parent,
        _ => match file.file_stem() {
            Some(stem) => parent.join(stem),
            None => parent,
        },
    }
}

/// A source range that bounds an annotation's reach.
#[derive(Debug, Clone, Copy)]
struct Range {
    /// For an item, the line of its first token after its attributes and
    /// doc comments, so a comment between those and the item is its own.
    start: usize,
    end: usize,
    /// True for `{ … }` blocks, false for items.
    block: bool,
    /// See [`Annotation::narrow`].
    narrow: bool,
}

struct Walker {
    file: PathBuf,
    /// Directories that `mod x;` resolves against, innermost last.
    dirs: Vec<PathBuf>,
    /// The module the file or inline module being visited sits in, from
    /// the crate root.
    module: Vec<String>,
    sites: Vec<Site>,
    mentions: Vec<Mention>,
    /// The names of the functions, consts and statics being visited,
    /// innermost last.
    items: Vec<String>,
    spans: Vec<Range>,
    /// The line ranges of skipped test-only items: comments there are not
    /// read.
    tests: Vec<(usize, usize)>,
    modules: Vec<(PathBuf, PathBuf, Vec<String>)>,
    errors: Vec<String>,
    /// Above zero while visiting the arguments of a `QueryBuilder` call.
    /// Text there is a fragment of a dynamic statement, which needs a
    /// `manual` comment anyway, not a statement of its own.
    fragment: usize,
    /// The functions being visited, innermost last.
    functions: Vec<Function>,
    /// How many blocks the walk is inside (a `{ }` of a function body or of
    /// any expression): an item or `use` there is not an item of the module.
    blocks: usize,
    /// Names passed as the text of a `sqlx` query call.
    executed: BTreeSet<String>,
    /// Consts whose text does not look like SQL, with the site each would
    /// be if a `sqlx` call sends it.
    consts: Vec<(String, Site)>,
    /// Consts and statics whose text is static (see [`Walker::constant`]).
    resolved: BTreeSet<String>,
    /// Consts and statics whose text is not, and names a `use … as …`
    /// gives an item: the lint does not follow a rename to its declaration.
    opaque: BTreeSet<String>,
    /// Names a `sqlx` query call sends that are not bound in the function,
    /// with the dynamic site each is unless it names a resolved const.
    unresolved: Vec<(String, Site)>,
    /// True while visiting the private `static MIGRATOR` in [`MIGRATOR_HOME`].
    in_migrator_static: bool,
    /// What the first walk learned (see [`scan`]).
    globals: Rc<Globals>,
    /// What this walk learns, for the second.
    collected: Globals,
    /// Above zero while visiting text that is part of a statement the lint
    /// joined whole, or a macro template: a literal there is a mention but
    /// not a statement of its own.
    quiet: usize,
    /// Above zero while visiting the body of a `macro_rules!` macro: an
    /// `include_str!` file there is still a statement, as no call joins it.
    template: usize,
    /// The next macro the walk cannot expand is a dynamic site: a `sqlx`
    /// call sends it.
    forced: bool,
}

/// What the lint knows about the function it is in.
pub(crate) struct Function {
    /// Its first statement is `scope.fleet_key()?;`.
    fleet: bool,
    /// The bindings in scope: the parameters, then those of each block
    /// being visited, innermost last.
    scopes: Vec<HashMap<String, Binding>>,
    /// Names bound more than once anywhere in the function (parameters,
    /// `let`s, patterns, closures): a use of one may mean any of them, so
    /// the lint does not read its value.
    rebound: HashSet<String>,
}

/// What the lint knows about a binding.
pub(crate) struct Binding {
    /// Its value is a `QueryBuilder`: `push` arguments on it are fragments.
    builder: bool,
    /// Its value as static text: only for a `let` that is not `mut` (see
    /// [`Walker::static_texts`]).
    pub(crate) texts: Option<Vec<(Span, String)>>,
}

impl Function {
    pub(crate) fn binding(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }

    /// True when `name` is bound more than once in the function.
    pub(crate) fn rebound(&self, name: &str) -> bool {
        self.rebound.contains(name)
    }

    /// True when `name` is a `QueryBuilder` at this point of the walk.
    fn is_builder(&self, name: &str) -> bool {
        self.binding(name).is_some_and(|binding| binding.builder)
    }
}

/// The site kind of a `sqlx` text argument the walk cannot resolve.
const UNRESOLVED: &str = "a sqlx argument the lint cannot resolve";

/// The `sqlx` functions that send SQL text. The walk finds them only by
/// their full `sqlx::` path, so importing one fails.
/// The one file that may embed a migrator, in its private `static MIGRATOR`.
pub const MIGRATOR_HOME: &str = "buzz-db/src/runtime/migration.rs";

const SQLX_CALLS: [&str; 7] = [
    "query",
    "query_as",
    "query_scalar",
    "query_with",
    "query_as_with",
    "query_scalar_with",
    "raw_sql",
];

impl Walker {
    fn migrator(&mut self, span: Span, what: &str) {
        if !self.in_migrator_static {
            self.errors.push(format!(
                "{}:{}: {what} outside {MIGRATOR_HOME}; run migrations only through \
                 buzz_db::migration::run_migrations, which holds the schema/destruction lock",
                self.file.display(),
                span.start().line,
            ));
        }
    }

    /// Finds `migrate!` and `Migrator` in macro tokens the walk cannot parse.
    fn migrator_tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        for (index, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => self.migrator_tokens(group.stream()),
                TokenTree::Ident(ident) if ident == "Migrator" => {
                    self.migrator(ident.span(), "a `Migrator`")
                }
                TokenTree::Ident(ident)
                    if ident == "migrate"
                        && matches!(tokens.get(index + 1), Some(TokenTree::Punct(punct)) if punct.as_char() == '!') =>
                {
                    self.migrator(ident.span(), "a `migrate!` call")
                }
                _ => {}
            }
        }
    }

    fn mention(&mut self, span: Span, text: String) {
        self.mentions.push(Mention {
            file: self.file.clone(),
            line: span.start().line,
            item: self.items.last().cloned().unwrap_or_default(),
            text,
        });
    }

    fn site(&mut self, span: Span, kind: SiteKind) {
        let site = self.make_site(span, kind);
        self.sites.push(site);
    }

    fn make_site(&self, span: Span, kind: SiteKind) -> Site {
        Site {
            file: self.file.clone(),
            line: span.start().line,
            kind,
            fleet: self.functions.last().is_some_and(|function| function.fleet),
        }
    }

    /// The text argument of a `sqlx` query call: SQL as a whole when it
    /// resolves to static text, a dynamic site when it does not.
    fn executed_text(&mut self, arg: &Expr) {
        let arg = strip_reference(arg);
        let span = syn::spanned::Spanned::span(arg);
        match arg {
            Expr::Macro(mac) if self.expandable(&mac.mac) => match self.static_texts(arg) {
                Some(texts) => {
                    self.resolved_mentions(&mac.mac, &texts);
                    for (span, text) in texts {
                        self.site(span, SiteKind::Sql(text));
                    }
                }
                None if self.is_builtin(&mac.mac, "concat") => {
                    let span = syn::spanned::Spanned::span(&mac.mac);
                    self.concat(span, mac.mac.tokens.clone(), true);
                }
                None => {
                    // The walk reports a macro it cannot expand.
                    self.forced = true;
                    self.visit_expr(arg);
                    self.forced = false;
                }
            },
            Expr::Path(path) => {
                let Some(last) = path.path.segments.last() else {
                    return;
                };
                let name = last.ident.to_string();
                let binding = path.path.get_ident().and_then(|_| {
                    self.functions
                        .last()
                        .and_then(|function| function.binding(&name))
                        .map(|binding| binding.texts.clone())
                });
                match binding {
                    // The binding's value was visited where it was written.
                    Some(Some(texts)) => self.sent(texts),
                    Some(None) => self.site(span, SiteKind::Dynamic(UNRESOLVED)),
                    None => {
                        let site = self.make_site(span, SiteKind::Dynamic(UNRESOLVED));
                        self.unresolved.push((name.clone(), site));
                        self.executed.insert(name);
                    }
                }
            }
            // `AssertSqlSafe(…)` sends its text as is: static text is SQL
            // like any other, and the rest is a dynamic site of its own.
            Expr::Call(call) if is_call_to(call, "AssertSqlSafe") => {
                match call.args.first().filter(|_| call.args.len() == 1) {
                    Some(inner) if self.static_texts(inner).is_some() => self.executed_text(inner),
                    _ => self.visit_expr(arg),
                }
            }
            other => {
                match self.static_texts(other) {
                    Some(texts) => self.sent(texts),
                    None => self.site(span, SiteKind::Dynamic(UNRESOLVED)),
                }
                // The walk finds the text that looks like SQL, and any query
                // run inside the argument. The argument is a statement of its
                // own, not a builder fragment.
                let fragment = std::mem::take(&mut self.fragment);
                self.visit_expr(other);
                self.fragment = fragment;
            }
        }
    }

    /// Static texts a `sqlx` call sends. The walk reports the ones that look
    /// like SQL where they are written; this reports the others.
    fn sent(&mut self, texts: Vec<(Span, String)>) {
        for (span, text) in texts {
            if !is_sql(&text) {
                self.site(span, SiteKind::Sql(text));
            }
        }
    }

    /// The texts `expr` can be, when each is static (see the `expand` module).
    fn static_texts(&self, expr: &Expr) -> Option<Vec<(Span, String)>> {
        Texts {
            globals: &self.globals,
            file: &self.file,
            module: &self.module,
            function: self.functions.last(),
            caller: None,
        }
        .eval(expr)
    }

    /// Like [`Self::static_texts`] for the value of an item, which names no
    /// binding of the function it sits in.
    fn item_texts(&self, expr: &Expr) -> Option<Vec<(Span, String)>> {
        Texts {
            globals: &self.globals,
            file: &self.file,
            module: &self.module,
            function: None,
            caller: None,
        }
        .eval(expr)
    }

    /// True when `mac` is a bare call of the built-in `name` that nothing in
    /// the crate may have replaced (see [`Globals::builtin_shadowed`]).
    fn is_builtin(&self, mac: &Macro, name: &str) -> bool {
        mac.path.is_ident(name) && !self.shadowed(name)
    }

    /// True when `mac` is the built-in `include_str!`: a bare call that
    /// nothing may have replaced, or one written `std::` or `core::`, which
    /// no crate item can shadow.
    fn is_include_str(&self, mac: &Macro) -> bool {
        let segments: Vec<String> = mac
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        self.is_builtin(mac, "include_str")
            || (segments.len() == 2
                && matches!(segments[0].as_str(), "std" | "core")
                && segments[1] == "include_str")
    }

    /// True when a bare `name!` of a built-in macro may not be the built-in.
    fn shadowed(&self, name: &str) -> bool {
        self.globals
            .builtin_shadowed(&self.file, &self.module, name)
    }

    /// True for the macros whose text the lint joins: `concat!`, `format!`
    /// and the crate's own `macro_rules!` macros.
    fn expandable(&self, mac: &Macro) -> bool {
        expand::macro_name(mac).is_some_and(|name| {
            name == "concat" || name == "format" || self.globals.is_macro(&name)
        })
    }

    /// Records what a macro call whose text resolved names. A built-in
    /// `concat!` is one reference, by its joined text, so a name split
    /// across its parts is still found and a whole one is counted once.
    /// Any other macro is read by its arguments, as before it was expanded.
    fn resolved_mentions(&mut self, mac: &Macro, texts: &[(Span, String)]) {
        if !self.is_builtin(mac, "concat") {
            return self.quiet_tokens(mac.tokens.clone());
        }
        let joined: Vec<&str> = texts.iter().map(|(_, text)| text.as_str()).collect();
        let span = syn::spanned::Spanned::span(mac);
        self.mention(span, joined.join("\n"));
    }

    /// Reads macro arguments for mentions only: their text is part of a
    /// statement joined whole, or of a template.
    fn quiet_tokens(&mut self, tokens: TokenStream) {
        self.quiet += 1;
        self.tokens(tokens);
        self.quiet -= 1;
    }

    fn literal(&mut self, span: Span, value: String) {
        self.mention(span, value.clone());
        if self.fragment == 0 && self.quiet == 0 && is_sql(&value) {
            self.site(span, SiteKind::Sql(value));
        }
    }

    fn function(
        &mut self,
        sig: &syn::Signature,
        block: &syn::Block,
        visit: impl FnOnce(&mut Self),
    ) {
        let takes_builder = sig.inputs.iter().any(|input| match input {
            syn::FnArg::Typed(arg) => type_names(&arg.ty, "QueryBuilder"),
            syn::FnArg::Receiver(_) => false,
        });
        if takes_builder {
            self.site(sig.ident.span(), SiteKind::Dynamic("QueryBuilder helper"));
        }
        let mut params = HashMap::new();
        for input in &sig.inputs {
            if let syn::FnArg::Typed(arg) = input {
                let builder = type_names(&arg.ty, "QueryBuilder");
                for name in pattern_names(&arg.pat) {
                    params.insert(
                        name,
                        Binding {
                            builder,
                            texts: None,
                        },
                    );
                }
            }
        }
        self.functions.push(Function {
            fleet: starts_with_fleet_key(sig, block),
            scopes: vec![params],
            rebound: rebound_names(&self.globals, sig, block),
        });
        self.items.push(sig.ident.to_string());
        visit(self);
        self.items.pop();
        self.functions.pop();
    }

    /// A `concat!` with these arguments. `executed` is true when a `sqlx`
    /// query call sends it.
    fn concat(&mut self, span: Span, tokens: TokenStream, executed: bool) {
        if (self.fragment > 0 || self.quiet > 0) && !executed {
            return;
        }
        match concat_text(tokens) {
            Concat::Text(text) if executed => {
                self.mention(span, text.clone());
                self.site(span, SiteKind::Sql(text))
            }
            Concat::Text(text) => self.literal(span, text),
            Concat::Mixed(first) => {
                if executed || first.as_deref().is_some_and(is_sql) {
                    self.site(
                        span,
                        SiteKind::Dynamic("concat! with a part that is not a literal"),
                    );
                }
            }
        }
    }

    /// A `const` or `static` whose text a `sqlx` call may send by name. It
    /// is resolved when its text is static; its text that does not look
    /// like SQL becomes a site if a call sends it.
    fn constant(&mut self, name: &syn::Ident, expr: &Expr, mutable: bool, associated: bool) {
        let name = name.to_string();
        if mutable {
            self.collected.opaque.insert(name.clone());
            self.opaque.insert(name);
            return;
        }
        // An associated const is reached as `Self::X` or `T::X`, which the
        // lint does not follow, so a bare name never means one.
        if !associated {
            self.collected
                .consts
                .entry(name.clone())
                .or_default()
                .push(ConstDef {
                    file: self.file.clone(),
                    module: self.module.clone(),
                    local: self.blocks > 0,
                    expr: expr.clone(),
                });
        }
        let sites = match self.item_texts(expr) {
            Some(texts) => texts
                .into_iter()
                .filter(|(_, text)| !is_sql(text))
                .map(|(span, text)| self.make_site(span, SiteKind::Sql(text)))
                .collect(),
            None => match expr {
                // The walk reports a mixed `concat!` that looks like SQL.
                Expr::Macro(mac) if self.is_builtin(&mac.mac, "concat") => {
                    match concat_text(mac.mac.tokens.clone()) {
                        Concat::Mixed(first) if !first.as_deref().is_some_and(is_sql) => {
                            let span = syn::spanned::Spanned::span(&mac.mac);
                            vec![self.make_site(
                                span,
                                SiteKind::Dynamic("concat! with a part that is not a literal"),
                            )]
                        }
                        _ => Vec::new(),
                    }
                }
                _ => {
                    self.opaque.insert(name);
                    return;
                }
            },
        };
        for site in sites {
            self.consts.push((name.clone(), site));
        }
        self.resolved.insert(name);
    }

    fn tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut skip = 0;
        for (index, token) in tokens.iter().enumerate() {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            match token {
                TokenTree::Group(group) => {
                    // A `{ }` or `( )` group in a macro body, such as a
                    // `macro_rules!` arm, is a block for comment reach.
                    if matches!(
                        group.delimiter(),
                        proc_macro2::Delimiter::Brace | proc_macro2::Delimiter::Parenthesis
                    ) {
                        self.block(group.span());
                    }
                    self.tokens(group.stream());
                }
                TokenTree::Literal(literal) => {
                    let stream = TokenStream::from(TokenTree::Literal(literal.clone()));
                    if let Ok(literal) = syn::parse2::<LitStr>(stream) {
                        self.literal(literal.span(), literal.value());
                    }
                }
                TokenTree::Ident(ident) if ident == "concat" && !self.shadowed("concat") => {
                    // concat ! ( … )
                    if let (Some(TokenTree::Punct(bang)), Some(TokenTree::Group(group))) =
                        (tokens.get(index + 1), tokens.get(index + 2))
                    {
                        if bang.as_char() == '!' {
                            self.concat(group.span(), group.stream(), false);
                            skip = 2;
                        }
                    }
                }
                TokenTree::Ident(ident) if ident == "AssertSqlSafe" => {
                    self.site(ident.span(), SiteKind::Dynamic("AssertSqlSafe"));
                }
                TokenTree::Ident(ident)
                    if ident == "include_str" && !self.shadowed("include_str") =>
                {
                    // include_str ! ( "path" )
                    if let Some(TokenTree::Group(group)) = tokens.get(index + 2) {
                        let stream = group.stream();
                        if let Ok(path) = syn::parse2::<LitStr>(stream) {
                            self.include(ident.span(), &path.value());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn include(&mut self, span: Span, path: &str) {
        let dir = self.file.parent().unwrap_or(Path::new(""));
        let target = dir.join(path);
        match fs::read_to_string(&target) {
            Ok(text) => {
                // A file a macro template includes is read where it is
                // written: the lint cannot tell which call sends it, and a
                // call is not text it can join.
                let quiet = std::mem::take(&mut self.quiet);
                self.quiet = if self.template > 0 { 0 } else { quiet };
                self.literal(span, text);
                self.quiet = quiet;
            }
            Err(error) => self.errors.push(format!(
                "{}:{}: cannot read {}: {error}",
                self.file.display(),
                span.start().line,
                target.display()
            )),
        }
    }

    fn block(&mut self, span: Span) {
        self.spans.push(Range {
            start: span.start().line,
            end: span.end().line,
            block: true,
            narrow: true,
        });
    }

    /// Records an item's range, or skips it when it is test-only. Returns
    /// whether to visit it.
    fn item(&mut self, item: &impl quote::ToTokens, attrs: &[Attribute], narrow: bool) -> bool {
        let span = syn::spanned::Spanned::span(item);
        if is_test_only(attrs) {
            self.tests.push((span.start().line, span.end().line));
            return false;
        }
        self.spans.push(Range {
            start: head_line(item).unwrap_or(span.start().line),
            end: span.end().line,
            block: false,
            narrow,
        });
        true
    }
}

/// The `sqlx` query functions (or a glob) that a `use` tree imports.
fn sqlx_imports(tree: &syn::UseTree, root: bool, sqlx: bool, found: &mut Vec<(Span, String)>) {
    let mut name = |ident: &proc_macro2::Ident| {
        let text = ident.to_string();
        if sqlx && SQLX_CALLS.contains(&text.as_str()) {
            found.push((ident.span(), text));
        }
    };
    match tree {
        syn::UseTree::Path(path) => {
            let sqlx = if root { path.ident == "sqlx" } else { sqlx };
            sqlx_imports(&path.tree, false, sqlx, found);
        }
        syn::UseTree::Name(item) => name(&item.ident),
        syn::UseTree::Rename(item) => name(&item.ident),
        syn::UseTree::Glob(glob) if sqlx => {
            found.push((glob.star_token.span, "*".to_owned()));
        }
        syn::UseTree::Glob(_) => {}
        syn::UseTree::Group(group) => {
            for item in &group.items {
                sqlx_imports(item, root, sqlx, found);
            }
        }
    }
}

/// The names a `use` tree brings into scope (`use a::{b, c as d, e::{self}}`
/// is `b`, `d`, `e`), and `*` for a glob, each with the first segment of its
/// path (empty for `use name;`). `root` is that segment once it is read.
fn use_names(
    tree: &syn::UseTree,
    parent: Option<&syn::Ident>,
    root: Option<&str>,
    names: &mut Vec<(String, String)>,
) {
    let first = root.unwrap_or_default().to_owned();
    match tree {
        syn::UseTree::Path(path) => {
            let ident = path.ident.to_string();
            let root = root.unwrap_or(&ident);
            use_names(&path.tree, Some(&path.ident), Some(root), names);
        }
        syn::UseTree::Name(name) if name.ident == "self" => {
            names.extend(parent.map(|parent| (parent.to_string(), first)));
        }
        syn::UseTree::Name(name) => names.push((name.ident.to_string(), first)),
        syn::UseTree::Rename(rename) => names.push((rename.rename.to_string(), first)),
        syn::UseTree::Glob(_) => names.push(("*".to_owned(), first)),
        syn::UseTree::Group(group) => {
            for item in &group.items {
                use_names(item, parent, root, names);
            }
        }
    }
}

/// The spans of `use` leaves that import the `sqlx::migrate` module (or
/// anything from it but `MigrateError`) or a `Migrator`. `prefix` holds the
/// path down to `tree`.
fn migrate_imports(tree: &syn::UseTree, prefix: &mut Vec<String>, found: &mut Vec<Span>) {
    let in_migrate = prefix.len() >= 2 && prefix[0] == "sqlx" && prefix[1] == "migrate";
    let mut leaf = |ident: &proc_macro2::Ident| {
        let sqlx_migrate = prefix.len() == 1 && prefix[0] == "sqlx" && ident == "migrate";
        if sqlx_migrate || ident == "Migrator" || (in_migrate && ident != "MigrateError") {
            found.push(ident.span());
        }
    };
    match tree {
        syn::UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            migrate_imports(&path.tree, prefix, found);
            prefix.pop();
        }
        syn::UseTree::Name(item) => leaf(&item.ident),
        syn::UseTree::Rename(item) => leaf(&item.ident),
        syn::UseTree::Glob(glob) if in_migrate => found.push(glob.star_token.span),
        syn::UseTree::Glob(_) => {}
        syn::UseTree::Group(group) => {
            for item in &group.items {
                migrate_imports(item, prefix, found);
            }
        }
    }
}

/// The line of an item's first token after its outer attributes (doc
/// comments are `#[doc]` attributes).
fn head_line(item: &impl quote::ToTokens) -> Option<usize> {
    let mut tokens = item.to_token_stream().into_iter().peekable();
    while matches!(tokens.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '#') {
        tokens.next();
        tokens.next();
    }
    tokens.next().map(|token| token.span().start().line)
}

impl<'ast> Visit<'ast> for Walker {
    fn visit_item(&mut self, item: &'ast Item) {
        // A comment above a const, static or macro covers all of it.
        let narrow = !matches!(item, Item::Const(_) | Item::Static(_) | Item::Macro(_));
        let attrs = item_attrs(item).map_or(&[][..], Vec::as_slice);
        if self.item(item, attrs, narrow) {
            visit::visit_item(self, item);
        }
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Const(item) => &item.attrs,
            syn::ImplItem::Fn(item) => &item.attrs,
            syn::ImplItem::Type(item) => &item.attrs,
            syn::ImplItem::Macro(item) => &item.attrs,
            _ => return visit::visit_impl_item(self, item),
        };
        let narrow = !matches!(item, syn::ImplItem::Const(_) | syn::ImplItem::Macro(_));
        if self.item(item, attrs, narrow) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        let name = module.ident.to_string();
        let dir = self.dirs.last().cloned().unwrap_or_default();
        match &module.content {
            Some((_, items)) => {
                self.dirs.push(dir.join(&name));
                self.module.push(name.clone());
                for item in items {
                    self.visit_item(item);
                }
                self.module.pop();
                self.dirs.pop();
            }
            None => {
                let file = match path_attr(&module.attrs) {
                    Some(path) => self.file.parent().unwrap_or(Path::new("")).join(path),
                    None => {
                        let flat = dir.join(format!("{name}.rs"));
                        if flat.exists() {
                            flat
                        } else {
                            dir.join(&name).join("mod.rs")
                        }
                    }
                };
                let child_dir = module_dir(&file);
                let mut module = self.module.clone();
                module.push(name.clone());
                self.modules.push((file, child_dir, module));
            }
        }
    }

    // Doc comments and attribute arguments are not SQL the crate sends.
    fn visit_attribute(&mut self, _attr: &'ast Attribute) {}

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.block(block.brace_token.span.join());
        let scoped = match self.functions.last_mut() {
            Some(function) => {
                function.scopes.push(HashMap::new());
                true
            }
            None => false,
        };
        self.blocks += 1;
        visit::visit_block(self, block);
        self.blocks -= 1;
        if scoped {
            if let Some(function) = self.functions.last_mut() {
                function.scopes.pop();
            }
        }
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        let binding = match (pattern_name(&local.pat), &local.init, self.functions.last()) {
            (Some(name), Some(init), Some(function)) => Some((
                name,
                Binding {
                    builder: on_builder(&init.expr, &|name| function.is_builder(name)),
                    // A `mut` binding can be assigned other text later.
                    texts: if is_mutable(&local.pat) {
                        None
                    } else {
                        self.static_texts(&init.expr)
                    },
                },
            )),
            _ => None,
        };
        // The value is visited before the new bindings are in scope.
        if let Some(init) = &local.init {
            self.visit_expr(&init.expr);
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
        self.visit_pat(&local.pat);
        if let Some((name, binding)) = binding {
            if let Some(scope) = self
                .functions
                .last_mut()
                .and_then(|function| function.scopes.last_mut())
            {
                scope.insert(name, binding);
            }
        }
    }

    /// A name bound by a pattern in a body (a `let`, a closure parameter, a
    /// `match` arm, a `for` loop) shadows what it names, and its value is
    /// unknown. A `let` then records what it knows (see `visit_local`).
    fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
        if let Some(function) = self.functions.last_mut() {
            // The first scope holds the parameters, recorded with their types.
            if function.scopes.len() > 1 {
                if let Some(scope) = function.scopes.last_mut() {
                    scope.insert(
                        pat.ident.to_string(),
                        Binding {
                            builder: false,
                            texts: None,
                        },
                    );
                }
            }
        }
        visit::visit_pat_ident(self, pat);
    }

    fn visit_lit_str(&mut self, literal: &'ast LitStr) {
        self.literal(literal.span(), literal.value());
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        let forced = std::mem::take(&mut self.forced);
        if let Some(last) = mac
            .path
            .segments
            .last()
            .filter(|last| last.ident == "migrate")
        {
            self.migrator(last.ident.span(), "a `migrate!` call");
        }
        self.migrator_tokens(mac.tokens.clone());
        // A `macro_rules!` body is a template: its text is SQL where a call
        // expands it.
        if mac.path.is_ident("macro_rules") {
            self.template += 1;
            self.quiet_tokens(mac.tokens.clone());
            self.template -= 1;
            return;
        }
        if self.expandable(mac) {
            let expr = Expr::Macro(syn::ExprMacro {
                attrs: Vec::new(),
                mac: mac.clone(),
            });
            if let Some(texts) = self.static_texts(&expr) {
                self.resolved_mentions(mac, &texts);
                // The statement is joined whole; its parts are not.
                if self.fragment == 0 {
                    for (span, text) in texts {
                        if is_sql(&text) {
                            self.site(span, SiteKind::Sql(text));
                        }
                    }
                }
                return;
            }
            let sqlish = expand::macro_name(mac).is_some_and(|name| self.globals.is_sqlish(&name));
            if forced || (sqlish && self.fragment == 0) {
                let span = syn::spanned::Spanned::span(mac);
                self.site(span, SiteKind::Dynamic("a macro the lint cannot expand"));
            }
            // Arguments that did not join may hold code, such as a block
            // that runs a statement: visit them as expressions, so a
            // `sqlx` call there is found like any other.
            if !self.is_builtin(mac, "concat") {
                if let Ok(args) =
                    Punctuated::<Expr, Token![,]>::parse_terminated.parse2(mac.tokens.clone())
                {
                    for arg in &args {
                        self.visit_expr(arg);
                    }
                    return;
                }
            }
        }
        // A call the lint does not expand (`self::run!()`, `a::b::run!()`)
        // of a macro whose template names SQL: the template is read
        // quietly, so the call is the only place left to report it. Only the
        // last segment is compared, so any path to a macro of that name
        // counts.
        if !self.expandable(mac)
            && self.fragment == 0
            && mac
                .path
                .segments
                .last()
                .is_some_and(|last| self.globals.is_sqlish(&last.ident.to_string()))
        {
            let span = syn::spanned::Spanned::span(mac);
            self.site(span, SiteKind::Dynamic("a macro the lint cannot expand"));
        }
        if self.is_builtin(mac, "concat") {
            let span = syn::spanned::Spanned::span(mac);
            return self.concat(span, mac.tokens.clone(), false);
        }
        if self.is_include_str(mac) {
            if let Ok(path) = syn::parse2::<LitStr>(mac.tokens.clone()) {
                self.include(path.span(), &path.value());
            }
        }
        self.tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(path) = &*call.func {
            let segments: Vec<String> = path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            let last = segments.last().map(String::as_str);
            // The text a `sqlx` query call sends is SQL whatever it looks
            // like.
            let executes = segments.first().is_some_and(|first| first == "sqlx")
                && last.is_some_and(|last| SQLX_CALLS.contains(&last));
            if executes {
                let mut args = call.args.iter();
                if let Some(text) = args.next() {
                    self.executed_text(text);
                }
                for arg in args {
                    self.visit_expr(arg);
                }
                return;
            }
            if last == Some("AssertSqlSafe") {
                self.site(
                    syn::spanned::Spanned::span(call),
                    SiteKind::Dynamic("AssertSqlSafe"),
                );
            }
            if segments.iter().any(|segment| segment == "QueryBuilder")
                && matches!(last, Some("new" | "with_arguments"))
            {
                self.site(
                    syn::spanned::Spanned::span(call),
                    SiteKind::Dynamic("QueryBuilder"),
                );
                self.fragment += 1;
                visit::visit_expr_call(self, call);
                self.fragment -= 1;
                return;
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.function(&item.sig, &item.block, |walker| {
            visit::visit_item_fn(walker, item)
        });
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        let mut imports = Vec::new();
        sqlx_imports(&item.tree, true, false, &mut imports);
        let mut migrators = Vec::new();
        migrate_imports(&item.tree, &mut Vec::new(), &mut migrators);
        for span in migrators {
            self.migrator(span, "an import of `sqlx::migrate` or `Migrator`");
        }
        for (span, name) in imports {
            self.errors.push(format!(
                "{}:{}: do not import `sqlx::{name}`: call it by its full path, so the scope \
                 lint sees the SQL it sends",
                self.file.display(),
                span.start().line,
            ));
        }
        let mut names = Vec::new();
        // A leading `::` names another crate; the path keeps it as its root.
        let root = item.leading_colon.map(|_| "::");
        use_names(&item.tree, None, root, &mut names);
        for (name, root) in names {
            self.collected.uses.insert((
                self.file.clone(),
                self.module.clone(),
                name.clone(),
                root,
                self.blocks > 0,
            ));
            // A glob inside a block shadows the module's items there.
            let name = if name == "*" && self.blocks > 0 {
                BLOCK_GLOB.to_owned()
            } else {
                name
            };
            self.collected
                .imports
                .insert((self.file.clone(), self.module.clone(), name));
        }
        visit::visit_item_use(self, item);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if let Some(segment) = path
            .segments
            .iter()
            .find(|segment| segment.ident == "Migrator")
        {
            self.migrator(segment.ident.span(), "a `Migrator`");
        }
        if path.segments.len() > 1 {
            for segment in &path.segments {
                self.mention(segment.ident.span(), segment.ident.to_string());
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if let (Some(name), true) = (&item.ident, item.mac.path.is_ident("macro_rules")) {
            self.collected
                .macros
                .entry(name.to_string())
                .or_default()
                .push(MacroDef::parse(item.mac.tokens.clone()));
        }
        visit::visit_item_macro(self, item);
    }

    fn visit_use_rename(&mut self, rename: &'ast syn::UseRename) {
        self.collected.opaque.insert(rename.rename.to_string());
        self.collected
            .renames
            .insert((rename.ident.to_string(), rename.rename.to_string()));
        self.opaque.insert(rename.rename.to_string());
        self.mention(rename.ident.span(), rename.ident.to_string());
        visit::visit_use_rename(self, rename);
    }

    fn visit_use_path(&mut self, path: &'ast syn::UsePath) {
        self.mention(path.ident.span(), path.ident.to_string());
        visit::visit_use_path(self, path);
    }

    fn visit_use_name(&mut self, name: &'ast syn::UseName) {
        self.mention(name.ident.span(), name.ident.to_string());
        visit::visit_use_name(self, name);
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        let mutable = matches!(item.mutability, syn::StaticMutability::Mut(_));
        self.constant(&item.ident, &item.expr, mutable, false);
        self.in_migrator_static = self.file.ends_with(MIGRATOR_HOME)
            && item.ident == "MIGRATOR"
            && matches!(item.vis, syn::Visibility::Inherited)
            && !mutable;
        self.items.push(item.ident.to_string());
        visit::visit_item_static(self, item);
        self.items.pop();
        self.in_migrator_static = false;
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        self.constant(&item.ident, &item.expr, false, false);
        self.items.push(item.ident.to_string());
        visit::visit_item_const(self, item);
        self.items.pop();
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        self.constant(&item.ident, &item.expr, false, true);
        self.items.push(item.ident.to_string());
        visit::visit_impl_item_const(self, item);
        self.items.pop();
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.function(&item.sig, &item.block, |walker| {
            visit::visit_impl_item_fn(walker, item)
        });
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        // `QueryBuilder::push` text is a fragment too, when the receiver is
        // one of the function's builders.
        let builder = self
            .functions
            .last()
            .is_some_and(|function| on_builder(&call.receiver, &|name| function.is_builder(name)));
        if builder
            && matches!(
                call.method.to_string().as_str(),
                "push" | "push_unseparated"
            )
        {
            self.visit_expr(&call.receiver);
            self.fragment += 1;
            for arg in &call.args {
                self.visit_expr(arg);
            }
            self.fragment -= 1;
            return;
        }
        visit::visit_expr_method_call(self, call);
    }
}

/// True when the first statement of `block` is `<param>.fleet_key()?;`,
/// with no attributes, where `<param>` is a parameter of type `Scope`. The
/// check returns early for any other scope, so the whole body runs with
/// `Scope::Fleet`.
fn starts_with_fleet_key(sig: &syn::Signature, block: &syn::Block) -> bool {
    let scopes: Vec<String> = sig
        .inputs
        .iter()
        .filter_map(|input| match input {
            syn::FnArg::Typed(arg) if type_names(&arg.ty, "Scope") => match &*arg.pat {
                syn::Pat::Ident(name) => Some(name.ident.to_string()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let Some(syn::Stmt::Expr(Expr::Try(attempt), Some(_))) = block.stmts.first() else {
        return false;
    };
    let Expr::MethodCall(call) = &*attempt.expr else {
        return false;
    };
    let Expr::Path(receiver) = &*call.receiver else {
        return false;
    };
    let named = receiver
        .path
        .get_ident()
        .is_some_and(|ident| scopes.iter().any(|scope| ident == scope));
    named
        && attempt.attrs.is_empty()
        && call.attrs.is_empty()
        && receiver.attrs.is_empty()
        && call.method == "fleet_key"
        && call.args.is_empty()
}

/// True when the type is, or refers to, a path ending in `name`.
fn type_names(ty: &syn::Type, name: &str) -> bool {
    match ty {
        syn::Type::Path(path) => path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == name),
        syn::Type::Reference(reference) => type_names(&reference.elem, name),
        syn::Type::Paren(inner) => type_names(&inner.elem, name),
        _ => false,
    }
}

/// Every name `pat` binds.
/// The names bound more than once by the parameters and the patterns of
/// `block`, closures included.
fn rebound_names(globals: &Globals, sig: &syn::Signature, block: &syn::Block) -> HashSet<String> {
    struct Count<'g> {
        globals: &'g Globals,
        names: HashMap<String, usize>,
    }
    impl<'ast> Visit<'ast> for Count<'_> {
        fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
            *self.names.entry(pat.ident.to_string()).or_default() += 1;
            visit::visit_pat_ident(self, pat);
        }

        // A `const` or `static` in a block shadows a `let` of the same name
        // there, so the name is not read as the `let`'s value.
        fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
            *self.names.entry(item.ident.to_string()).or_default() += 2;
            visit::visit_item_const(self, item);
        }

        fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
            *self.names.entry(item.ident.to_string()).or_default() += 2;
            visit::visit_item_static(self, item);
        }

        // The body of a macro of the crate may bind a name its caller
        // passes in (`let $q = …;`), which the unexpanded tree does not
        // show: every name in its arguments counts as bound once more.
        // Macros of other crates are left alone.
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            let mut idents = Vec::new();
            let local = expand::macro_name(mac).is_some_and(|name| self.globals.is_macro(&name));
            macro_idents(self.globals, mac.tokens.clone(), local, &mut idents);
            for name in idents {
                *self.names.entry(name).or_default() += 2;
            }
            visit::visit_macro(self, mac);
        }
    }
    let mut count = Count {
        globals,
        names: HashMap::new(),
    };
    for input in &sig.inputs {
        if let syn::FnArg::Typed(arg) = input {
            count.visit_pat(&arg.pat);
        }
    }
    count.visit_block(block);
    count
        .names
        .into_iter()
        .filter(|(_, times)| *times > 1)
        .map(|(name, _)| name)
        .collect()
}

/// The names written in `tokens` when they are the arguments of a macro of
/// the crate (`all`), or inside a call of one nested in other tokens.
fn macro_idents(globals: &Globals, tokens: TokenStream, all: bool, out: &mut Vec<String>) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => macro_idents(globals, group.stream(), all, out),
            TokenTree::Ident(ident) => {
                if all {
                    out.push(ident.to_string());
                }
                let called = matches!(
                    (tokens.get(index + 1), tokens.get(index + 2)),
                    (Some(TokenTree::Punct(bang)), Some(TokenTree::Group(_))) if bang.as_char() == '!'
                );
                if called && globals.is_macro(&ident.to_string()) {
                    if let Some(TokenTree::Group(group)) = tokens.get(index + 2) {
                        macro_idents(globals, group.stream(), true, out);
                    }
                }
            }
            _ => {}
        }
    }
}

fn pattern_names(pat: &syn::Pat) -> Vec<String> {
    struct Names(Vec<String>);
    impl<'ast> Visit<'ast> for Names {
        fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
            self.0.push(pat.ident.to_string());
            visit::visit_pat_ident(self, pat);
        }
    }
    let mut names = Names(Vec::new());
    names.visit_pat(pat);
    names.0
}

/// True when `pat` binds one `mut` name.
fn is_mutable(pat: &syn::Pat) -> bool {
    match pat {
        syn::Pat::Ident(name) => name.mutability.is_some(),
        syn::Pat::Type(typed) => is_mutable(&typed.pat),
        _ => false,
    }
}

fn pattern_name(pat: &syn::Pat) -> Option<String> {
    match pat {
        syn::Pat::Ident(name) => Some(name.ident.to_string()),
        syn::Pat::Type(typed) => pattern_name(&typed.pat),
        _ => None,
    }
}

/// True when `expr` is a builder (a name `is_builder` accepts), a new
/// `QueryBuilder`, or a method call on either.
fn on_builder(expr: &Expr, is_builder: &dyn Fn(&str) -> bool) -> bool {
    match expr {
        Expr::MethodCall(call) => on_builder(&call.receiver, is_builder),
        Expr::Reference(inner) => on_builder(&inner.expr, is_builder),
        Expr::Paren(inner) => on_builder(&inner.expr, is_builder),
        Expr::Path(path) => path
            .path
            .get_ident()
            .is_some_and(|ident| is_builder(&ident.to_string())),
        Expr::Call(call) => match &*call.func {
            Expr::Path(path) => {
                let segments = &path.path.segments;
                segments
                    .iter()
                    .any(|segment| segment.ident == "QueryBuilder")
                    && segments.last().is_some_and(|segment| {
                        segment.ident == "new" || segment.ident == "with_arguments"
                    })
            }
            _ => false,
        },
        _ => false,
    }
}

/// True when `call` calls a path that ends in `name`.
fn is_call_to(call: &ExprCall, name: &str) -> bool {
    matches!(&*call.func, Expr::Path(path)
        if path.path.segments.last().is_some_and(|segment| segment.ident == name))
}

fn strip_reference(expr: &Expr) -> &Expr {
    match expr {
        Expr::Reference(inner) => strip_reference(&inner.expr),
        Expr::Paren(inner) => strip_reference(&inner.expr),
        other => other,
    }
}

/// The arguments of a `concat!`.
enum Concat {
    /// Every part is a string literal: the joined text.
    Text(String),
    /// Some part is not: the first part's text, if it is a literal.
    Mixed(Option<String>),
}

/// Reads the arguments of a `concat!`. Arguments that do not parse as
/// expressions (a `macro_rules!` body with `$` parameters) are mixed, led by
/// their first string literal.
fn concat_text(tokens: TokenStream) -> Concat {
    use syn::parse::Parser as _;
    let parsed = syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated
        .parse2(tokens.clone())
        .map(|parts| parts.into_iter().collect::<Vec<_>>());
    let Ok(parts) = parsed else {
        let first = tokens.into_iter().find_map(|token| match token {
            TokenTree::Literal(literal) => {
                syn::parse2::<LitStr>(TokenStream::from(TokenTree::Literal(literal)))
                    .ok()
                    .map(|text| text.value())
            }
            _ => None,
        });
        return Concat::Mixed(first);
    };
    let text = |part: &Expr| match part {
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(text),
            ..
        }) => Some(text.value()),
        _ => None,
    };
    let texts: Vec<Option<String>> = parts.iter().map(text).collect();
    if !texts.is_empty() && texts.iter().all(Option::is_some) {
        Concat::Text(texts.into_iter().flatten().collect())
    } else {
        Concat::Mixed(texts.into_iter().next().flatten())
    }
}

/// Statement keywords a SQL literal can start with.
const KEYWORDS: [&str; 13] = [
    "SELECT", "INSERT", "UPDATE", "DELETE", "WITH", "TRUNCATE", "MERGE", "COPY", "TABLE", "VALUES",
    "EXPLAIN", "LOCK", "DO",
];

/// True when `text` starts with a SQL statement keyword, after leading
/// whitespace, `--` comments, `/* */` comments and opening parentheses. An upper-case keyword is
/// enough. Lower-case text is often prose (log and error messages), so it
/// counts only when it parses as SQL.
pub fn is_sql(text: &str) -> bool {
    let mut rest = text.trim_start();
    loop {
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, after)| after);
        } else if let Some(inner) = rest.strip_prefix('(') {
            rest = inner;
        } else {
            break;
        }
        rest = rest.trim_start();
    }
    let Some(keyword) = KEYWORDS.iter().find(|keyword| {
        rest.get(..keyword.len())
            .is_some_and(|word| word.eq_ignore_ascii_case(keyword))
            && rest[keyword.len()..].starts_with(char::is_whitespace)
    }) else {
        return false;
    };
    rest.starts_with(keyword) || crate::sql::parse(text).is_ok()
}

fn item_attrs(item: &Item) -> Option<&Vec<Attribute>> {
    Some(match item {
        Item::Const(item) => &item.attrs,
        Item::Enum(item) => &item.attrs,
        Item::ExternCrate(item) => &item.attrs,
        Item::Fn(item) => &item.attrs,
        Item::ForeignMod(item) => &item.attrs,
        Item::Impl(item) => &item.attrs,
        Item::Macro(item) => &item.attrs,
        Item::Mod(item) => &item.attrs,
        Item::Static(item) => &item.attrs,
        Item::Struct(item) => &item.attrs,
        Item::Trait(item) => &item.attrs,
        Item::TraitAlias(item) => &item.attrs,
        Item::Type(item) => &item.attrs,
        Item::Union(item) => &item.attrs,
        Item::Use(item) => &item.attrs,
        _ => return None,
    })
}

/// `#[cfg(test)]`, `#[cfg(any(test, …))]`, `#[cfg(all(test, …))]` and
/// `#[test]` mark test code. A `cfg` that names `test` only inside
/// `not(…)` does not.
fn is_test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || (attr.path().is_ident("cfg")
                && attr
                    .parse_args::<Meta>()
                    .is_ok_and(|predicate| cfg_needs_test(&predicate)))
    })
}

fn cfg_needs_test(predicate: &Meta) -> bool {
    match predicate {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("any") || list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|parts| parts.iter().any(cfg_needs_test)),
        // `not(…)`, `feature = "…"` and the rest.
        _ => false,
    }
}

fn path_attr(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        if !attr.path().is_ident("path") {
            return None;
        }
        match &attr.meta {
            Meta::NameValue(value) => match &value.value {
                Expr::Lit(literal) => match &literal.lit {
                    syn::Lit::Str(path) => Some(path.value()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    })
}

/// Reads every `// scope-lint:` comment in `text`.
fn annotations(
    file: &Path,
    text: &str,
    walker: &Walker,
    errors: &mut Vec<String>,
) -> Vec<Annotation> {
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let in_test = walker
            .tests
            .iter()
            .any(|(start, end)| (*start..=*end).contains(&number));
        let Some((_, comment)) = line.split_once("//").filter(|_| !in_test) else {
            continue;
        };
        let Some(body) = comment.trim_start().strip_prefix("scope-lint:") else {
            continue;
        };
        let parsed = body.trim().split_once(':').and_then(|(mark, reason)| {
            let reason = reason.trim();
            let mark = Mark::parse(mark.trim())?;
            (!reason.is_empty()).then_some((mark, reason))
        });
        let Some((mark, reason)) = parsed else {
            errors.push(format!(
                "{}:{number}: write `// scope-lint: manual|fleet|roster: <reason>`",
                file.display()
            ));
            continue;
        };
        let (end_line, narrow) = reach(number, &walker.spans);
        found.push(Annotation {
            file: file.to_path_buf(),
            line: number,
            mark,
            reason: reason.to_owned(),
            end_line,
            narrow,
        });
    }
    found
}

/// The end of the innermost block that contains `line`, or the end of the
/// first item that starts after it; and whether the reach is narrow (see
/// [`Annotation::narrow`]).
fn reach(line: usize, ranges: &[Range]) -> (usize, bool) {
    let enclosing = ranges
        .iter()
        .filter(|range| range.block && range.start < line && line < range.end)
        .min_by_key(|range| range.end - range.start);
    if let Some(block) = enclosing {
        return (block.end, true);
    }
    ranges
        .iter()
        .filter(|range| !range.block && range.start > line)
        .min_by_key(|range| range.start)
        .map_or((line, true), |item| (item.end, item.narrow))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str, files: &[(&str, &str)]) -> Self {
            let root =
                std::env::temp_dir().join(format!("buzz-scope-lint-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            for (path, text) in files {
                let path = root.join(path);
                fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
                fs::write(path, text).expect("write fixture");
            }
            Self(root)
        }

        fn scan(&self) -> Scan {
            scan(&self.0.join("src/lib.rs"))
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sql(scan: &Scan) -> Vec<(usize, String)> {
        scan.sites
            .iter()
            .filter_map(|site| match &site.kind {
                SiteKind::Sql(text) => Some((site.line, text.clone())),
                SiteKind::Dynamic(_) => None,
            })
            .collect()
    }

    #[test]
    fn finds_literals_in_code_consts_macros_and_included_files() {
        let tree = Tree::new(
            "literals",
            &[
                (
                    "src/lib.rs",
                    "mod store;\nconst A: &str = \"SELECT 1 FROM a\";\n",
                ),
                (
                    "src/store.rs",
                    "fn f() {\n    let _ = format!(\"UPDATE b SET x = {}\", 1);\n    let _ = include_str!(\"store/c.sql\");\n    let _ = r#\"DELETE FROM d\"#;\n    let _ = \"select a channel first\";\n}\n",
                ),
                ("src/store/c.sql", "-- note\nINSERT INTO c VALUES (1)\n"),
            ],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let mut found: Vec<String> = sql(&scan).into_iter().map(|(_, text)| text).collect();
        found.sort();
        assert_eq!(
            found,
            [
                "-- note\nINSERT INTO c VALUES (1)\n",
                "DELETE FROM d",
                "SELECT 1 FROM a",
                "UPDATE b SET x = 1",
            ]
        );
    }

    #[test]
    fn skips_test_only_items_and_their_modules() {
        let tree = Tree::new(
            "tests",
            &[
                (
                    "src/lib.rs",
                    "#[cfg(test)]\nmod tests;\n#[cfg(any(test, feature = \"x\"))]\nfn helper() { let _ = \"SELECT 1 FROM t\"; }\n#[cfg(not(test))]\nfn real() { let _ = \"SELECT 2 FROM t\"; }\nstruct S;\nimpl S {\n    #[cfg(test)]\n    fn t() { let _ = \"SELECT 3 FROM t\"; }\n}\n",
                ),
                ("src/tests.rs", "fn t() { let _ = \"SELECT 4 FROM t\"; }\n"),
            ],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        assert_eq!(sql(&scan), [(6, "SELECT 2 FROM t".to_owned())]);
    }

    #[test]
    fn follows_path_attributes_and_nested_module_directories() {
        let tree = Tree::new(
            "paths",
            &[
                (
                    "src/lib.rs",
                    "mod a;\n#[path = \"other/b_impl.rs\"]\nmod b;\n",
                ),
                ("src/a/mod.rs", "mod c;\n"),
                ("src/a/c.rs", "const C: &str = \"SELECT 1 FROM c\";\n"),
                (
                    "src/other/b_impl.rs",
                    "const B: &str = \"SELECT 1 FROM b\";\n",
                ),
            ],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        assert_eq!(sql(&scan).len(), 2);
    }

    #[test]
    fn marks_sites_in_a_function_that_starts_with_a_fleet_key_check() {
        let source = [
            "fn fleet(scope: Scope) {",
            "    scope.fleet_key()?;",
            "    let _ = \"SELECT 1 FROM t\";",
            "}",
            "fn late(scope: Scope) {",
            "    let _ = \"SELECT 2 FROM t\";",
            "    scope.fleet_key()?;",
            "    let _ = \"SELECT 3 FROM t\";",
            "}",
            "impl Db {",
            "    fn listed(&self, scope: &Scope) {",
            "        scope.fleet_key()?;",
            "        let _ = \"SELECT 4 FROM t\";",
            "    }",
            "}",
            "fn conditional(scope: Scope, all: bool) {",
            "    if all { scope.fleet_key()?; }",
            "    let _ = \"SELECT 5 FROM t\";",
            "}",
            "fn other(home: Home) {",
            "    home.fleet_key()?;",
            "    let _ = \"SELECT 6 FROM t\";",
            "}",
            "fn unchecked(scope: Scope) {",
            "    let _ = scope.fleet_key();",
            "    let _ = \"SELECT 7 FROM t\";",
            "}",
            "fn shadowed(scope: Scope) {",
            "    let scope = Scope::Fleet;",
            "    scope.fleet_key()?;",
            "    let _ = \"SELECT 8 FROM t\";",
            "}",
            "fn configured(scope: Scope) {",
            "    #[cfg(feature = \"x\")]",
            "    scope.fleet_key()?;",
            "    let _ = \"SELECT 9 FROM t\";",
            "}",
        ]
        .join("\n");
        let tree = Tree::new("fleet", &[("src/lib.rs", &source)]);
        let scan = tree.scan();
        let fleet: Vec<(usize, bool)> = scan
            .sites
            .iter()
            .map(|site| (site.line, site.fleet))
            .collect();
        assert_eq!(
            fleet,
            [
                (3, true),
                (6, false),
                (8, false),
                (13, true),
                (18, false),
                (22, false),
                (26, false),
                (31, false),
                (36, false)
            ]
        );
    }

    #[test]
    fn records_dynamic_sql_sites() {
        let tree = Tree::new(
            "dynamic",
            &[(
                "src/lib.rs",
                "fn f(sql: String) {\n    let _ = sqlx::query(AssertSqlSafe(sql));\n    let mut qb = sqlx::QueryBuilder::<Postgres>::new(\"SELECT id FROM t \");\n    let _ = QueryBuilder::with_arguments(\"x\", args);\n    let _ = vec![AssertSqlSafe(other)];\n    qb.push(format!(\"SELECT {} FROM t\", 1));\n    let _ = \"SELECT 1 FROM u\";\n}\n",
            )],
        );
        let scan = tree.scan();
        // Text passed to a QueryBuilder is a fragment, not a statement.
        assert_eq!(sql(&scan), [(7, "SELECT 1 FROM u".to_owned())]);
        let dynamic: Vec<(usize, &str)> = scan
            .sites
            .iter()
            .filter_map(|site| match site.kind {
                SiteKind::Dynamic(kind) => Some((site.line, kind)),
                SiteKind::Sql(_) => None,
            })
            .collect();
        assert_eq!(
            dynamic,
            [
                (2, "AssertSqlSafe"),
                (3, "QueryBuilder"),
                (4, "QueryBuilder"),
                (5, "AssertSqlSafe"),
            ]
        );
    }

    #[test]
    fn push_text_is_a_fragment_only_where_a_builder_is() {
        let source = [
            "fn helper(qb: &mut QueryBuilder<'_, Postgres>) {",
            "    qb.push(\"SELECT id FROM t\");",
            "}",
            "fn plain(list: &mut Vec<&str>) {",
            "    list.push(\"SELECT id FROM u\");",
            "}",
            "fn both() {",
            "    let mut qb = QueryBuilder::new(\"SELECT id FROM v \");",
            "    let mut list = Vec::new();",
            "    list.push(\"DELETE FROM w\");",
            "    qb.push(\"SELECT x\");",
            "    let mut columns = qb.separated(\", \");",
            "    columns.push(\"SELECT y\");",
            "    qb.push(\"SELECT z\").push(\"SELECT q\");",
            "    qb.push(sqlx::query(\"select count(*) from w\"));",
            "}",
            "fn shadow() {",
            "    let mut qb = QueryBuilder::new(\"SELECT id FROM v \");",
            "    {",
            "        let mut qb = Vec::new();",
            "        qb.push(\"DELETE FROM x\");",
            "    }",
            "    qb.push(\"SELECT r\");",
            "}",
        ]
        .join("\n");
        let tree = Tree::new("push", &[("src/lib.rs", &source)]);
        let scan = tree.scan();
        assert_eq!(
            sql(&scan),
            [
                (5, "SELECT id FROM u".to_owned()),
                (10, "DELETE FROM w".to_owned()),
                (15, "select count(*) from w".to_owned()),
                // A binding that shadows a builder is not one.
                (21, "DELETE FROM x".to_owned())
            ]
        );
        // A function that takes a builder is a site of its own.
        assert_eq!(scan.sites[0].kind, SiteKind::Dynamic("QueryBuilder helper"));
        assert_eq!(scan.sites[0].line, 1);
    }

    #[test]
    fn concat_parts_are_joined_and_named_consts_are_resolved() {
        let source = [
            "const LISTED: &str = \"select id from t where {x}\";",
            "const UNUSED: &str = \"select a channel first\";",
            "const JOINED: &str = concat!(\"SELECT id \", \"FROM t\");",
            "fn f() {",
            "    let _ = sqlx::query(concat!(\"SELECT id \", \"FROM events\"));",
            "    let _ = sqlx::query(concat!(\"select \", part!()));",
            "    let _ = sqlx::query(LISTED);",
            "    let _ = concat!(\"no \", \"sql\");",
            "}",
            "macro_rules! m {",
            "    ($x:literal) => { concat!(\"SELECT id FROM t WHERE \", $x) };",
            "}",
        ]
        .join("\n");
        let tree = Tree::new("concat", &[("src/lib.rs", &source)]);
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let mut sites: Vec<(usize, String)> = scan
            .sites
            .iter()
            .map(|site| {
                let kind = match &site.kind {
                    SiteKind::Sql(text) => text.clone(),
                    SiteKind::Dynamic(kind) => (*kind).to_owned(),
                };
                (site.line, kind)
            })
            .collect();
        sites.sort();
        assert_eq!(
            sites,
            [
                (1, "select id from t where {x}".to_owned()),
                (3, "SELECT id FROM t".to_owned()),
                (5, "SELECT id FROM events".to_owned()),
                (6, "concat! with a part that is not a literal".to_owned()),
                // The body of a `macro_rules!` macro is a template, not SQL.
            ]
        );
    }

    #[test]
    fn sqlx_text_is_resolved_as_a_whole_or_is_a_dynamic_site() {
        let batch = "SET LOCAL lock_timeout = '1s'; DELETE FROM events WHERE id = $1";
        let source = [
            "fn f(sql: &str, migration: &M) {".to_owned(),
            format!("    let _ = sqlx::raw_sql(\"{batch}\");"),
            "    let _ = sqlx::raw_sql(include_str!(\"batch.sql\"));".to_owned(),
            "    let _ = sqlx::raw_sql(sql3());".to_owned(),
            "    let batch = include_str!(\"batch.sql\");".to_owned(),
            "    let _ = sqlx::raw_sql(batch);".to_owned(),
            "    let choice = if a { \"SET x = 1\" } else { \"DELETE FROM events\" };".to_owned(),
            "    let _ = sqlx::query(choice);".to_owned(),
            "    let _ = sqlx::query(sql);".to_owned(),
            "    let _ = sqlx::query(migration.sql.as_str());".to_owned(),
            "    let _ = sqlx::query(NAMED);".to_owned(),
            "    let _ = sqlx::query(AssertSqlSafe(sql));".to_owned(),
            "    let _ = sqlx::query(match a { 1 => \"SET y = 2\", _ => return });".to_owned(),
            "}".to_owned(),
            "const NAMED: &str = \"SELECT 1 FROM t\";".to_owned(),
        ]
        .join("\n");
        let tree = Tree::new(
            "resolve",
            &[("src/lib.rs", &source), ("src/batch.sql", batch)],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let mut sites: Vec<(usize, String)> = scan
            .sites
            .iter()
            .map(|site| {
                let kind = match &site.kind {
                    SiteKind::Sql(text) => text.clone(),
                    SiteKind::Dynamic(kind) => (*kind).to_owned(),
                };
                (site.line, kind)
            })
            .collect();
        sites.sort();
        let unresolved = UNRESOLVED.to_owned();
        assert_eq!(
            sites,
            [
                (2, batch.to_owned()),
                (3, batch.to_owned()),
                (4, unresolved.clone()),
                (5, batch.to_owned()),
                (7, "DELETE FROM events".to_owned()),
                (7, "SET x = 1".to_owned()),
                (9, unresolved.clone()),
                (10, unresolved),
                (12, "AssertSqlSafe".to_owned()),
                (13, "SET y = 2".to_owned()),
                (15, "SELECT 1 FROM t".to_owned()),
            ]
        );
    }

    #[test]
    fn a_name_resolves_only_through_the_binding_it_names() {
        let batch = "SET LOCAL lock_timeout = '1s'; DELETE FROM events WHERE id = $1";
        let source = [
            "mod a;",
            "const BATCH: &str = include_str!(\"batch.sql\");",
            "static STATIC_BATCH: &str = include_str!(\"batch.sql\");",
            "fn f(flag: bool, PARAM: &str) {",
            "    let _ = sqlx::raw_sql(BATCH);",
            "    let _ = sqlx::raw_sql(STATIC_BATCH);",
            "    let mut sql = \"SELECT 1\";",
            "    sql = include_str!(\"batch.sql\");",
            "    let _ = sqlx::raw_sql(sql);",
            "    let _ = sqlx::query(if sqlx::query_scalar(\"select id from events\").is_ok() { \"SELECT 2\" } else { \"SELECT 3\" });",
            "    let _ = sqlx::query(SHARED);",
            "    let _ = sqlx::query(PARAM);",
            "}",
            "const SHARED: &str = \"SELECT 4\";",
            "const PARAM: &str = \"SELECT 5\";",
        ]
        .join("\n");
        let tree = Tree::new(
            "binding",
            &[
                ("src/lib.rs", &source),
                ("src/batch.sql", batch),
                ("src/a.rs", "static SHARED: &str = env!(\"X\");\n"),
            ],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let mut sites: Vec<(usize, String)> = scan
            .sites
            .iter()
            .filter(|site| site.file.ends_with("lib.rs"))
            .map(|site| {
                let kind = match &site.kind {
                    SiteKind::Sql(text) => text.clone(),
                    SiteKind::Dynamic(kind) => (*kind).to_owned(),
                };
                (site.line, kind)
            })
            .collect();
        sites.sort();
        let unresolved = UNRESOLVED.to_owned();
        assert_eq!(
            sites,
            [
                // A const or static include is checked as a whole.
                (2, batch.to_owned()),
                (3, batch.to_owned()),
                (7, "SELECT 1".to_owned()),
                // A `mut` binding can hold other text by the time it is sent.
                (9, unresolved.clone()),
                (10, "SELECT 2".to_owned()),
                (10, "SELECT 3".to_owned()),
                // A query in the argument is found too.
                (10, "select id from events".to_owned()),
                // `SHARED` is also a static with text the lint cannot see.
                (11, unresolved.clone()),
                // A parameter is not the const it shares a name with.
                (12, unresolved),
                (14, "SELECT 4".to_owned()),
                (15, "SELECT 5".to_owned()),
            ]
        );
    }

    #[test]
    fn a_renamed_import_is_not_resolved_by_its_new_name() {
        let tree = Tree::new(
            "rename",
            &[
                (
                    "src/lib.rs",
                    "mod a;\nmod b;\nuse a::BATCH as SQL;\nfn f() { let _ = sqlx::raw_sql(SQL); }\n",
                ),
                (
                    "src/a.rs",
                    "pub const BATCH: &str = include_str!(\"batch.sql\");\n",
                ),
                ("src/b.rs", "const SQL: &str = \"SELECT 1\";\n"),
                ("src/batch.sql", "SET LOCAL lock_timeout = '1s'; DELETE FROM events"),
            ],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let sites: Vec<(usize, &SiteKind)> = scan
            .sites
            .iter()
            .filter(|site| site.file.ends_with("lib.rs"))
            .map(|site| (site.line, &site.kind))
            .collect();
        assert_eq!(sites, [(4, &SiteKind::Dynamic(UNRESOLVED))]);
    }

    #[test]
    fn the_text_of_a_sqlx_query_call_is_always_sql() {
        let source = [
            "fn f() {",
            "    let _ = sqlx::query(\"lock table t in share mode\");",
            "    let _ = sqlx::query_scalar::<_, i64>(\"select count(*) from t\");",
            "    let _ = other::query(\"not sql\");",
            "}",
        ]
        .join("\n");
        let tree = Tree::new("exec", &[("src/lib.rs", &source)]);
        let scan = tree.scan();
        assert_eq!(
            sql(&scan),
            [
                (2, "lock table t in share mode".to_owned()),
                (3, "select count(*) from t".to_owned())
            ]
        );
    }

    #[test]
    fn an_annotation_covers_the_rest_of_its_block_or_the_next_item() {
        let tree = Tree::new(
            "reach",
            &[(
                "src/lib.rs",
                "// scope-lint: fleet: every community\nconst A: &str = \"SELECT 1\";\nconst B: &str = \"SELECT 2\";\nfn f() {\n    let _ = \"SELECT 3\";\n    {\n        // scope-lint: manual: inner\n        let _ = \"SELECT 4\";\n    }\n    let _ = \"SELECT 5\";\n}\n// scope-lint: bogus\n",
            )],
        );
        let scan = tree.scan();
        assert_eq!(scan.errors.len(), 1, "{:?}", scan.errors);
        assert!(scan.errors[0].ends_with("<reason>`"));
        let covered = |mark: Mark| -> Vec<usize> {
            let annotation = scan
                .annotations
                .iter()
                .find(|annotation| annotation.mark == mark)
                .expect("annotation");
            scan.sites
                .iter()
                .filter(|site| annotation.covers(site))
                .map(|site| site.line)
                .collect()
        };
        assert_eq!(covered(Mark::Fleet), [2]);
        assert_eq!(covered(Mark::Manual), [8]);
    }

    #[test]
    fn a_comment_above_a_function_is_narrow_and_test_code_is_not_read() {
        let lines = [
            "// scope-lint: manual: the caller filters",
            "fn helper(qb: &mut QueryBuilder<'_, Postgres>) {",
            "    qb.push(\" AND id = 1\");",
            "    let _ = sqlx::query(\"DELETE FROM events WHERE id = $1\");",
            "}",
            "/// Docs.",
            "// scope-lint: manual: built below",
            "#[inline]",
            "fn g(sql: String) {",
            "    let _ = sqlx::query(AssertSqlSafe(sql));",
            "}",
            "#[cfg(test)]",
            "mod tests {",
            "    // scope-lint: fleet: inside a test module",
            "}",
            "fn h() {",
            "    let _ = sqlx::query(\"SELECT id FROM events WHERE id = $1\");",
            "}",
            "#[cfg(all(not(test), unix))]",
            "fn unix() { let _ = \"SELECT id FROM events WHERE id = $2\"; }",
            "use sqlx::{query, raw_sql as raw};",
        ];
        let text = lines.join("\n");
        let tree = Tree::new("narrow", &[("src/lib.rs", text.as_str())]);
        let tenant = ["events".to_owned()].into_iter().collect();
        let report = crate::check(tree.scan(), &tenant);
        let mut failed: Vec<usize> = report
            .errors
            .iter()
            .map(|error| {
                let (_, rest) = error.split_once("lib.rs:").expect("location");
                rest.split(':')
                    .next()
                    .and_then(|line| line.parse().ok())
                    .expect("line")
            })
            .collect();
        failed.sort();
        // 4: the comment above `helper` covers its builder, not the query
        // added to its body. 17: the comment in the test module is not
        // read. 20: `not(test)` is production code. 21: imported sqlx calls.
        // The comment between `g`'s docs and attributes covers `g`.
        assert_eq!(failed, [4, 17, 20, 21, 21], "{:?}", report.errors);
    }

    /// Every site as `(line, text)`, a dynamic site by its kind.
    fn all_sites(scan: &Scan) -> Vec<(usize, String)> {
        let mut sites: Vec<(usize, String)> = scan
            .sites
            .iter()
            .map(|site| {
                let text = match &site.kind {
                    SiteKind::Sql(text) => text.clone(),
                    SiteKind::Dynamic(kind) => format!("dynamic: {kind}"),
                };
                (site.line, text)
            })
            .collect();
        sites.sort();
        sites
    }

    fn scan_source(name: &str, lines: &[&str]) -> Scan {
        let source = lines.join("\n");
        let scan = Tree::new(name, &[("src/lib.rs", &source)]).scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        scan
    }

    #[test]
    fn a_macro_body_is_a_template_and_its_call_is_the_statement() {
        let scan = scan_source(
            "template",
            &[
                "macro_rules! m {",
                "    (a) => { \"SELECT 1\" };",
                "    ($x:literal) => { concat!(\"SELECT id FROM t WHERE \", $x) };",
                "}",
                "fn f() {",
                "    let _ = sqlx::query(m!(a));",
                "    let _ = sqlx::query(m!(\"x = $1\"));",
                "    let _ = m!(\"y = $2\");",
                "}",
            ],
        );
        assert_eq!(
            all_sites(&scan),
            [
                (6, "SELECT 1".to_owned()),
                (7, "SELECT id FROM t WHERE x = $1".to_owned()),
                (8, "SELECT id FROM t WHERE y = $2".to_owned()),
            ]
        );
    }

    #[test]
    fn consts_expand_in_format_and_concat_through_other_consts_and_macros() {
        let scan = scan_source(
            "consts",
            &[
                "const COLS: &str = \"id, kind\";",
                "const ALIAS: &str = COLS;",
                "const LIMIT: i64 = 25;",
                "macro_rules! live { () => { \"deleted_at IS NULL\" }; }",
                "macro_rules! both { () => { concat!(live!(), \" AND kind = 1\") }; }",
                "const WHERE_LIVE: &str = concat!(\"WHERE \", both!());",
                "fn f(dynamic: &str) {",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {COLS} FROM a\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {} FROM b\", ALIAS)));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {c} FROM c LIMIT {LIMIT}\", c = ALIAS)));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT 1 FROM d {WHERE_LIVE} {{}}\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {dynamic} FROM e\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {COLS:?} FROM f\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {} FROM g\", cols())));",
                "}",
            ],
        );
        assert_eq!(
            all_sites(&scan),
            [
                (8, "SELECT id, kind FROM a".to_owned()),
                (9, "SELECT id, kind FROM b".to_owned()),
                (10, "SELECT id, kind FROM c LIMIT 25".to_owned()),
                (
                    11,
                    "SELECT 1 FROM d WHERE deleted_at IS NULL AND kind = 1 {}".to_owned()
                ),
                // A parameter, a format spec and a call are not static text:
                // the fragment is checked as before and the call is dynamic.
                (12, "SELECT {dynamic} FROM e".to_owned()),
                (12, "dynamic: AssertSqlSafe".to_owned()),
                (13, "SELECT {COLS:?} FROM f".to_owned()),
                (13, "dynamic: AssertSqlSafe".to_owned()),
                (14, "SELECT {} FROM g".to_owned()),
                (14, "dynamic: AssertSqlSafe".to_owned()),
            ]
        );
    }

    #[test]
    fn a_let_bound_statement_and_its_branches_are_expanded() {
        let scan = scan_source(
            "let",
            &[
                "const A: &str = \"id\";",
                "const B: &str = \"kind\";",
                "fn f(flag: bool) {",
                "    let sql = format!(\"SELECT {A} FROM t\");",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(sql));",
                "    let pick = if flag { A } else { B };",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {pick} FROM u\")));",
                "    let mut late = format!(\"SELECT {A} FROM v\");",
                "    late.push(' ');",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(late));",
                "}",
            ],
        );
        assert_eq!(
            all_sites(&scan),
            [
                (4, "SELECT id FROM t".to_owned()),
                (7, "SELECT id FROM u".to_owned()),
                (7, "SELECT kind FROM u".to_owned()),
                // A `mut` binding can change before it is sent.
                (8, "SELECT id FROM v".to_owned()),
                (10, "dynamic: AssertSqlSafe".to_owned()),
            ]
        );
    }

    #[test]
    fn a_name_joins_only_when_exactly_one_item_has_it() {
        let scan = scan_source(
            "ambiguous",
            &[
                "mod a { pub const SAME: &str = \"id\"; pub const DIFFERENT: &str = \"id\"; }",
                "mod b { pub const SAME: &str = \"id\"; pub const DIFFERENT: &str = \"kind\"; }",
                "mod c { pub static mut MUTABLE: &str = \"id\"; }",
                "mod d { pub const MUTABLE: &str = \"id\"; }",
                "const ONLY: &str = \"id\";",
                "use a::SAME as RENAMED;",
                "fn f() {",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {ONLY} FROM t\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {SAME} FROM t\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {DIFFERENT} FROM t\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {MUTABLE} FROM t\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {RENAMED} FROM t\")));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT {MISSING} FROM t\")));",
                "}",
            ],
        );
        let sites = all_sites(&scan);
        // Two items of one name, even with the same text, are ambiguous.
        assert_eq!(sites[0], (8, "SELECT id FROM t".to_owned()));
        let dynamic: Vec<usize> = sites
            .iter()
            .filter(|(_, text)| text == "dynamic: AssertSqlSafe")
            .map(|(line, _)| *line)
            .collect();
        assert_eq!(dynamic, [9, 10, 11, 12, 13]);
    }

    #[test]
    fn macros_expand_across_modules_with_arguments_and_crate_paths() {
        let tree = Tree::new(
            "macros",
            &[
                (
                    "src/lib.rs",
                    "mod user;\nmod defs;\n",
                ),
                (
                    "src/user.rs",
                    "fn f() {\n    let _ = sqlx::query(concat!(\"SELECT id FROM t WHERE \", crate::defs::scope!(in_channel), \" AND \", limit!()));\n    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT 1 FROM u WHERE {}\", pair!(a + b, 2))));\n}\n",
                ),
                (
                    "src/defs.rs",
                    "macro_rules! scope {\n    (in_channel) => { \"c = $1 AND d = $2\" };\n    (global) => { \"c = $1\" };\n}\nmacro_rules! limit { () => { 10 }; }\nmacro_rules! pair {\n    ($x:expr, $y:literal) => { concat!(\"p = \", $y) };\n}\npub(crate) use scope;\n",
                ),
            ],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        assert_eq!(
            all_sites(&scan),
            [
                (
                    2,
                    "SELECT id FROM t WHERE c = $1 AND d = $2 AND 10".to_owned()
                ),
                (3, "SELECT 1 FROM u WHERE p = 2".to_owned()),
            ]
        );
    }

    /// `user.rs` sends `SELECT id FROM events WHERE {pred!()}`, after `head`.
    /// `lib.rs` declares the modules `decoy`, `real` and `user`; `decoy.rs`
    /// defines `pred!` as a scoped predicate, `real.rs` is `real`.
    fn macro_errors(name: &str, head: &str, real: &str) -> Vec<String> {
        let user = format!(
            "{head}\nfn f() {{\n    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {{}}\", pred!())));\n}}\n"
        );
        errors_of(
            Tree::new(
                name,
                &[
                    ("src/lib.rs", "mod decoy;\nmod real;\nmod user;\n"),
                    (
                        "src/decoy.rs",
                        "macro_rules! pred {\n    () => { \"community_id = $1\" };\n}\n",
                    ),
                    ("src/real.rs", real),
                    ("src/user.rs", user.as_str()),
                ],
            )
            .scan(),
        )
    }

    #[test]
    fn a_mutable_reference_is_not_the_text_it_points_at() {
        let send = "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {q}\")));";
        // The binding is not `mut` and bound once, but `*q = …` writes
        // through the reference.
        let written = source_errors(
            "mut-ref-write",
            &[
                "fn f() {",
                "    let q = &mut \"community_id = $1\";",
                "    *q = \"id = $1\";",
                send,
                "}",
            ],
        );
        assert_dynamic(&written);
        // The same with a type annotation, and for a parenthesized `&mut`.
        let typed = source_errors(
            "mut-ref-typed",
            &[
                "fn f() {",
                "    let q: &mut &str = &mut \"community_id = $1\";",
                "    *q = \"id = $1\";",
                send,
                "}",
            ],
        );
        assert_dynamic(&typed);
        let paren = source_errors(
            "mut-ref-paren",
            &[
                "fn f() {",
                "    let q = (&mut \"community_id = $1\");",
                "    *q = \"id = $1\";",
                send,
                "}",
            ],
        );
        assert_dynamic(&paren);
        // A shared reference still reads the text.
        let good = source_errors(
            "shared-ref-good",
            &["fn f() {", "    let q = &\"community_id = $1\";", send, "}"],
        );
        assert!(good.is_empty(), "{good:?}");
        let bad = source_errors(
            "shared-ref-bad",
            &["fn f() {", "    let q = &\"id = $1\";", send, "}"],
        );
        assert_unfiltered(&bad);
    }

    #[test]
    fn a_qualified_include_str_is_read_like_the_bare_one() {
        fn errors(name: &str, path: &str, text: &str) -> Vec<String> {
            let source =
                format!("fn f() {{\n    let _ = sqlx::query({path}!(\"query.sql\"));\n}}\n");
            let scan = Tree::new(name, &[("src/lib.rs", &source), ("src/query.sql", text)]).scan();
            assert!(scan.errors.is_empty(), "{:?}", scan.errors);
            errors_of(scan)
        }
        let unscoped = "SELECT id FROM events WHERE id = $1";
        let scoped = "SELECT id FROM events WHERE community_id = $1";
        for (name, path) in [
            ("include-bare", "include_str"),
            ("include-std", "std::include_str"),
            ("include-core", "core::include_str"),
        ] {
            assert_unfiltered(&errors(&format!("{name}-bad"), path, unscoped));
            let good = errors(&format!("{name}-good"), path, scoped);
            assert!(good.is_empty(), "{path}: {good:?}");
        }
    }

    #[test]
    fn a_name_a_macro_of_the_crate_is_given_may_be_rebound_by_it() {
        let send = "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {q}\")));";
        // The macro's body is `let $q = …;`: the call rebinds `q`, which
        // the tree before expansion does not show.
        let rebound = source_errors(
            "macro-rebind",
            &[
                "macro_rules! replace_pred {",
                "    ($q:ident) => { let $q = \"id = $1\"; };",
                "}",
                "fn f() {",
                "    let q = \"community_id = $1\";",
                "    replace_pred!(q);",
                send,
                "}",
            ],
        );
        assert_dynamic(&rebound);
        // The same through a call nested in another macro's arguments.
        let nested = source_errors(
            "macro-rebind-nested",
            &[
                "macro_rules! replace_pred {",
                "    ($q:ident) => { let $q = \"id = $1\"; };",
                "}",
                "fn f() {",
                "    let q = \"community_id = $1\";",
                "    ext::wrap!(replace_pred!(q));",
                send,
                "}",
            ],
        );
        assert_dynamic(&nested);
        // A macro of another crate names `q` without binding it: the name
        // is still read.
        let foreign = source_errors(
            "macro-rebind-foreign",
            &[
                "macro_rules! replace_pred {",
                "    ($q:ident) => { let $q = \"id = $1\"; };",
                "}",
                "fn f() {",
                "    let q = \"community_id = $1\";",
                "    tracing::info!(q = %q);",
                send,
                "}",
            ],
        );
        assert!(foreign.is_empty(), "{foreign:?}");
        let foreign_bad = source_errors(
            "macro-rebind-foreign-bad",
            &[
                "macro_rules! replace_pred {",
                "    ($q:ident) => { let $q = \"id = $1\"; };",
                "}",
                "fn f() {",
                "    let q = \"id = $1\";",
                "    tracing::info!(q = %q);",
                send,
                "}",
            ],
        );
        assert_unfiltered(&foreign_bad);
    }

    #[test]
    fn a_file_a_macro_template_includes_is_still_checked() {
        fn errors(name: &str, path: &str, text: &str) -> Vec<String> {
            let source = format!(
                "macro_rules! run {{\n    () => {{ sqlx::query({path}!(\"query.sql\")) }};\n}}\nfn f() {{\n    let _ = run!();\n}}\n"
            );
            let scan = Tree::new(name, &[("src/lib.rs", &source), ("src/query.sql", text)]).scan();
            assert!(scan.errors.is_empty(), "{:?}", scan.errors);
            errors_of(scan)
        }
        let unscoped = "SELECT id FROM events WHERE id = $1";
        let scoped = "SELECT id FROM events WHERE community_id = $1";
        // The template sends a statement, so a call the lint cannot expand
        // is a dynamic site; the file is checked where it is included too.
        for (name, path) in [
            ("template-bare", "include_str"),
            ("template-std", "std::include_str"),
        ] {
            let bad = errors(&format!("{name}-bad"), path, unscoped);
            assert!(
                bad.iter().any(|error| error.contains("not filtered on")),
                "{path}: {bad:?}"
            );
            assert!(
                bad.iter().any(|error| error.contains("cannot see")),
                "{path}: {bad:?}"
            );
            let good = errors(&format!("{name}-good"), path, scoped);
            assert_dynamic(&good);
        }
    }

    #[test]
    fn a_macro_template_that_sends_a_statement_is_sql_whatever_its_text_looks_like() {
        let split = "macro_rules! run {\n    () => { sqlx::query(concat!(\"SEL\", \"ECT id FROM events WHERE id = $1\")) };\n}\npub(crate) use run;\n";
        let imported = "use sqlx::query;\nmacro_rules! run {\n    () => { query(\"x\") };\n}\npub(crate) use run;\n";
        let macro_form =
            "macro_rules! run {\n    () => { sqlx::query!(\"x\") };\n}\npub(crate) use run;\n";
        let as_form = "macro_rules! run {\n    () => { sqlx::query_as::<_, (i64,)>(\"x\") };\n}\npub(crate) use run;\n";
        let scalar = "macro_rules! run {\n    () => { sqlx::query_scalar::<_, i64>(\"x\") };\n}\npub(crate) use run;\n";
        let imported_as = "use sqlx::query_as;\nmacro_rules! run {\n    () => { query_as::<_, (i64,)>(\"x\") };\n}\npub(crate) use run;\n";
        let imported_scalar = "use sqlx::query_scalar;\nmacro_rules! run {\n    () => { query_scalar(\"x\") };\n}\npub(crate) use run;\n";
        let cases = [
            ("tmpl-as-bare", as_form, "    let _ = run!();"),
            ("tmpl-as-self", as_form, "    let _ = self::run!();"),
            ("tmpl-scalar-bare", scalar, "    let _ = run!();"),
            ("tmpl-scalar-self", scalar, "    let _ = self::run!();"),
            ("tmpl-imported-as-bare", imported_as, "    let _ = run!();"),
            (
                "tmpl-imported-as-self",
                imported_as,
                "    let _ = self::run!();",
            ),
            (
                "tmpl-imported-scalar-bare",
                imported_scalar,
                "    let _ = run!();",
            ),
            (
                "tmpl-imported-scalar-self",
                imported_scalar,
                "    let _ = self::run!();",
            ),
            ("tmpl-split-bare", split, "    let _ = run!();"),
            ("tmpl-split-self", split, "    let _ = self::run!();"),
            ("tmpl-imported-bare", imported, "    let _ = run!();"),
            ("tmpl-imported-self", imported, "    let _ = self::run!();"),
            ("tmpl-macro-bare", macro_form, "    let _ = run!();"),
            ("tmpl-macro-self", macro_form, "    let _ = self::run!();"),
        ];
        for (name, template, call) in cases {
            let source = format!("{template}fn f() {{\n{call}\n}}\n");
            let scan = Tree::new(name, &[("src/lib.rs", &source)]).scan();
            // Importing a `sqlx` query function is a scan error of its own,
            // and the report still holds the macro's dynamic site.
            let imports = template.starts_with("use sqlx::");
            assert_eq!(
                scan.errors
                    .iter()
                    .any(|error| error.contains("do not import")),
                imports,
                "{name}: {:?}",
                scan.errors
            );
            assert_eq!(
                scan.errors.is_empty(),
                !imports,
                "{name}: {:?}",
                scan.errors
            );
            let errors = errors_of(scan);
            assert!(
                errors.iter().any(|error| error.contains("cannot see")),
                "{name}: {errors:?}"
            );
        }
        // A template with no statement in it, called the same ways, is silent.
        let plain = "macro_rules! num {\n    () => { concat!(\"a\", \"b\") };\n}\npub(crate) use num;\nfn f() {\n    let _ = num!();\n    let _ = self::num!();\n}\n";
        let scan = Tree::new("tmpl-plain", &[("src/lib.rs", plain)]).scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let errors = errors_of(scan);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn a_block_const_of_the_name_makes_a_let_dynamic() {
        let send = "        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {pred}\")));";
        let shadowed = source_errors(
            "block-const-shadow",
            &[
                "fn f() {",
                "    let pred = \"community_id = $1\";",
                "    {",
                "        const pred: &str = \"id = $1\";",
                send,
                "    }",
                "}",
            ],
        );
        assert_dynamic(&shadowed);
        let shadowed_static = source_errors(
            "block-static-shadow",
            &[
                "fn f() {",
                "    let pred = \"community_id = $1\";",
                "    {",
                "        static pred: &str = \"id = $1\";",
                send,
                "    }",
                "}",
            ],
        );
        assert_dynamic(&shadowed_static);
        // A block const of another name leaves the capture alone.
        let other = source_errors(
            "block-const-other",
            &[
                "fn f() {",
                "    let pred = \"community_id = $1\";",
                "    {",
                "        const OTHER: &str = \"id = $1\";",
                send,
                "    }",
                "}",
            ],
        );
        assert!(other.is_empty(), "{other:?}");
        let other_bad = source_errors(
            "block-const-other-bad",
            &[
                "fn f() {",
                "    let pred = \"id = $1\";",
                "    {",
                "        const OTHER: &str = \"id = $1\";",
                send,
                "    }",
                "}",
            ],
        );
        assert_unfiltered(&other_bad);
    }

    #[test]
    fn a_sql_macro_called_by_a_path_the_lint_does_not_expand_is_dynamic() {
        let sql = "macro_rules! run {\n    () => { sqlx::query(\"SELECT id FROM events WHERE id = $1\") };\n}\npub(crate) use run;\n";
        let cases = [
            (
                "path-self",
                format!("{sql}fn f() {{\n    let _ = self::run!();\n}}\n"),
            ),
            (
                "path-super",
                format!("{sql}mod a {{\n    fn f() {{\n        let _ = super::run!();\n    }}\n}}\n"),
            ),
            (
                "path-relative",
                format!(
                    "mod m {{\n{sql}}}\nfn f() {{\n    let _ = m::run!();\n}}\n"
                ),
            ),
            (
                "path-deep",
                format!(
                    "mod a {{\n    pub(crate) mod b {{\n{sql}    }}\n}}\nfn f() {{\n    let _ = a::b::run!();\n}}\n"
                ),
            ),
        ];
        for (name, source) in &cases {
            let scan = Tree::new(name, &[("src/lib.rs", source)]).scan();
            assert!(scan.errors.is_empty(), "{name}: {:?}", scan.errors);
            assert_dynamic(&errors_of(scan));
        }
        // A macro that names no SQL, called by a path, stays silent.
        let quiet = "macro_rules! num {\n    () => { 1 };\n}\npub(crate) use num;\nfn f() {\n    let _ = self::num!();\n    let _ = a::b::num!();\n}\n";
        let scan = Tree::new("path-not-sql", &[("src/lib.rs", quiet)]).scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let errors = errors_of(scan);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn a_macro_call_is_dynamic_when_its_name_may_be_imported() {
        let unscoped =
            "macro_rules! unscoped {\n    () => { \"id = $1\" };\n}\npub(crate) use unscoped;\n";
        // A rename, relative or from the crate root: the decoy is the only
        // macro named `pred`, but not the one the call means.
        for (name, head) in [
            ("macro-alias", "use real::unscoped as pred;"),
            ("macro-alias-crate", "use crate::real::unscoped as pred;"),
            ("macro-alias-group", "use crate::real::{unscoped as pred};"),
        ] {
            let errors = macro_errors(name, head, unscoped);
            assert_dynamic(&errors);
        }
        // A named import that starts outside this crate, beside the decoy.
        let named = macro_errors("macro-named", "use real::pred;", "pub use ext::pred;\n");
        assert_dynamic(&named);
        // A glob that starts outside this crate.
        let glob = macro_errors("macro-glob", "use real::*;", "pub use ext::*;\n");
        assert_dynamic(&glob);
        // A glob inside a function body shadows the module's macros there.
        let local = macro_errors("macro-block-glob", "fn g() {\n    use ext::*;\n}", "");
        assert_dynamic(&local);
    }

    #[test]
    fn a_macro_a_module_re_exports_from_another_crate_is_dynamic() {
        // `real` re-exports a macro of another crate under the name of the
        // decoy; the caller imports it from `real`, by a crate path.
        let named = macro_errors(
            "macro-reexport",
            "use crate::real::pred;",
            "pub(crate) use ext::pred;\n",
        );
        assert_dynamic(&named);
        // The same through a glob that `real` re-exports, imported by name
        // or by glob.
        for (name, head) in [
            ("macro-reexport-glob-named", "use crate::real::pred;"),
            ("macro-reexport-glob-glob", "use crate::real::*;"),
        ] {
            let errors = macro_errors(name, head, "pub(crate) use ext::*;\n");
            assert_dynamic(&errors);
        }
        // A glob from another crate that is private to a block re-exports
        // nothing: a crate-path import of the decoy still expands it.
        let block = macro_errors(
            "macro-reexport-block",
            "use crate::decoy::pred;",
            "fn g() {\n    use ext::*;\n}\n",
        );
        assert!(block.is_empty(), "{block:?}");
        // A glob of a module of this crate is not another crate's.
        let local = macro_errors(
            "macro-reexport-local",
            "use crate::real::*;",
            "pub(crate) use crate::decoy::*;\n",
        );
        assert!(local.is_empty(), "{local:?}");
    }

    #[test]
    fn a_use_path_is_local_only_when_it_starts_with_crate_self_or_super() {
        // `real` has an unrelated module `ext`, and a module `metrics` has
        // the name of a dependency. A relative or `::` path names another
        // crate as far as the lint can tell.
        for (name, head, real) in [
            ("macro-abs", "use ::ext::pred;", "mod ext {}\n"),
            ("macro-rel", "use ext::pred;", "mod ext {}\n"),
            ("macro-dep", "use metrics::pred;", "mod metrics {}\n"),
            ("macro-rel-glob", "use real::*;", "pub use model::*;\n"),
        ] {
            let errors = macro_errors(name, head, real);
            assert_dynamic(&errors);
        }
        // `self::` and `super::` paths start in this crate.
        for (name, head) in [
            ("macro-self", "use self::pred;"),
            ("macro-super", "use super::decoy::pred;"),
        ] {
            let errors = macro_errors(name, head, "");
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
    }

    #[test]
    fn a_bare_builtin_macro_is_not_read_when_the_crate_may_have_replaced_it() {
        let send = |inner: &str| {
            format!(
                "fn f() {{\n    let _ = sqlx::query(sqlx::AssertSqlSafe(std::format!(\"SELECT id FROM events WHERE {{}}\", {inner})));\n}}\n"
            )
        };
        let run = |name: &str, head: &str, inner: &str| {
            let user = format!("{head}\n{}", send(inner));
            errors_of(
                Tree::new(
                    name,
                    &[
                        ("src/lib.rs", "mod real;\nmod user;\n"),
                        (
                            "src/real.rs",
                            "macro_rules! unscoped {\n    () => { \"id = $1\" };\n}\npub(crate) use unscoped;\n",
                        ),
                        ("src/user.rs", user.as_str()),
                    ],
                )
                .scan(),
            )
        };
        // The qualified `std::format!` is the control: the bare inner
        // `format!` is the built-in, and the statement is filtered.
        let control = run("builtin-control", "", "format!(\"community_id = $1\")");
        assert!(control.is_empty(), "{control:?}");
        // An alias, or a named import, of `format` replaces the bare name.
        for (name, head) in [
            ("builtin-alias", "use crate::real::unscoped as format;"),
            ("builtin-import", "use crate::real::format;"),
        ] {
            let errors = run(name, head, "format!(\"community_id = $1\")");
            assert_dynamic(&errors);
        }
        // So does a `macro_rules!` of that name anywhere in the crate.
        let defined = run(
            "builtin-defined",
            "macro_rules! format {\n    ($e:expr) => { \"id = $1\" };\n}",
            "format!(\"community_id = $1\")",
        );
        assert_dynamic(&defined);
        // The same for a bare `concat!` sent as the statement itself.
        let concat = errors_of(
            Tree::new(
                "builtin-concat",
                &[
                    ("src/lib.rs", "mod real;\nmod user;\n"),
                    (
                        "src/real.rs",
                        "macro_rules! unscoped {\n    () => { \"id = $1\" };\n}\npub(crate) use unscoped;\n",
                    ),
                    (
                        "src/user.rs",
                        "use crate::real::unscoped as concat;\nfn f() {\n    let _ = sqlx::query(concat!(\"SELECT id FROM events WHERE community_id = $1\"));\n}\n",
                    ),
                ],
            )
            .scan(),
        );
        assert_dynamic(&concat);
        // A macro that takes the literal and ignores it, through a const.
        let through_const = errors_of(
            Tree::new(
                "builtin-concat-const",
                &[
                    ("src/lib.rs", "mod real;\nmod user;\n"),
                    (
                        "src/real.rs",
                        "macro_rules! ignoring {\n    ($e:expr) => { \"id = $1\" };\n}\npub(crate) use ignoring;\n",
                    ),
                    (
                        "src/user.rs",
                        "use crate::real::ignoring as concat;\nconst Q: &str = concat!(\"SELECT id FROM events WHERE community_id = $1\");\nfn f() {\n    let _ = sqlx::query(Q);\n}\n",
                    ),
                ],
            )
            .scan(),
        );
        assert_dynamic(&through_const);
        // The built-in `concat!` of the same const is SQL like any other.
        let control = errors_of(
            Tree::new(
                "builtin-concat-const-control",
                &[
                    ("src/lib.rs", "mod user;\n"),
                    (
                        "src/user.rs",
                        "const Q: &str = concat!(\"SELECT id FROM events WHERE community_id = $1\");\nfn f() {\n    let _ = sqlx::query(Q);\n}\n",
                    ),
                ],
            )
            .scan(),
        );
        assert!(control.is_empty(), "{control:?}");
    }

    #[test]
    fn a_macro_call_without_an_import_that_could_shadow_it_still_expands() {
        // The one macro of the name, with no import at all.
        let own = |name: &str, filter: &str| {
            let user = format!(
                "macro_rules! pred {{\n    () => {{ \"{filter}\" }};\n}}\nfn f() {{\n    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {{}}\", pred!())));\n}}\n"
            );
            errors_of(
                Tree::new(
                    name,
                    &[
                        ("src/lib.rs", "mod user;\n"),
                        ("src/user.rs", user.as_str()),
                    ],
                )
                .scan(),
            )
        };
        let good = own("macro-own-good", "community_id = $1");
        assert!(good.is_empty(), "{good:?}");
        assert_unfiltered(&own("macro-own-bad", "id = $1"));
        // An import or glob that starts in this crate brings in only that
        // crate's macros: the one named `pred` (the decoy, here).
        for (name, head) in [
            ("macro-local-named", "use crate::decoy::pred;"),
            ("macro-local-glob", "use super::*;"),
            ("macro-local-self", "use crate::decoy::*;"),
        ] {
            let errors = macro_errors(name, head, "");
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
    }

    #[test]
    fn a_qualified_macro_call_is_dynamic_when_the_crate_renames_a_macro_to_its_name() {
        let call = |name: &str, real: &str| {
            errors_of(
                Tree::new(
                    name,
                    &[
                        (
                            "src/lib.rs",
                            "mod decoy;\nmod real;\nfn f() {\n    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {}\", crate::real::pred!())));\n}\n",
                        ),
                        (
                            "src/decoy.rs",
                            "macro_rules! pred {\n    () => { \"community_id = $1\" };\n}\n",
                        ),
                        ("src/real.rs", real),
                    ],
                )
                .scan(),
            )
        };
        // `crate::real::pred!` is `unscoped`, not the decoy `pred`.
        let renamed = call(
            "qualified-alias",
            "macro_rules! unscoped {\n    () => { \"id = $1\" };\n}\npub(crate) use unscoped as pred;\n",
        );
        assert_dynamic(&renamed);
        // With no rename, the qualified call still expands.
        let control = |name: &str, filter: &str| {
            let real = format!(
                "macro_rules! pred {{\n    () => {{ \"{filter}\" }};\n}}\npub(crate) use pred;\n"
            );
            errors_of(
                Tree::new(
                    name,
                    &[
                        (
                            "src/lib.rs",
                            "mod real;\nfn f() {\n    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {}\", crate::real::pred!())));\n}\n",
                        ),
                        ("src/real.rs", real.as_str()),
                    ],
                )
                .scan(),
            )
        };
        let good = control("qualified-plain-good", "community_id = $1");
        assert!(good.is_empty(), "{good:?}");
        assert_unfiltered(&control("qualified-plain-bad", "id = $1"));
    }

    #[test]
    fn a_resolved_concat_is_one_mention_by_its_joined_text() {
        let scan = scan_source(
            "concat-mentions",
            &[
                "fn split() {",
                "    let _ = concat!(\"SELECT * FROM relay_\", \"operators\");",
                "}",
                "fn whole() {",
                "    let _ = sqlx::query(concat!(\"SELECT * FROM relay_operators\", \" WHERE id = $1\"));",
                "}",
                "const BY_ID: &str = \"id = $1\";",
                "fn formatted() {",
                "    let _ = format!(\"SELECT * FROM relay_operators WHERE {BY_ID}\");",
                "}",
            ],
        );
        let mut found: Vec<(usize, String)> = scan
            .mentions
            .iter()
            .filter(|mention| mention.names("relay_operators"))
            .map(|mention| (mention.line, mention.item.clone()))
            .collect();
        found.sort();
        // One reference per call: the split name is found, the whole one is
        // not counted twice, and `format!` is read by its text as before.
        assert_eq!(
            found,
            [
                (2, "split".to_owned()),
                (5, "whole".to_owned()),
                (9, "formatted".to_owned()),
            ]
        );
    }

    #[test]
    fn a_renamed_macro_that_builds_sql_is_dynamic_under_its_new_name() {
        let scan = scan_source(
            "renamed-sqlish",
            &[
                "macro_rules! run { () => { sqlx::query(\"SELECT id FROM events WHERE id = $1\") }; }",
                "macro_rules! three { () => { 3 }; }",
                "pub(crate) use run as execute;",
                "pub(crate) use execute as go;",
                "pub(crate) use three as num;",
                "fn f() {",
                "    let _ = execute!();",
                "    let _ = go!();",
                "    let _ = num!();",
                "}",
            ],
        );
        // `num!` builds a number, so only the two renames of `run` need review.
        assert_eq!(
            all_sites(&scan),
            [
                (7, "dynamic: a macro the lint cannot expand".to_owned()),
                (8, "dynamic: a macro the lint cannot expand".to_owned()),
            ]
        );
    }

    #[test]
    fn a_macro_that_does_not_expand_is_dynamic_only_when_it_builds_sql() {
        let scan = scan_source(
            "unexpandable",
            &[
                "macro_rules! many {",
                "    ($($x:literal),*) => { concat!(\"SELECT \", $($x),*) };",
                "}",
                "macro_rules! count { ($($x:literal),*) => { 3 }; }",
                "macro_rules! arm { (a) => { \"SELECT 1\" }; }",
                "macro_rules! wrap { () => { concat!(\"SELECT \", many!(\"x\")) }; }",
                "fn f() {",
                "    let _ = many!(\"a\", \"b\");",
                "    let _ = count!(\"a\", \"b\");",
                "    let _ = arm!(b);",
                "    let _ = wrap!();",
                "    let _ = sqlx::query(count!(\"a\"));",
                "}",
            ],
        );
        assert_eq!(
            all_sites(&scan),
            [
                (8, "dynamic: a macro the lint cannot expand".to_owned()),
                (10, "dynamic: a macro the lint cannot expand".to_owned()),
                (11, "dynamic: a macro the lint cannot expand".to_owned()),
                (12, "dynamic: a macro the lint cannot expand".to_owned()),
            ]
        );
    }

    #[test]
    fn an_expanded_statement_is_checked_and_a_mark_that_no_longer_helps_fails() {
        let tenant: std::collections::HashSet<String> = ["events".to_owned()].into_iter().collect();
        let errors = |lines: &[&str]| {
            let scan = scan_source("checked", lines);
            crate::check(scan, &tenant).errors
        };
        let filtered = [
            "const SCOPE: &str = \"community_id = $1\";",
            "fn f() {",
            "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {SCOPE}\")));",
            "}",
        ];
        assert!(errors(&filtered).is_empty(), "{:?}", errors(&filtered));
        let unfiltered = [
            "const NOT_SCOPE: &str = \"id = $1\";",
            "fn f() {",
            "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {NOT_SCOPE}\")));",
            "}",
        ];
        assert_eq!(errors(&unfiltered).len(), 1, "{:?}", errors(&unfiltered));
        let stale = [
            "const SCOPE: &str = \"community_id = $1\";",
            "fn f() {",
            "    // scope-lint: manual: events filtered by SCOPE",
            "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {SCOPE}\")));",
            "}",
        ];
        let stale = errors(&stale);
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(
            stale[0].contains("covers no statement that needs it"),
            "{stale:?}"
        );
        let needed = [
            "fn f(extra: &str) {",
            "    // scope-lint: manual: events filtered below",
            "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE community_id = $1 AND {extra}\")));",
            "}",
        ];
        assert!(errors(&needed).is_empty(), "{:?}", errors(&needed));
    }

    /// The errors `check` reports for `scan`, with `events` tenant-owned.
    fn errors_of(scan: Scan) -> Vec<String> {
        let tenant: std::collections::HashSet<String> = ["events".to_owned()].into_iter().collect();
        crate::check(scan, &tenant).errors
    }

    fn source_errors(name: &str, lines: &[&str]) -> Vec<String> {
        errors_of(scan_source(name, lines))
    }

    fn assert_unfiltered(errors: &[String]) {
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("not filtered on"), "{errors:?}");
    }

    /// The statement is a dynamic site. Its template literal, with the
    /// `{}` placeholders still in it, is reported too: both need the one
    /// mark.
    fn assert_dynamic(errors: &[String]) {
        assert!(
            errors
                .iter()
                .any(|error| error.contains("builds SQL the lint cannot see")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .all(|error| error.contains("cannot see") || error.contains("cannot parse")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_shadowed_name_never_stands_for_the_outer_binding() {
        // The control: one binding, read.
        let safe = source_errors(
            "shadow-safe",
            &[
                "fn f() {",
                "    let p = \"community_id = $1\";",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {p}\")));",
                "}",
            ],
        );
        assert!(safe.is_empty(), "{safe:?}");
        // A block with a statement is not read, and the name is rebound.
        let block = source_errors(
            "shadow-block",
            &[
                "fn f() {",
                "    let p = \"community_id = $1\";",
                "    let q = { let p = \"id = $1\"; p };",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {q}\")));",
                "}",
            ],
        );
        assert_dynamic(&block);
        // A `match` arm that binds a name is not read.
        let arm = source_errors(
            "shadow-match",
            &[
                "fn f(input: &str) {",
                "    let p = \"community_id = $1\";",
                "    let q = match input { p => p };",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {q}\")));",
                "}",
            ],
        );
        assert_dynamic(&arm);
        // The same without the rebinding being in the arm's own name.
        let arm = source_errors(
            "shadow-match-other",
            &[
                "fn f(input: &str) {",
                "    let q = match input { other => other };",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {q}\")));",
                "}",
            ],
        );
        assert_dynamic(&arm);
        // A macro argument that names a local is not read as the const of
        // that name.
        let hygiene = source_errors(
            "shadow-macro-arg",
            &[
                "const FILTER: &str = \"id = $1\";",
                "macro_rules! pass { ($e:expr) => { $e }; }",
                "fn f() {",
                "    let FILTER = \"community_id = $1\";",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {}\", pass!(FILTER))));",
                "}",
            ],
        );
        assert_dynamic(&hygiene);
        // A name bound twice in a function is not read at all, even in
        // sibling blocks.
        let twice = source_errors(
            "shadow-twice",
            &[
                "fn f(c: bool) {",
                "    if c {",
                "        let p = \"community_id = $1\";",
                "        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {p}\")));",
                "    } else {",
                "        let p = \"id = $1\";",
                "        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {p}\")));",
                "    }",
                "}",
            ],
        );
        assert_eq!(
            twice.iter().filter(|e| e.contains("cannot see")).count(),
            2,
            "{twice:?}"
        );
        // `if let` and a closure parameter bind too.
        let if_let = source_errors(
            "shadow-if-let",
            &[
                "fn f(o: Option<&str>) {",
                "    let q = if let Some(p) = o { p } else { \"community_id = $1\" };",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {q}\")));",
                "}",
            ],
        );
        assert_dynamic(&if_let);
    }

    #[test]
    fn a_macro_arm_is_chosen_only_when_every_earlier_arm_is_proven_not_to_match() {
        let call = "    let _ = sqlx::query(concat!(\"SELECT id FROM events WHERE \", pred!(x)));";
        // Rust picks the first arm for `pred!(x)`, which is unfiltered; the
        // lint cannot match a repetition, so the site is dynamic.
        let repetition_first = source_errors(
            "arm-repeat-first",
            &[
                "macro_rules! pred {",
                "    ($($x:ident),*) => { \"id = $1\" };",
                "    ($x:tt) => { \"community_id = $1\" };",
                "}",
                "fn f() {",
                call,
                "}",
            ],
        );
        assert_dynamic(&repetition_first);
        // With the arms the other way round Rust picks `$x:tt`.
        let tt_first = scan_source(
            "arm-tt-first",
            &[
                "macro_rules! pred {",
                "    ($x:tt) => { \"community_id = $1\" };",
                "    ($($x:ident),*) => { \"id = $1\" };",
                "}",
                "fn f() {",
                call,
                "}",
            ],
        );
        // Exactly one statement is emitted, the scoped one: a call that
        // silently emitted nothing would also report no errors.
        assert_eq!(
            all_sites(&tt_first),
            [(
                6,
                "SELECT id FROM events WHERE community_id = $1".to_owned()
            )]
        );
        let errors = errors_of(tt_first);
        assert!(errors.is_empty(), "{errors:?}");
        // A fragment forwarded as an opaque expression does not match a
        // literal in the next macro, so Rust takes the second arm.
        let forwarded = source_errors(
            "arm-forwarded",
            &[
                "macro_rules! inner {",
                "    (\"a\") => { \"community_id = $1\" };",
                "    ($x:tt) => { \"id = $1\" };",
                "}",
                "macro_rules! outer { ($e:expr) => { inner!($e) }; }",
                "fn f() {",
                "    let _ = sqlx::query(concat!(\"SELECT id FROM events WHERE \", outer!(\"a\")));",
                "}",
            ],
        );
        assert!(!forwarded.is_empty(), "{forwarded:?}");
    }

    #[test]
    fn a_block_fragment_is_a_brace_group_and_nothing_else() {
        let lines = |call: &'static str| {
            [
                "macro_rules! pred {",
                "    ($b:block) => { \"community_id = $1\" };",
                "    ($x:ident) => { \"id = $1\" };",
                "}",
                "fn f() {",
                call,
                "}",
            ]
        };
        let ident = source_errors(
            "block-ident",
            &lines("    let _ = sqlx::query(concat!(\"SELECT id FROM events WHERE \", pred!(x)));"),
        );
        assert_unfiltered(&ident);
        let block = source_errors(
            "block-block",
            &lines(
                "    let _ = sqlx::query(concat!(\"SELECT id FROM events WHERE \", pred!({})));",
            ),
        );
        assert!(block.is_empty(), "{block:?}");
    }

    #[test]
    fn a_path_names_the_item_it_means_or_the_site_is_dynamic() {
        // A trait default and a local const share a name.
        let default = source_errors(
            "path-trait",
            &[
                "const FILTER: &str = \"community_id = $1\";",
                "trait Scoped {",
                "    const FILTER: &str = \"id = $1\";",
                "    fn go<X: Scoped>() {",
                "        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {}\", X::FILTER)));",
                "        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {}\", Self::FILTER)));",
                "    }",
                "}",
            ],
        );
        assert_dynamic(&default);
        assert_eq!(
            default.iter().filter(|e| e.contains("cannot see")).count(),
            2,
            "{default:?}"
        );
        // An associated const is not what the bare name means.
        let bare = source_errors(
            "path-bare",
            &[
                "struct S;",
                "impl S {",
                "    const FILTER: &str = \"community_id = $1\";",
                "}",
                "const OTHER: &str = \"id = $1\";",
                "fn f() {",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {}\", FILTER)));",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {}\", OTHER)));",
                "}",
            ],
        );
        assert!(bare.iter().any(|e| e.contains("cannot see")), "{bare:?}");
        assert!(
            bare.iter().any(|e| e.contains("not filtered on")),
            "{bare:?}"
        );
        // An imported name is not followed.
        let imported = errors_of(
            Tree::new(
                "path-import",
                &[
                    (
                        "src/lib.rs",
                        "mod other;\nuse other::FILTER;\nfn f() {\n    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {FILTER}\")));\n}\n",
                    ),
                    ("src/other.rs", "pub const FILTER: &str = \"community_id = $1\";\n"),
                ],
            )
            .scan(),
        );
        assert_dynamic(&imported);
    }

    /// A crate whose `src/lib.rs` is `lib` and `src/other.rs` is
    /// `pub const FILTER: &str = "<other>";`, scanned and checked.
    fn bare_name_errors(name: &str, lib: &str, other: &str) -> Vec<String> {
        let other = format!("pub const FILTER: &str = \"{other}\";\n");
        errors_of(
            Tree::new(
                name,
                &[("src/lib.rs", lib), ("src/other.rs", other.as_str())],
            )
            .scan(),
        )
    }

    /// A function `f` that sends `{FILTER}`; `before` is put ahead of the call.
    fn send_filter(before: &str) -> String {
        format!(
            "fn f() {{\n    {before}\n    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {{FILTER}}\")));\n}}\n"
        )
    }

    #[test]
    fn a_bare_name_the_module_imports_is_dynamic() {
        let send = send_filter("");
        // `use other::FILTER` brings in an unscoped predicate; the decoy in
        // the nested module is the only const of that name in the file, but
        // not what `{FILTER}` means.
        let decoy = bare_name_errors(
            "bare-decoy-import",
            &format!(
                "mod other;\nmod decoy {{\n    pub const FILTER: &str = \"community_id = $1\";\n}}\nuse other::FILTER;\n{send}"
            ),
            "id = $1",
        );
        assert_dynamic(&decoy);
        // A function-local `use` counts for the whole module.
        let local_use = bare_name_errors(
            "bare-fn-use",
            &format!(
                "mod other;\nconst FILTER: &str = \"community_id = $1\";\nfn g() {{\n    use other::FILTER;\n}}\n{send}"
            ),
            "id = $1",
        );
        assert_dynamic(&local_use);
        // A const of a nested module that the parent imports.
        let nested = bare_name_errors(
            "bare-nested",
            &format!(
                "mod other;\nmod inner {{\n    pub const FILTER: &str = \"community_id = $1\";\n}}\nuse inner::FILTER;\n{send}"
            ),
            "id = $1",
        );
        assert_dynamic(&nested);
    }

    #[test]
    fn a_bare_name_in_a_module_with_a_glob_import_is_dynamic() {
        let send = send_filter("");
        // The root const is the only one in its own module, but `use
        // super::*` is in the module of the call.
        let outer = bare_name_errors(
            "bare-glob-outer",
            &format!(
                "mod other;\nconst FILTER: &str = \"id = $1\";\nmod inner {{\n    use super::*;\n    {send}}}\n"
            ),
            "id = $1",
        );
        assert_dynamic(&outer);
        // A sibling function's local const is not what `f` means.
        let sibling = bare_name_errors(
            "bare-glob-sibling",
            &format!(
                "mod other;\nconst FILTER: &str = \"id = $1\";\nmod inner {{\n    use super::*;\n    fn g() {{\n        const FILTER: &str = \"community_id = $1\";\n    }}\n    {send}}}\n"
            ),
            "id = $1",
        );
        assert_dynamic(&sibling);
        // An expired inner block's const is not in scope at the call.
        let expired = bare_name_errors(
            "bare-glob-expired",
            &format!(
                "mod other;\nconst FILTER: &str = \"id = $1\";\nmod inner {{\n    use super::*;\n    {}}}\n",
                send_filter("{ const FILTER: &str = \"community_id = $1\"; }")
            ),
            "id = $1",
        );
        assert_dynamic(&expired);
        // A glob inside a function body shadows the module's items there,
        // even a module-level const of the same module.
        let local_glob = bare_name_errors(
            "bare-fn-glob",
            &format!(
                "mod other;\nconst FILTER: &str = \"community_id = $1\";\nfn g() {{\n    use other::*;\n}}\n{send}"
            ),
            "id = $1",
        );
        assert_dynamic(&local_glob);
        // The glob is at module level, but the one const of the name in the
        // file is a function's local: the glob's item is what `f` means.
        let glob_local = bare_name_errors(
            "bare-glob-local",
            &format!(
                "mod other;\nuse other::*;\nfn g() {{\n    const FILTER: &str = \"community_id = $1\";\n}}\n{send}"
            ),
            "id = $1",
        );
        assert_dynamic(&glob_local);
        // The one const is an item of another module than the call's.
        let glob_nested = bare_name_errors(
            "bare-glob-nested",
            &format!(
                "mod other;\nuse other::*;\nmod decoy {{\n    pub const FILTER: &str = \"community_id = $1\";\n}}\n{send}"
            ),
            "id = $1",
        );
        assert_dynamic(&glob_nested);
    }

    #[test]
    fn two_consts_of_a_name_in_the_file_stay_dynamic() {
        // An alias in a function body: the local `P` is what `FILTER` means,
        // not the module's.
        let alias = bare_name_errors(
            "bare-alias",
            &format!(
                "mod other;\nconst P: &str = \"community_id = $1\";\n{}",
                send_filter("const P: &str = \"id = $1\";\n    const FILTER: &str = P;")
            ),
            "id = $1",
        );
        assert_dynamic(&alias);
        // An expired inner block beside a module const, without any glob.
        let expired = bare_name_errors(
            "bare-expired",
            &format!(
                "mod other;\nconst FILTER: &str = \"id = $1\";\n{}",
                send_filter("{ const FILTER: &str = \"community_id = $1\"; }")
            ),
            "id = $1",
        );
        assert_dynamic(&expired);
    }

    #[test]
    fn a_bare_name_with_one_const_and_no_import_still_resolves() {
        // At the crate root, in an inline module, and in a function body:
        // the one const of the name is what the name means.
        let at_root = |filter: &str| {
            format!(
                "mod other;\nconst FILTER: &str = \"{filter}\";\n{}",
                send_filter("")
            )
        };
        let in_module = |filter: &str| {
            format!(
                "mod other;\nmod inner {{\n    const FILTER: &str = \"{filter}\";\n    {}}}\n",
                send_filter("")
            )
        };
        let in_function = |filter: &str| {
            format!(
                "mod other;\n{}",
                send_filter(&format!("const FILTER: &str = \"{filter}\";"))
            )
        };
        // A module-level glob does not shadow the module's own item.
        let in_glob_module = |filter: &str| {
            format!(
                "mod other;\nmod inner {{\n    use super::*;\n    const FILTER: &str = \"{filter}\";\n    {}}}\n",
                send_filter("")
            )
        };
        type Case<'a> = (&'a str, &'a dyn Fn(&str) -> String);
        let cases: [Case; 4] = [
            ("bare-one-glob-module", &in_glob_module),
            ("bare-one-root", &at_root),
            ("bare-one-module", &in_module),
            ("bare-one-function", &in_function),
        ];
        for (name, lib) in cases {
            let good = bare_name_errors(&format!("{name}-good"), &lib("community_id = $1"), "x");
            assert!(good.is_empty(), "{name}: {good:?}");
            let bad = bare_name_errors(&format!("{name}-bad"), &lib("id = $1"), "x");
            assert_unfiltered(&bad);
        }
    }

    #[test]
    fn a_crate_path_in_a_macro_means_the_item_of_that_module_not_one_of_that_name() {
        let tree = |name: &str, defs: &str, user: &str| {
            errors_of(
                Tree::new(
                    name,
                    &[
                        (
                            "src/lib.rs",
                            "mod defs;\nmod user;\nmacro_rules! scoped {\n    () => { format!(\"SELECT id FROM events WHERE {}\", $crate::defs::FILTER) };\n}\n",
                        ),
                        ("src/defs.rs", defs),
                        ("src/user.rs", user),
                    ],
                )
                .scan(),
            )
        };
        let call = "fn f() {\n    let _ = sqlx::query(sqlx::AssertSqlSafe(scoped!()));\n}\n";
        let user = format!("const FILTER: &str = \"{{}}\";\n{call}");
        // The module's const filters; the colliding one beside the call
        // does not, and is not what the path means.
        let good = tree(
            "crate-path-good",
            "pub const FILTER: &str = \"community_id = $1\";\n",
            &user.replace("{}", "id = $1"),
        );
        assert!(good.is_empty(), "{good:?}");
        // The reverse: the colliding const filters, the module's does not.
        let bad = tree(
            "crate-path-bad",
            "pub const FILTER: &str = \"id = $1\";\n",
            &user.replace("{}", "community_id = $1"),
        );
        assert_unfiltered(&bad);
    }

    #[test]
    fn a_format_argument_that_runs_code_is_visited_not_hidden() {
        let nested = source_errors(
            "nested-delete",
            &[
                "async fn f(conn: &mut Conn) {",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(",
                "        \"SELECT id FROM events WHERE community_id = $1 AND {}\",",
                "        { sqlx::query(\"DELETE FROM events\").execute(conn).await.ok(); 1 }",
                "    )));",
                "}",
            ],
        );
        // The DELETE is reported even though the outer statement is safe.
        assert!(
            nested
                .iter()
                .any(|error| error.contains("events not filtered on")),
            "{nested:?}"
        );
        // A call among the arguments makes the statement dynamic.
        let call = source_errors(
            "nested-call",
            &[
                "fn f() {",
                "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE community_id = $1 AND {}\", helper())));",
                "}",
            ],
        );
        assert_dynamic(&call);
    }

    /// `arms` statements over one `match`, as source lines.
    fn match_arms(arms: usize) -> Vec<String> {
        let mut lines = vec![
            "fn f(n: u8) {".to_owned(),
            "    let p = match n {".to_owned(),
        ];
        for arm in 0..arms - 1 {
            lines.push(format!(
                "        {arm} => \"community_id = $1 AND a = {arm}\","
            ));
        }
        lines.push("        _ => \"community_id = $1 AND a = x\",".to_owned());
        lines.push("    };".to_owned());
        lines.push(
            "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {p}\")));"
                .to_owned(),
        );
        lines.push("}".to_owned());
        lines
    }

    #[test]
    fn branches_are_capped_at_thirty_two_distinct_statements() {
        let lines = |arms| match_arms(arms);
        let at_cap = lines(32);
        let scan = scan_source(
            "cap-32",
            &at_cap.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert_eq!(scan.sites.len(), 32);
        assert!(scan
            .sites
            .iter()
            .all(|site| matches!(site.kind, SiteKind::Sql(_))));
        let over = lines(33);
        let scan = scan_source(
            "cap-33",
            &over.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let sites = all_sites(&scan);
        assert!(
            sites
                .iter()
                .any(|(_, text)| text == "dynamic: AssertSqlSafe"),
            "{sites:?}"
        );
        // Only the template, never a variant, is left as SQL.
        assert!(
            sites.iter().all(|(_, text)| !text.contains("a = 0")),
            "{sites:?}"
        );
    }

    #[test]
    fn repeated_rebinding_is_deduplicated_and_capped() {
        // The same name rebound is never read, however often.
        let mut lines = vec![
            "fn f(c: bool) {".to_owned(),
            "    let p = \"community_id = $1\";".to_owned(),
        ];
        for _ in 0..40 {
            lines.push("    let p = if c { p } else { p };".to_owned());
        }
        lines.push(
            "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {p}\")));"
                .to_owned(),
        );
        lines.push("}".to_owned());
        let source: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_dynamic(&source_errors("rebind-same-name", &source));
        // Distinct names that join the same text stay one variant.
        let mut lines = vec![
            "fn f(c: bool) {".to_owned(),
            "    let p0 = \"community_id = $1\";".to_owned(),
        ];
        for n in 1..=40 {
            lines.push(format!(
                "    let p{n} = if c {{ p{} }} else {{ p{} }};",
                n - 1,
                n - 1
            ));
        }
        lines.push(
            "    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {p40}\")));"
                .to_owned(),
        );
        lines.push("}".to_owned());
        let source: Vec<&str> = lines.iter().map(String::as_str).collect();
        let scan = scan_source("rebind-dedupe", &source);
        assert_eq!(
            all_sites(&scan),
            [(
                43,
                "SELECT id FROM events WHERE community_id = $1".to_owned()
            )]
        );
        // Variants that multiply are capped: 2, 4, 16, then 256.
        let growth = |last: &str| {
            let lines = [
                "fn f(c: bool) {".to_owned(),
                "    let a = if c { \"community_id = $1 AND x\" } else { \"community_id = $1 AND y\" };".to_owned(),
                "    let b = format!(\"{a} {a}\");".to_owned(),
                "    let d = format!(\"{b} {b}\");".to_owned(),
                "    let e = format!(\"{d} {d}\");".to_owned(),
                format!("    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(\"SELECT id FROM events WHERE {{{last}}}\")));"),
                "}".to_owned(),
            ];
            let source: Vec<&str> = lines.iter().map(String::as_str).collect();
            all_sites(&scan_source("rebind-growth", &source))
        };
        assert_eq!(growth("d").len(), 16);
        let over = growth("e");
        assert!(
            over.iter()
                .any(|(_, text)| text == "dynamic: AssertSqlSafe"),
            "{over:?}"
        );
        assert!(
            over.iter().all(|(_, text)| !text.contains("AND x")),
            "{over:?}"
        );
    }

    #[test]
    fn mentions_record_literals_includes_and_path_segments_with_their_item() {
        let tree = Tree::new(
            "mentions",
            &[
                (
                    "src/lib.rs",
                    concat!(
                        "mod other;\n",
                        "use crate::store::moved as m;\n",
                        "const A: &str = \"not sql: moved\";\n",
                        "fn f() { let _ = include_str!(\"x.sql\"); crate::store::moved::go(); }\n",
                        "fn g() { let _ = concat!(\"a \", \"moved\"); }\n",
                        "#[cfg(test)]\n",
                        "fn t() { let _ = \"moved\"; }\n",
                    ),
                ),
                ("src/x.sql", "SELECT 1 FROM moved"),
                ("src/other.rs", "fn h() { let _ = \"moved\"; }\n"),
            ],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let mut found: Vec<(String, usize, String)> = scan
            .mentions
            .iter()
            .filter(|mention| mention.names("moved"))
            .map(|mention| {
                (
                    mention
                        .file
                        .file_name()
                        .expect("file name")
                        .to_string_lossy()
                        .into_owned(),
                    mention.line,
                    mention.item.clone(),
                )
            })
            .collect();
        found.sort();
        let at = |file: &str, line: usize, item: &str| (file.to_owned(), line, item.to_owned());
        assert_eq!(
            found,
            [
                at("lib.rs", 2, ""),
                at("lib.rs", 3, "A"),
                at("lib.rs", 4, "f"),
                at("lib.rs", 4, "f"),
                at("lib.rs", 5, "g"),
                at("other.rs", 1, "h"),
            ]
        );
    }

    #[test]
    fn a_mention_names_whole_identifiers_only() {
        let mention = |text: &str| Mention {
            file: PathBuf::new(),
            line: 1,
            item: String::new(),
            text: text.to_owned(),
        };
        assert!(mention("DELETE FROM moved WHERE").names("moved"));
        assert!(mention("\"moved\" =>").names("moved"));
        assert!(!mention("list_moved(").names("moved"));
        assert!(!mention("moved_audit").names("moved"));
    }

    #[test]
    fn sql_detection_needs_a_keyword_in_upper_case_or_text_that_parses() {
        assert!(is_sql("  SELECT 1"));
        assert!(is_sql("-- why\nWITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(is_sql("/* why */ SELECT 1"));
        assert!(is_sql("TRUNCATE t"));
        assert!(is_sql(
            "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE"
        ));
        assert!(is_sql("select id from t where community_id = $1"));
        assert!(is_sql("/* why */\n  delete from t"));
        assert!(is_sql("TABLE events"));
        assert!(is_sql("COPY events TO STDOUT"));
        assert!(is_sql("EXPLAIN SELECT 1"));
        assert!(is_sql("(SELECT 1) UNION (SELECT 2)"));
        assert!(!is_sql("select a channel first"));
        assert!(!is_sql("update failed for channel"));
        assert!(!is_sql("UPDATED rows"));
        assert!(!is_sql("SELECTED"));
    }

    fn migrator_lines(scan: &Scan) -> Vec<usize> {
        scan.errors
            .iter()
            .filter(|error| error.contains(MIGRATOR_HOME))
            .map(|error| {
                error
                    .split(':')
                    .nth(1)
                    .expect("line")
                    .parse()
                    .expect("number")
            })
            .collect()
    }

    /// A tree laid out as `crates/<name>/src/...`, scanned from that
    /// crate's `src/lib.rs`.
    fn crate_scan(tree: &Tree, name: &str) -> Scan {
        scan(&tree.0.join(format!("crates/{name}/src/lib.rs")))
    }

    const HOME: &str = "static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!(\"x\");\n";

    #[test]
    fn a_migrator_outside_its_home_fails() {
        let tree = Tree::new(
            "migrator-outside",
            &[
                ("crates/buzz-relay/src/lib.rs", "mod other;\nmod runtime;\n"),
                ("crates/buzz-relay/src/runtime/mod.rs", "mod migration;\n"),
                // Only buzz-db's copy of this path is the home.
                ("crates/buzz-relay/src/runtime/migration.rs", HOME),
                (
                    "crates/buzz-relay/src/other.rs",
                    concat!(
                        "use sqlx::migrate::Migrator;\n",
                        "use sqlx::migrate as m;\n",
                        "static A: sqlx::migrate::Migrator = sqlx::migrate!(\"./m\");\n",
                        "fn f() { let _ = sqlx::migrate::Migrator::with_migrations(v); }\n",
                        "fn g() { tokio::join!(migrate!(\"x\")); }\n",
                        "#[cfg(test)]\n",
                        "fn t() { let _ = sqlx::migrate!(\"x\"); }\n",
                    ),
                ),
            ],
        );
        let mut lines = migrator_lines(&crate_scan(&tree, "buzz-relay"));
        lines.sort();
        assert_eq!(lines, [1, 1, 1, 2, 3, 3, 4, 5]);
    }

    #[test]
    fn a_second_or_public_migrator_in_its_home_fails() {
        let tree = Tree::new(
            "migrator-home-extra",
            &[
                ("crates/buzz-db/src/lib.rs", "mod runtime;\n"),
                ("crates/buzz-db/src/runtime/mod.rs", "mod migration;\n"),
                (
                    "crates/buzz-db/src/runtime/migration.rs",
                    concat!(
                        "pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!(\"x\");\n",
                        "fn f() { let _ = sqlx::migrate!(\"x\").run(p); }\n",
                    ),
                ),
            ],
        );
        let mut lines = migrator_lines(&crate_scan(&tree, "buzz-db"));
        lines.sort();
        assert_eq!(lines, [1, 1, 2]);
    }

    #[test]
    fn a_migrator_in_its_home_and_migrate_errors_pass() {
        let tree = Tree::new(
            "migrator-home",
            &[
                ("crates/buzz-db/src/lib.rs", "mod runtime;\nmod error;\n"),
                ("crates/buzz-db/src/runtime/mod.rs", "mod migration;\n"),
                ("crates/buzz-db/src/runtime/migration.rs", HOME),
                (
                    "crates/buzz-db/src/error.rs",
                    "use sqlx::migrate::MigrateError;\nfn f(_: sqlx::migrate::MigrateError) {}\n",
                ),
            ],
        );
        let scan = crate_scan(&tree, "buzz-db");
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
    }
}
