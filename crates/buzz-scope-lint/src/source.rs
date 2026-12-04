//! Finds the SQL a crate sends: string literals, `include_str!` files and the
//! call sites that build SQL at run time.
//!
//! The walk starts at `src/lib.rs` and follows `mod` declarations, so it sees
//! exactly the production modules. Items behind `#[cfg(test)]` (or a `cfg`
//! that needs `test`) are skipped, together with any module file they
//! declare.
//!
//! A string literal is SQL when it is the text argument of a `sqlx`
//! query call, or when it starts with a statement keyword (after comments)
//! and either the keyword is upper case or the text parses as SQL.
//!
//! A function whose body starts its work with `scope.fleet_key()?;`, on a
//! parameter of type `Scope`, has declared `Scope::Fleet` work, so its sites
//! after that line are marked [`Site::fleet`].
//!
//! Text passed to `QueryBuilder::new` or `with_arguments`, and text passed
//! to a `push` call in a function that builds or takes a `QueryBuilder`, is
//! a fragment of a dynamic statement, not a statement of its own: the
//! `QueryBuilder` site already needs a `manual` comment. A function that
//! takes a `&mut QueryBuilder` is a site of its own.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Span, TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ExprCall, ExprMethodCall, Item, ItemMod, LitStr, Macro, Meta};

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

/// A `// scope-lint: <mark>: <reason>` comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Annotation {
    pub file: PathBuf,
    pub line: usize,
    pub mark: Mark,
    pub reason: String,
    /// The last line the annotation covers (see [`covers`](Self::covers)).
    pub end_line: usize,
    /// The annotation sits inside a block, rather than above an item.
    pub in_block: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mark {
    /// The author checked by hand that SQL the lint cannot check filters
    /// on the community key.
    Manual,
    /// The statement works across communities by design.
    Fleet,
}

impl Mark {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "manual" => Some(Self::Manual),
            "fleet" => Some(Self::Fleet),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Fleet => "fleet",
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
    pub annotations: Vec<Annotation>,
    /// Problems with the source itself: unreadable files, malformed
    /// annotations.
    pub errors: Vec<String>,
}

/// Walks the crate whose `src/lib.rs` is at `lib`.
pub fn scan(lib: &Path) -> Scan {
    let mut scan = Scan::default();
    let mut queue = vec![(lib.to_path_buf(), module_dir(lib))];
    let mut seen = BTreeSet::new();
    while let Some((file, dir)) = queue.pop() {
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
            sites: Vec::new(),
            spans: Vec::new(),
            modules: Vec::new(),
            errors: Vec::new(),
            fragment: 0,
            functions: Vec::new(),
        };
        walker.visit_file(&parsed);
        scan.annotations
            .extend(annotations(&file, &text, &walker.spans, &mut scan.errors));
        scan.sites.extend(walker.sites);
        scan.errors.extend(walker.errors);
        queue.extend(walker.modules);
    }
    scan.sites
        .sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    scan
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
    start: usize,
    end: usize,
    /// True for `{ … }` blocks, false for items.
    block: bool,
}

struct Walker {
    file: PathBuf,
    /// Directories that `mod x;` resolves against, innermost last.
    dirs: Vec<PathBuf>,
    sites: Vec<Site>,
    spans: Vec<Range>,
    modules: Vec<(PathBuf, PathBuf)>,
    errors: Vec<String>,
    /// Above zero while visiting the arguments of a `QueryBuilder` call.
    /// Text there is a fragment of a dynamic statement, which needs a
    /// `manual` comment anyway, not a statement of its own.
    fragment: usize,
    /// The functions being visited, innermost last.
    functions: Vec<Function>,
}

/// What the lint knows about the function it is in.
struct Function {
    /// The line of its `scope.fleet_key()?;` statement, if it has one.
    fleet_after: Option<usize>,
    /// It builds or takes a `QueryBuilder`, so its `push` arguments are
    /// fragments.
    builder: bool,
}

impl Walker {
    fn site(&mut self, span: Span, kind: SiteKind) {
        self.sites.push(Site {
            file: self.file.clone(),
            line: span.start().line,
            kind,
            fleet: self
                .functions
                .last()
                .and_then(|function| function.fleet_after)
                .is_some_and(|after| span.start().line > after),
        });
    }

