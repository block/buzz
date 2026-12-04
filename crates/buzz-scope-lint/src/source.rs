//! Finds the SQL a crate sends: string literals, `include_str!` files and the
//! call sites that build SQL at run time.
//!
//! The walk starts at `src/lib.rs` and follows `mod` declarations, so it sees
//! exactly the production modules. Items behind `#[cfg(test)]` (or a `cfg`
//! that needs `test`) are skipped, together with any module file they
//! declare.
//!
//! A string literal is SQL when it is the text argument of a `sqlx`
//! query call, or when it starts with a statement keyword (after comments
//! and opening parentheses) and either the keyword is upper case or the
//! text parses as SQL. A `const` passed by name to a `sqlx` query call is
//! SQL too, whatever its text looks like.
//!
//! The text argument of a `sqlx` query call is SQL as a whole when the walk
//! can resolve it to static text: a literal, an `include_str!` file, a
//! `concat!` of literals, a `const`, a `let` binding of one of those, or an
//! `if` or `match` whose branches are all one of those (or `return`). Any other argument
//! (a function call, a field, a parameter) is a dynamic site.
//!
//! A `concat!` of string literals is one text, checked as a whole. A
//! `concat!` with any other part is a dynamic site when it is the text of a
//! `sqlx` query call or its first part looks like SQL.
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

use std::collections::{BTreeSet, HashMap};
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
    let mut executed = BTreeSet::new();
    let mut consts = Vec::new();
    let mut statics = BTreeSet::new();
    let mut unresolved = Vec::new();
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
            executed: BTreeSet::new(),
            consts: Vec::new(),
            statics: BTreeSet::new(),
            unresolved: Vec::new(),
        };
        walker.visit_file(&parsed);
        scan.annotations
            .extend(annotations(&file, &text, &walker.spans, &mut scan.errors));
        scan.sites.extend(walker.sites);
        scan.errors.extend(walker.errors);
        queue.extend(walker.modules);
        executed.extend(walker.executed);
        consts.extend(walker.consts);
        statics.extend(walker.statics);
        unresolved.extend(walker.unresolved);
    }
    // A const that a sqlx call sends is SQL, even when its text does not
    // look like it.
    for (name, site) in consts {
        if executed.contains(&name) {
            scan.sites.push(site);
        }
    }
    // A name that is not a const or static is a value the lint cannot see.
    for (name, site) in unresolved {
        if !statics.contains(&name) {
            scan.sites.push(site);
        }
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
    /// Names passed as the text of a `sqlx` query call.
    executed: BTreeSet<String>,
    /// Consts whose text does not look like SQL, with the site each would
    /// be if a `sqlx` call sends it.
    consts: Vec<(String, Site)>,
    /// The names of every const and static.
    statics: BTreeSet<String>,
    /// Names a `sqlx` query call sends that are not `let` bindings, with
    /// the dynamic site each is unless it names a const or static.
    unresolved: Vec<(String, Site)>,
}

/// What the lint knows about the function it is in.
struct Function {
    /// Its first statement is `scope.fleet_key()?;`.
    fleet: bool,
    /// Its parameters of type `QueryBuilder`.
    builders: BTreeSet<String>,
    /// The `let` bindings of the blocks being visited, innermost last.
    scopes: Vec<HashMap<String, Binding>>,
}

/// What the lint knows about a `let` binding.
struct Binding {
    /// Its value is a `QueryBuilder`: `push` arguments on it are fragments.
    builder: bool,
    /// Its value as static text, if it is one (see [`Walker::static_texts`]).
    texts: Option<Vec<(Span, String)>>,
}

impl Function {
    fn binding(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }

    /// True when `name` is a `QueryBuilder` at this point of the walk.
    fn is_builder(&self, name: &str) -> bool {
        self.binding(name)
            .map_or_else(|| self.builders.contains(name), |binding| binding.builder)
    }
}

/// The site kind of a `sqlx` text argument the walk cannot resolve.
const UNRESOLVED: &str = "a sqlx argument the lint cannot resolve";