    fn literal(&mut self, span: Span, value: String) {
        if self.fragment == 0 && is_sql(&value) {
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
        self.functions.push(Function {
            fleet_after: fleet_after(sig, block),
            builder: takes_builder || builds_query_builder(block),
        });
        visit(self);
        self.functions.pop();
    }

    fn tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        for (index, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Group(group) => {
                    // A `{ }` or `( )` group in a macro body, such as a
                    // `macro_rules!` arm, is a block for comment reach.
                    if matches!(
                        group.delimiter(),
                        proc_macro2::Delimiter::Brace | proc_macro2::Delimiter::Parenthesis
                    ) {
                        self.range(group.span(), true);
                    }
                    self.tokens(group.stream());
                }
                TokenTree::Literal(literal) => {
                    let stream = TokenStream::from(TokenTree::Literal(literal.clone()));
                    if let Ok(literal) = syn::parse2::<LitStr>(stream) {
                        self.literal(literal.span(), literal.value());
                    }
                }
                TokenTree::Ident(ident) if ident == "AssertSqlSafe" => {
                    self.site(ident.span(), SiteKind::Dynamic("AssertSqlSafe"));
                }
                TokenTree::Ident(ident) if ident == "include_str" => {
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
            Ok(text) => self.literal(span, text),
            Err(error) => self.errors.push(format!(
                "{}:{}: cannot read {}: {error}",
                self.file.display(),
                span.start().line,
                target.display()
            )),
        }
    }

    fn range(&mut self, span: Span, block: bool) {
        self.spans.push(Range {
            start: span.start().line,
            end: span.end().line,
            block,
        });
    }
}

impl<'ast> Visit<'ast> for Walker {
    fn visit_item(&mut self, item: &'ast Item) {
        if item_attrs(item).is_some_and(|attrs| is_test_only(attrs)) {
            return;
        }
        self.range(syn::spanned::Spanned::span(item), false);
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs = match item {
            syn::ImplItem::Const(item) => &item.attrs,
            syn::ImplItem::Fn(item) => &item.attrs,
            syn::ImplItem::Type(item) => &item.attrs,
            syn::ImplItem::Macro(item) => &item.attrs,
            _ => return visit::visit_impl_item(self, item),
        };
        if is_test_only(attrs) {
            return;
        }
        self.range(syn::spanned::Spanned::span(item), false);
        visit::visit_impl_item(self, item);
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        let name = module.ident.to_string();
        let dir = self.dirs.last().cloned().unwrap_or_default();
        match &module.content {
            Some((_, items)) => {
                self.dirs.push(dir.join(&name));
                for item in items {
                    self.visit_item(item);
                }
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
                self.modules.push((file, child_dir));
            }
        }
    }

    // Doc comments and attribute arguments are not SQL the crate sends.
    fn visit_attribute(&mut self, _attr: &'ast Attribute) {}

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.range(block.brace_token.span.join(), true);
        visit::visit_block(self, block);
    }

    fn visit_lit_str(&mut self, literal: &'ast LitStr) {
        self.literal(literal.span(), literal.value());
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        if mac.path.is_ident("include_str") {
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
                && matches!(
                    last,
                    Some(
                        "query"
                            | "query_as"
                            | "query_scalar"
                            | "query_with"
                            | "query_as_with"
                            | "query_scalar_with"
                            | "raw_sql"
                    )
                );
            if let (true, Some(Expr::Lit(text))) = (executes, call.args.first()) {
                if let syn::Lit::Str(text) = &text.lit {
                    if self.fragment == 0 {
                        self.site(text.span(), SiteKind::Sql(text.value()));
                    }
                    for arg in call.args.iter().skip(1) {
                        self.visit_expr(arg);
                    }
                    return;
                }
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

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.function(&item.sig, &item.block, |walker| {
            visit::visit_impl_item_fn(walker, item)
        });
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        // `QueryBuilder::push` text is a fragment too, in a function that
        // has a builder.
        let builder = self
            .functions
            .last()
            .is_some_and(|function| function.builder);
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

/// The line of a top-level `<param>.fleet_key()?;` statement in `block`,
/// where `<param>` is a parameter of type `Scope`. The check returns early
/// for any other scope, so only the lines after it run with `Scope::Fleet`.
fn fleet_after(sig: &syn::Signature, block: &syn::Block) -> Option<usize> {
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
    block.stmts.iter().find_map(|stmt| {
        let syn::Stmt::Expr(Expr::Try(attempt), Some(semi)) = stmt else {
            return None;
        };
        let Expr::MethodCall(call) = &*attempt.expr else {
            return None;
        };
        let Expr::Path(receiver) = &*call.receiver else {
            return None;
        };
        let named = receiver
            .path
            .get_ident()
            .is_some_and(|ident| scopes.iter().any(|scope| ident == scope));
        (named && call.method == "fleet_key" && call.args.is_empty())
            .then(|| semi.span.start().line)
    })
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

/// True when `block` calls `QueryBuilder::new` or `with_arguments`.
fn builds_query_builder(block: &syn::Block) -> bool {
    struct Finder(bool);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
            let segments = &path.path.segments;
            self.0 |= segments
                .iter()
                .any(|segment| segment.ident == "QueryBuilder")
                && segments.last().is_some_and(|segment| {
                    segment.ident == "new" || segment.ident == "with_arguments"
                });
        }
    }
    let mut finder = Finder(false);
    finder.visit_block(block);
    finder.0
}

/// Statement keywords a SQL literal can start with.
const KEYWORDS: [&str; 8] = [
    "SELECT", "INSERT", "UPDATE", "DELETE", "WITH", "TRUNCATE", "MERGE", "COPY",
];

/// True when `text` starts with a SQL statement keyword, after leading
/// whitespace, `--` comments and `/* */` comments. An upper-case keyword is
/// enough. Lower-case text is often prose (log and error messages), so it
/// counts only when it parses as SQL.
pub fn is_sql(text: &str) -> bool {
    let mut rest = text.trim_start();
    loop {
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, after)| after);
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

/// `#[cfg(test)]`, `#[cfg(any(test, …))]` and `#[test]` mark test code.
/// A `cfg` that names `test` inside `not(…)` does not.
fn is_test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("test") {
            return true;
        }
        if !attr.path().is_ident("cfg") {
            return false;
        }
        match &attr.meta {
            Meta::List(list) => cfg_needs_test(&list.tokens.to_string()),
            _ => false,
        }
    })
}

fn cfg_needs_test(cfg: &str) -> bool {
    let cfg = cfg.replace(' ', "");
    let names_test = cfg.split([',', '(', ')']).any(|part| part == "test");
    cfg == "test" || ((cfg.starts_with("any(") || cfg.starts_with("all(")) && names_test)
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
    ranges: &[Range],
    errors: &mut Vec<String>,
) -> Vec<Annotation> {
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let Some((_, comment)) = line.split_once("//") else {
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
                "{}:{number}: write `// scope-lint: manual|fleet: <reason>`",
                file.display()
            ));
            continue;
        };
        let (end_line, in_block) = reach(number, ranges);
        found.push(Annotation {
            file: file.to_path_buf(),
            line: number,
            mark,
            reason: reason.to_owned(),
            end_line,
            in_block,
        });
    }
    found
}

/// The end of the innermost block that contains `line`, or the end of the
/// first item that starts after it; and whether it is a block.
fn reach(line: usize, ranges: &[Range]) -> (usize, bool) {
    let enclosing = ranges
        .iter()
        .filter(|range| range.block && range.start < line && line < range.end)
        .min_by_key(|range| range.end - range.start);
    if let Some(block) = enclosing {
        return (block.end, true);
    }
    let item = ranges
        .iter()
        .filter(|range| !range.block && range.start > line)
        .min_by_key(|range| range.start)
        .map_or(line, |item| item.end);
    (item, false)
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
                "UPDATE b SET x = {}",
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
    fn marks_sites_after_a_top_level_fleet_key_check() {
        let source = [
            "fn fleet(scope: Scope) {",
            "    let _ = \"SELECT 1 FROM t\";",
            "    scope.fleet_key()?;",
            "    let _ = \"SELECT 2 FROM t\";",
            "}",
            "fn tenant(scope: Scope) {",
            "    scope.community_key()?;",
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
                (2, false),
                (4, true),
                (8, false),
                (13, true),
                (18, false),
                (22, false),
                (26, false)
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
        ]
        .join("\n");
        let tree = Tree::new("push", &[("src/lib.rs", &source)]);
        let scan = tree.scan();
        assert_eq!(sql(&scan), [(5, "SELECT id FROM u".to_owned())]);
        // A function that takes a builder is a site of its own.
        assert_eq!(scan.sites[0].kind, SiteKind::Dynamic("QueryBuilder helper"));
        assert_eq!(scan.sites[0].line, 1);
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
    fn an_annotation_in_a_macro_arm_covers_that_arm() {
        let tree = Tree::new(
            "macro",
            &[(
                "src/lib.rs",
                "macro_rules! m {\n    (a) => {\n        // scope-lint: manual: arm a\n        \"SELECT 1\"\n    };\n    (b) => {\n        \"SELECT 2\"\n    };\n    (c) => (\n        // scope-lint: manual: arm c\n        \"SELECT 3\"\n    );\n    (d) => (\n        \"SELECT 4\"\n    );\n}\n",
            )],
        );
        let scan = tree.scan();
        assert!(scan.errors.is_empty(), "{:?}", scan.errors);
        let covered: Vec<Vec<usize>> = scan
            .annotations
            .iter()
            .map(|annotation| {
                scan.sites
                    .iter()
                    .filter(|site| annotation.covers(site))
                    .map(|site| site.line)
                    .collect()
            })
            .collect();
        assert_eq!(covered, [vec![4], vec![11]]);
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
        assert!(!is_sql("select a channel first"));
        assert!(!is_sql("update failed for channel"));
        assert!(!is_sql("UPDATED rows"));
        assert!(!is_sql("SELECTED"));
    }
}