impl Walker {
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
            Expr::Macro(mac) if mac.mac.path.is_ident("concat") => {
                let span = syn::spanned::Spanned::span(&mac.mac);
                self.concat(span, mac.mac.tokens.clone(), true);
            }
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
                    // The binding's value was visited where it was written,
                    // so only text that does not look like SQL is new.
                    Some(Some(texts)) => {
                        for (span, text) in texts {
                            if !is_sql(&text) {
                                self.site(span, SiteKind::Sql(text));
                            }
                        }
                    }
                    Some(None) => self.site(span, SiteKind::Dynamic(UNRESOLVED)),
                    None => {
                        let site = self.make_site(span, SiteKind::Dynamic(UNRESOLVED));
                        self.unresolved.push((name.clone(), site));
                        self.executed.insert(name);
                    }
                }
            }
            // `AssertSqlSafe(…)` is a dynamic site of its own.
            Expr::Call(call) if is_call_to(call, "AssertSqlSafe") => self.visit_expr(arg),
            other => match self.static_texts(other) {
                Some(texts) => {
                    for (span, text) in texts {
                        self.site(span, SiteKind::Sql(text));
                    }
                }
                None => {
                    self.site(span, SiteKind::Dynamic(UNRESOLVED));
                    self.visit_expr(other);
                }
            },
        }
    }

    /// The texts `expr` can be, when each is static: a literal, a `concat!`
    /// of literals, an `include_str!` file, or an `if`, `match` or block
    /// whose every value is one of those.
    fn static_texts(&self, expr: &Expr) -> Option<Vec<(Span, String)>> {
        match strip_reference(expr) {
            Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(text),
                ..
            }) => Some(vec![(text.span(), text.value())]),
            Expr::Macro(mac) if mac.mac.path.is_ident("concat") => {
                match concat_text(mac.mac.tokens.clone()) {
                    Concat::Text(text) => Some(vec![(syn::spanned::Spanned::span(&mac.mac), text)]),
                    Concat::Mixed(_) => None,
                }
            }
            Expr::Macro(mac) if mac.mac.path.is_ident("include_str") => {
                let path = syn::parse2::<LitStr>(mac.mac.tokens.clone()).ok()?;
                let dir = self.file.parent().unwrap_or(Path::new(""));
                let text = fs::read_to_string(dir.join(path.value())).ok()?;
                Some(vec![(path.span(), text)])
            }
            Expr::If(choice) => {
                let mut texts = self.block_texts(&choice.then_branch)?;
                let (_, other) = choice.else_branch.as_ref()?;
                texts.extend(self.static_texts(other)?);
                Some(texts)
            }
            Expr::Match(choice) => {
                let mut texts = Vec::new();
                for arm in &choice.arms {
                    texts.extend(self.static_texts(&arm.body)?);
                }
                Some(texts)
            }
            Expr::Block(block) => self.block_texts(&block.block),
            // A branch that leaves sends nothing.
            Expr::Return(_) => Some(Vec::new()),
            _ => None,
        }
    }

    fn block_texts(&self, block: &syn::Block) -> Option<Vec<(Span, String)>> {
        match block.stmts.last()? {
            syn::Stmt::Expr(expr, None) => self.static_texts(expr),
            _ => None,
        }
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
            fleet: starts_with_fleet_key(sig, block),
            builders: builder_params(sig),
            scopes: Vec::new(),
        });
        visit(self);
        self.functions.pop();
    }

    /// A `concat!` with these arguments. `executed` is true when a `sqlx`
    /// query call sends it.
    fn concat(&mut self, span: Span, tokens: TokenStream, executed: bool) {
        if self.fragment > 0 && !executed {
            return;
        }
        match concat_text(tokens) {
            Concat::Text(text) if executed => self.site(span, SiteKind::Sql(text)),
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

    /// A `const` whose text a `sqlx` call may send by name.
    fn constant(&mut self, name: &syn::Ident, expr: &Expr) -> bool {
        self.statics.insert(name.to_string());
        let span = syn::spanned::Spanned::span(expr);
        let kind = match expr {
            Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(text),
                ..
            }) if !is_sql(&text.value()) => SiteKind::Sql(text.value()),
            Expr::Macro(mac) if mac.mac.path.is_ident("concat") => {
                match concat_text(mac.mac.tokens.clone()) {
                    Concat::Text(text) if !is_sql(&text) => SiteKind::Sql(text),
                    Concat::Mixed(first) if !first.as_deref().is_some_and(is_sql) => {
                        SiteKind::Dynamic("concat! with a part that is not a literal")
                    }
                    _ => return false,
                }
            }
            _ => return false,
        };
        let site = Site {
            file: self.file.clone(),
            line: span.start().line,
            kind,
            fleet: false,
        };
        self.consts.push((name.to_string(), site));
        true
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
                TokenTree::Ident(ident) if ident == "concat" => {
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
        let scoped = match self.functions.last_mut() {
            Some(function) => {
                function.scopes.push(HashMap::new());
                true
            }
            None => false,
        };
        visit::visit_block(self, block);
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
                    texts: self.static_texts(&init.expr),
                },
            )),
            _ => None,
        };
        // The value is visited before the new binding is in scope.
        visit::visit_local(self, local);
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

    fn visit_lit_str(&mut self, literal: &'ast LitStr) {
        self.literal(literal.span(), literal.value());
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        if mac.path.is_ident("concat") {
            let span = syn::spanned::Spanned::span(mac);
            return self.concat(span, mac.tokens.clone(), false);
        }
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

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        self.statics.insert(item.ident.to_string());
        visit::visit_item_static(self, item);
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if !self.constant(&item.ident, &item.expr) {
            visit::visit_item_const(self, item);
        }
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        if !self.constant(&item.ident, &item.expr) {
            visit::visit_impl_item_const(self, item);
        }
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

/// The function's parameters of type `QueryBuilder`.
fn builder_params(sig: &syn::Signature) -> BTreeSet<String> {
    sig.inputs
        .iter()
        .filter_map(|input| match input {
            syn::FnArg::Typed(arg) if type_names(&arg.ty, "QueryBuilder") => pattern_name(&arg.pat),
            _ => None,
        })
        .collect()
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
                (11, "concat! with a part that is not a literal".to_owned()),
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
        assert!(is_sql("TABLE events"));
        assert!(is_sql("COPY events TO STDOUT"));
        assert!(is_sql("EXPLAIN SELECT 1"));
        assert!(is_sql("(SELECT 1) UNION (SELECT 2)"));
        assert!(!is_sql("select a channel first"));
        assert!(!is_sql("update failed for channel"));
        assert!(!is_sql("UPDATED rows"));
        assert!(!is_sql("SELECTED"));
    }
}
