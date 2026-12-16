//! Static text of SQL built from fragments: `concat!`, `format!`, `const`
//! names and `macro_rules!` macros.
//!
//! A statement written as `concat!("SELECT … ", sql_fragment!(), " …")`, as
//! `format!("SELECT {COLUMNS} FROM t …")` over `const`s, or as a call of a
//! crate-local macro is static text even though no single literal holds it.
//! [`Texts::eval`] joins the parts, so the lint checks the statement like a
//! literal.
//!
//! What it joins, and what makes it give up (`None`, so the site stays
//! dynamic and needs a `manual` comment). The rule is to fail closed: when
//! the lint is unsure which text a name, arm or branch means, the site is
//! dynamic. It does not resolve Rust names in full.
//!
//! - string and integer literals, and `include_str!` files;
//! - `concat!` of parts it can join;
//! - `format!` with a literal template whose `{}`, `{0}`, `{name}` and
//!   `{NAME}` placeholders are plain Display and name a part it can join (a
//!   placeholder with a format spec, such as `{:?}`, is dynamic);
//! - a bare name that is a `let` of the function (not `mut`, bound once in
//!   the function: a name bound twice, in any pattern, is never read), or the
//!   one `const` or `static` of that name in the same file, unless the module
//!   the expression is in imports that name with `use`, has a glob `use` in a
//!   block, or has a glob `use` and the const is not an item of that module
//!   itself (the name may then mean the imported item). `crate::a::NAME` names the
//!   one item of that name in module `a`. `Self::X`, `T::X`, `<T as Tr>::X`,
//!   `super::` paths, associated consts and any name with two items are
//!   dynamic;
//! - a call of a crate-local `macro_rules!` macro, when no earlier arm can
//!   match (an arm with a repetition or a fragment the lint cannot check is
//!   "unknown", and an unknown arm before the chosen one makes the call
//!   dynamic) and whose expansion joins. A bare call is dynamic when its
//!   name may mean an imported macro (see `Texts::macro_may_be_imported`). A
//!   macro's own names are hygienic, so a name an expansion shares with a
//!   local of the caller is dynamic;
//! - `if` (not `if let`), `match` (arms that bind no name) and blocks that
//!   are a single expression, when every value joins (each branch is a
//!   variant, so a statement with a branch per text is checked per text).
//!
//! The arguments of `concat!`, `format!` and macro calls must hold only
//! literals, names and calls of these macros: a call, closure or block there
//! could run a statement, and joined text is read without visiting its
//! tokens. Anything else (a function call, a field, a parameter, a
//! repetition in a macro) is not static. At most [`MAX_VARIANTS`] distinct
//! texts, and [`MAX_BYTES`] in all, come out of one expression; more is
//! dynamic.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, Group, Span, TokenStream, TokenTree};
use syn::parse::Parser as _;
use syn::punctuated::Punctuated;
use syn::{Expr, Token};

use crate::source::{is_sql, Function};

/// The most texts one expression may expand to (a product of branches).
const MAX_VARIANTS: usize = 32;

/// The most bytes all the texts of one expression may add up to.
const MAX_BYTES: usize = 1 << 20;

/// How deep names and macros may refer to each other.
const MAX_DEPTH: usize = 16;

/// The most tokens one macro expansion may produce.
const MAX_TOKENS: usize = 20_000;

/// The import name of a glob `use` inside a block, which shadows the items of
/// the module for the whole block.
pub const BLOCK_GLOB: &str = "*block";

/// What a first walk of the crate learns, so a second one can expand names
/// and macros that are declared after (or in another module than) their use.
#[derive(Default, Clone)]
pub struct Globals {
    pub(crate) consts: HashMap<String, Vec<ConstDef>>,
    pub(crate) macros: HashMap<String, Vec<MacroDef>>,
    /// Names the lint does not follow: `static mut` items and `use … as`
    /// renames.
    pub(crate) opaque: HashSet<String>,
    /// Every `use … as` rename, as `(name, rename)`.
    pub(crate) renames: HashSet<(String, String)>,
    /// Names a module brings in with `use`, as `(file, module, name)`; a
    /// glob is the name `*`, or [`BLOCK_GLOB`] inside a block.
    pub(crate) imports: HashSet<(PathBuf, Vec<String>, String)>,
    /// Every `use` leaf as `(file, module, name, first path segment, in a
    /// block)`; the first segment is empty for `use name;`.
    pub(crate) uses: HashSet<(PathBuf, Vec<String>, String, String, bool)>,
    /// Macros whose body names SQL text (see [`Globals::finish`]).
    sqlish: HashSet<String>,
    /// Names some `use` brings in from outside the crate (see
    /// [`Globals::finish`]).
    foreign_names: HashSet<String>,
    /// The modules with a glob `use` from outside the crate.
    foreign_glob_modules: HashSet<(PathBuf, Vec<String>)>,
    /// True when any module has such a glob outside a block: it may
    /// re-export any macro to the modules that import from it.
    foreign_glob_anywhere: bool,
}

#[derive(Clone)]
pub struct ConstDef {
    pub file: PathBuf,
    /// The modules the item sits in, from the crate root.
    pub module: Vec<String>,
    /// Declared inside a block (a function body), not an item of the module.
    pub local: bool,
    pub expr: Expr,
}

#[derive(Clone)]
pub struct MacroDef {
    /// `(matcher, transcriber)` of each arm.
    arms: Vec<(TokenStream, TokenStream)>,
    /// The tokens of the whole definition, to tell two macros of one name
    /// apart.
    text: String,
}

impl MacroDef {
    /// Reads the arms of `macro_rules! name { (…) => { … }; … }`.
    pub fn parse(tokens: TokenStream) -> Self {
        let text = tokens.to_string();
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut arms = Vec::new();
        let mut at = 0;
        while at < tokens.len() {
            match (
                tokens.get(at),
                tokens.get(at + 1),
                tokens.get(at + 2),
                tokens.get(at + 3),
            ) {
                (
                    Some(TokenTree::Group(matcher)),
                    Some(TokenTree::Punct(eq)),
                    Some(TokenTree::Punct(gt)),
                    Some(TokenTree::Group(body)),
                ) if eq.as_char() == '=' && gt.as_char() == '>' => {
                    arms.push((matcher.stream(), body.stream()));
                    at += 4;
                    if matches!(tokens.get(at), Some(TokenTree::Punct(semi)) if semi.as_char() == ';')
                    {
                        at += 1;
                    }
                }
                // A shape the lint does not read: no arms, so no expansion.
                _ => {
                    arms.clear();
                    break;
                }
            }
        }
        Self { arms, text }
    }
}

impl Globals {
    pub fn merge(&mut self, other: Globals) {
        for (name, defs) in other.consts {
            self.consts.entry(name).or_default().extend(defs);
        }
        for (name, defs) in other.macros {
            self.macros.entry(name).or_default().extend(defs);
        }
        self.opaque.extend(other.opaque);
        self.renames.extend(other.renames);
        self.imports.extend(other.imports);
        self.uses.extend(other.uses);
    }

    /// Works out which macros name SQL: a literal in the body that looks
    /// like SQL, or a call of another such macro. A rename
    /// (`use run as execute;`) of such a macro names SQL too. A call the lint cannot
    /// expand is a dynamic site only for these, so a macro that builds a
    /// number or a column list needs no comment.
    pub fn finish(&mut self) {
        let mut sqlish = HashSet::new();
        loop {
            let before = sqlish.len();
            for (name, defs) in &self.macros {
                if sqlish.contains(name) {
                    continue;
                }
                let names_sql = defs.iter().any(|def| {
                    def.arms
                        .iter()
                        .any(|(_, body)| body_names_sql(body.clone(), &sqlish))
                });
                if names_sql {
                    sqlish.insert(name.clone());
                }
            }
            for (name, rename) in &self.renames {
                if sqlish.contains(name) {
                    sqlish.insert(rename.clone());
                }
            }
            if sqlish.len() == before {
                break;
            }
        }
        self.sqlish = sqlish;
        // A `use` starts in this crate with `crate`, `self` or `super`, or is a
        // lone name (`pub(crate) use name;`, the only way to re-export a
        // `macro_rules!` macro). Anything else is foreign: another crate, a
        // `::` path, or a relative path the lint does not place.
        for (file, module, name, root, block) in &self.uses {
            let local = matches!(root.as_str(), "" | "crate" | "self" | "super");
            if local {
                continue;
            }
            if name != "*" {
                self.foreign_names.insert(name.clone());
            } else {
                self.foreign_glob_modules
                    .insert((file.clone(), module.clone()));
                // A `use` in a block is private to it: it re-exports nothing.
                self.foreign_glob_anywhere |= !block;
            }
        }
    }

    /// True when a bare `name!` of a built-in macro (`format`, `concat`,
    /// `include_str`) may not be the built-in: the crate defines a macro of
    /// that name, renames something to it, or the module imports it.
    pub fn builtin_shadowed(&self, file: &Path, module: &[String], name: &str) -> bool {
        self.macros.contains_key(name)
            || self.opaque.contains(name)
            || self
                .imports
                .contains(&(file.to_path_buf(), module.to_vec(), name.to_owned()))
    }

    /// True when `name` is a crate-local macro.
    pub fn is_macro(&self, name: &str) -> bool {
        self.macros.contains_key(name)
    }

    /// True when `name` is a crate-local macro whose body names SQL.
    pub fn is_sqlish(&self, name: &str) -> bool {
        self.sqlish.contains(name)
    }
}

fn body_names_sql(body: TokenStream, sqlish: &HashSet<String>) -> bool {
    let tokens: Vec<TokenTree> = body.into_iter().collect();
    tokens.iter().enumerate().any(|(index, token)| match token {
        TokenTree::Group(group) => body_names_sql(group.stream(), sqlish),
        TokenTree::Literal(literal) => {
            syn::parse2::<syn::LitStr>(TokenStream::from(TokenTree::Literal(literal.clone())))
                .is_ok_and(|text| is_sql(&text.value()))
        }
        TokenTree::Ident(ident) => {
            let name = ident.to_string();
            let next = tokens.get(index + 1);
            let bang = matches!(next, Some(TokenTree::Punct(bang)) if bang.as_char() == '!');
            let path = matches!(next, Some(TokenTree::Punct(colon)) if colon.as_char() == ':');
            let called = matches!(next, Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis);
            // A call that sends a statement: any `sqlx::` path, a `query`
            // function imported from it, or one of its `query!` macros.
            (name == "sqlx" && path)
                || (SQLX_QUERIES.contains(&name.as_str()) && (bang || path || called))
                // A joined text that looks like SQL, however it is split.
                || (bang
                    && matches!(name.as_str(), "concat" | "format")
                    && matches!(tokens.get(index + 2), Some(TokenTree::Group(group)) if joins_sql(group.stream())))
                || (bang && sqlish.contains(&name))
        }
        _ => false,
    })
}

/// The `sqlx` functions and macros that send a statement.
const SQLX_QUERIES: [&str; 12] = [
    "query",
    "query_as",
    "query_scalar",
    "query_with",
    "query_as_with",
    "query_scalar_with",
    "query_unchecked",
    "query_as_unchecked",
    "query_scalar_unchecked",
    "query_file",
    "query_file_as",
    "query_file_scalar",
];

/// True when the string literals written directly in `tokens`, joined, look
/// like SQL (`"SEL", "ECT id FROM t"`).
fn joins_sql(tokens: TokenStream) -> bool {
    let joined: String = tokens
        .into_iter()
        .filter_map(|token| match token {
            TokenTree::Literal(literal) => {
                syn::parse2::<syn::LitStr>(TokenStream::from(TokenTree::Literal(literal)))
                    .ok()
                    .map(|text| text.value())
            }
            _ => None,
        })
        .collect();
    is_sql(&joined)
}

/// The name of a macro the lint may expand: `concat!`, `format!` and
/// `include_str!` (bare or under `std`/`core`), or a crate-local macro (bare
/// or under `crate`). Any other path may name a macro of another crate.
pub fn macro_name(mac: &syn::Macro) -> Option<String> {
    let segments: Vec<String> = mac
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let name = segments.last()?.clone();
    let rooted = match segments.len() {
        1 => true,
        2 => matches!(segments[0].as_str(), "crate" | "std" | "core"),
        _ => segments[0] == "crate",
    };
    rooted.then_some(name)
}

/// True when the macro arguments hold nothing the lint skips over when it
/// joins them: no call, block, closure or other code, only literals, names
/// and calls of macros it joins itself. Joined text is read without
/// visiting its tokens, so code in them (a nested `sqlx` call) would be
/// hidden.
fn pure_tokens(globals: &Globals, tokens: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    tokens.iter().enumerate().all(|(index, token)| match token {
        TokenTree::Group(group) if group.delimiter() == Delimiter::None => {
            pure_tokens(globals, group.stream())
        }
        // An empty block holds no code.
        TokenTree::Group(group)
            if group.delimiter() == Delimiter::Brace && group.stream().is_empty() =>
        {
            true
        }
        TokenTree::Group(group) => {
            let joined = index >= 2
                && matches!(&tokens[index - 1], TokenTree::Punct(bang) if bang.as_char() == '!')
                && matches!(&tokens[index - 2], TokenTree::Ident(name)
                    if matches!(name.to_string().as_str(), "concat" | "format" | "include_str")
                        || globals.is_macro(&name.to_string()));
            joined && pure_tokens(globals, group.stream())
        }
        _ => true,
    })
}

/// True when `pat` binds a name (or names a constant, which looks the same).
fn binds_a_name(pat: &syn::Pat) -> bool {
    struct Binds(bool);
    impl<'ast> syn::visit::Visit<'ast> for Binds {
        fn visit_pat_ident(&mut self, _: &'ast syn::PatIdent) {
            self.0 = true;
        }
    }
    let mut binds = Binds(false);
    syn::visit::Visit::visit_pat(&mut binds, pat);
    binds.0
}

/// True when `expr` holds a `let` condition, which binds names.
fn has_let(expr: &Expr) -> bool {
    struct Lets(bool);
    impl<'ast> syn::visit::Visit<'ast> for Lets {
        fn visit_expr_let(&mut self, _: &'ast syn::ExprLet) {
            self.0 = true;
        }
    }
    let mut lets = Lets(false);
    syn::visit::Visit::visit_expr(&mut lets, expr);
    lets.0
}

/// Adds `more` to `texts`, dropping repeats, within the caps.
fn merge(texts: &mut Vec<(Span, String)>, more: Vec<(Span, String)>) -> Option<()> {
    for (span, text) in more {
        if !texts.iter().any(|(_, seen)| *seen == text) {
            texts.push((span, text));
            if texts.len() > MAX_VARIANTS {
                return None;
            }
        }
    }
    (texts.iter().map(|(_, text)| text.len()).sum::<usize>() <= MAX_BYTES).then_some(())
}

/// Evaluates expressions to the texts they can be.
pub struct Texts<'a> {
    pub globals: &'a Globals,
    /// The file the expression is in: bare names resolve to its items, and
    /// `include_str!` to its directory.
    pub file: &'a Path,
    /// The module of `file` the expression is in, from the crate root.
    pub module: &'a [String],
    /// The function the expression is in, for its `let` bindings; `None`
    /// for an item such as a `const`, and inside a macro expansion (a
    /// macro's own names are hygienic: they are not the caller's).
    pub function: Option<&'a Function>,
    /// Inside a macro expansion, the function that called the macro: a bare
    /// name that is one of its bindings may be a local the call passed in,
    /// which the expansion cannot see as a const of the same name.
    pub caller: Option<&'a Function>,
}

impl Texts<'_> {
    /// The texts `expr` can be, each with the span it is reported at.
    pub fn eval(&self, expr: &Expr) -> Option<Vec<(Span, String)>> {
        self.expr(expr, 0)
    }

    fn expr(&self, expr: &Expr, depth: usize) -> Option<Vec<(Span, String)>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let span = syn::spanned::Spanned::span(expr);
        match expr {
            Expr::Lit(literal) => Some(vec![(span, literal_text(&literal.lit)?)]),
            // A shared reference reads the text it points at. A `&mut` may be
            // written through (`*q = "…"`), so its value is not the text.
            Expr::Reference(inner) if inner.mutability.is_none() => self.expr(&inner.expr, depth),
            Expr::Paren(inner) => self.expr(&inner.expr, depth),
            Expr::Group(inner) => self.expr(&inner.expr, depth),
            Expr::Macro(mac) => self.mac(&mac.mac, depth),
            Expr::Path(path) => self.path(path, span, depth),
            Expr::MethodCall(call)
                if call.args.is_empty()
                    && matches!(
                        call.method.to_string().as_str(),
                        "to_string" | "to_owned" | "as_str"
                    ) =>
            {
                self.expr(&call.receiver, depth)
            }
            Expr::If(choice) => {
                // `if let` binds names the branches may use.
                if has_let(&choice.cond) {
                    return None;
                }
                let mut texts = self.block(&choice.then_branch, depth)?;
                let (_, other) = choice.else_branch.as_ref()?;
                merge(&mut texts, self.expr(other, depth)?)?;
                Some(texts)
            }
            Expr::Match(choice) => {
                let mut texts = Vec::new();
                for arm in &choice.arms {
                    // A pattern that binds a name shadows what it names.
                    if binds_a_name(&arm.pat) {
                        return None;
                    }
                    merge(&mut texts, self.expr(&arm.body, depth)?)?;
                }
                Some(texts)
            }
            Expr::Block(block) => self.block(&block.block, depth),
            // A branch that leaves sends nothing.
            Expr::Return(_) => Some(Vec::new()),
            _ => None,
        }
    }

    /// A block that is one expression. Anything before it may bind a name
    /// the expression then means, or run code.
    fn block(&self, block: &syn::Block, depth: usize) -> Option<Vec<(Span, String)>> {
        match block.stmts.as_slice() {
            [syn::Stmt::Expr(expr, None)] => self.expr(expr, depth),
            _ => None,
        }
    }

    /// A path: a bare name (a binding of the function, else the one item of
    /// that name in this file) or a `crate::module::NAME` path. `Self::X`,
    /// `T::X`, `<T as Tr>::X`, `super::X` and imported names are not
    /// followed: they may name an item other than one that looks the same.
    fn path(&self, path: &syn::ExprPath, at: Span, depth: usize) -> Option<Vec<(Span, String)>> {
        if path.qself.is_some() {
            return None;
        }
        let segments: Vec<String> = path
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let name = segments.last()?;
        match segments.as_slice() {
            [_] => {
                if let Some(function) = self.function {
                    if let Some(binding) = function.binding(name) {
                        if function.rebound(name) {
                            return None;
                        }
                        return binding.texts.clone();
                    }
                }
                if self
                    .caller
                    .is_some_and(|caller| caller.binding(name).is_some())
                {
                    return None;
                }
                self.constant(name, None, at, depth)
            }
            [root, module @ .., _] if root == "crate" && !module.is_empty() => {
                self.constant(name, Some(module), at, depth)
            }
            _ => None,
        }
    }

    /// The text of the one `const` or `static` named `name`, in this file
    /// (`module` is `None`) or in `module`.
    fn constant(
        &self,
        name: &str,
        module: Option<&[String]>,
        at: Span,
        depth: usize,
    ) -> Option<Vec<(Span, String)>> {
        if self.globals.opaque.contains(name) {
            return None;
        }
        // A bare name may mean an item the module imports, not the one const
        // of that name in the file.
        let imported = |name: &str| self.imports(name);
        if module.is_none() && (imported(name) || imported(BLOCK_GLOB)) {
            return None;
        }
        let mut found = self
            .globals
            .consts
            .get(name)?
            .iter()
            .filter(|def| match module {
                Some(module) => def.module == module,
                None => def.file == self.file,
            });
        let def = found.next().filter(|_| found.next().is_none())?;
        // A glob `use` in the module never shadows an item the module
        // declares itself, so the exception is the one item of this module.
        // A block-local const, or an item of another module, may not be what
        // the glob brings in under that name.
        if module.is_none() && imported("*") && (def.local || def.module != self.module) {
            return None;
        }
        let item = Texts {
            globals: self.globals,
            file: &def.file,
            module: &def.module,
            function: None,
            caller: None,
        };
        let mut texts = Vec::new();
        merge(&mut texts, item.expr(&def.expr, depth + 1)?)?;
        Some(texts.into_iter().map(|(_, text)| (at, text)).collect())
    }

    /// True when this module has a `use` that brings in `name` (a glob is
    /// the name `*`).
    fn imports(&self, name: &str) -> bool {
        self.globals.imports.contains(&(
            self.file.to_path_buf(),
            self.module.to_vec(),
            name.to_owned(),
        ))
    }

    /// True when a bare call `name!` may mean another macro than the one the
    /// lint finds by name. Macros are found by name across the crate, so
    /// these put the call in doubt:
    /// - a rename (`use real::unscoped as name;`) anywhere;
    /// - a `use` of `name` from outside the crate anywhere (another module
    ///   may re-export it: `pub(crate) use ext::name;`);
    /// - a glob in a block of the caller's module, or a glob from outside
    ///   the crate in it;
    /// - a glob from outside the crate in any module, when the caller's
    ///   module imports `name` or has a glob (it may import from the module
    ///   that re-exports it).
    ///
    /// A `use` that starts in this crate brings in only a crate macro, and
    /// two macros of one name are already dynamic.
    fn macro_may_be_imported(&self, name: &str) -> bool {
        let globals = self.globals;
        let here = (self.file.to_path_buf(), self.module.to_vec());
        globals.opaque.contains(name)
            || globals.foreign_names.contains(name)
            || self.imports(BLOCK_GLOB)
            || globals.foreign_glob_modules.contains(&here)
            || (globals.foreign_glob_anywhere && (self.imports(name) || self.imports("*")))
    }

    fn mac(&self, mac: &syn::Macro, depth: usize) -> Option<Vec<(Span, String)>> {
        let span = syn::spanned::Spanned::span(mac);
        let name = macro_name(mac)?;
        // A bare `format!` may be a macro of the crate or an import, not the
        // built-in: it is not read as one.
        if mac.path.segments.len() == 1
            && matches!(name.as_str(), "concat" | "format" | "include_str")
            && self.globals.builtin_shadowed(self.file, self.module, &name)
        {
            return None;
        }
        match name.as_str() {
            "concat" | "format" | "include_str"
                if mac.path.segments.len() > 1 && mac.path.segments[0].ident == "crate" =>
            {
                None
            }
            "concat" => {
                if !pure_tokens(self.globals, mac.tokens.clone()) {
                    return None;
                }
                let parts = Punctuated::<Expr, Token![,]>::parse_terminated
                    .parse2(mac.tokens.clone())
                    .ok()?;
                if parts.is_empty() {
                    return None;
                }
                let mut variants = vec![String::new()];
                for part in &parts {
                    let texts = self.expr(part, depth + 1)?;
                    variants = product(variants, texts.into_iter().map(|(_, text)| text))?;
                }
                Some(variants.into_iter().map(|text| (span, text)).collect())
            }
            "format" => {
                if !pure_tokens(self.globals, mac.tokens.clone()) {
                    return None;
                }
                self.format(mac, span, depth)
            }
            "include_str" => {
                let path = syn::parse2::<syn::LitStr>(mac.tokens.clone()).ok()?;
                let dir = self.file.parent().unwrap_or(Path::new(""));
                let text = fs::read_to_string(dir.join(path.value())).ok()?;
                Some(vec![(path.span(), text)])
            }
            _ if self.globals.is_macro(&name) => {
                if mac.path.segments.len() == 1 && self.macro_may_be_imported(&name) {
                    return None;
                }
                // A name the crate also gives to another macro with
                // `use … as name` is not told apart from it by its path.
                if self.globals.opaque.contains(&name) {
                    return None;
                }
                if !pure_tokens(self.globals, mac.tokens.clone()) {
                    return None;
                }
                let expansion = self.expand(&name, mac.tokens.clone())?;
                if !pure_tokens(self.globals, expansion.clone()) {
                    return None;
                }
                let expr = syn::parse2::<Expr>(expansion).ok()?;
                // The macro's own names are hygienic: the caller's `let`
                // bindings are not what they mean.
                let inner = Texts {
                    globals: self.globals,
                    file: self.file,
                    module: self.module,
                    function: None,
                    caller: self.function.or(self.caller),
                };
                let texts = inner.expr(&expr, depth + 1)?;
                Some(texts.into_iter().map(|(_, text)| (span, text)).collect())
            }
            _ => None,
        }
    }

    /// `format!("template", args…)` where every placeholder is plain
    /// Display of text this can join.
    fn format(&self, mac: &syn::Macro, span: Span, depth: usize) -> Option<Vec<(Span, String)>> {
        let args = Punctuated::<Expr, Token![,]>::parse_terminated
            .parse2(mac.tokens.clone())
            .ok()?;
        let mut args = args.iter();
        let template = match ungrouped(args.next()?) {
            Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(template),
                ..
            }) => template.value(),
            _ => return None,
        };
        let mut positional = Vec::new();
        let mut named: HashMap<String, &Expr> = HashMap::new();
        for arg in args {
            match arg {
                Expr::Assign(assign) => match &*assign.left {
                    Expr::Path(path) => {
                        named.insert(path.path.get_ident()?.to_string(), &assign.right);
                    }
                    _ => return None,
                },
                other => positional.push(other),
            }
        }
        let mut variants = vec![String::new()];
        let mut next = 0;
        let mut chars = template.chars().peekable();
        let mut literal = String::new();
        while let Some(c) = chars.next() {
            match c {
                '{' if chars.peek() == Some(&'{') => {
                    chars.next();
                    literal.push('{');
                }
                '}' if chars.peek() == Some(&'}') => {
                    chars.next();
                    literal.push('}');
                }
                '{' => {
                    let mut name = String::new();
                    loop {
                        match chars.next()? {
                            '}' => break,
                            // A format spec (`{:?}`, `{:>5}`) is not plain text.
                            ':' => return None,
                            other => name.push(other),
                        }
                    }
                    let name = name.trim();
                    let texts = if name.is_empty() {
                        let arg = positional.get(next)?;
                        next += 1;
                        self.expr(arg, depth + 1)?
                    } else if let Ok(index) = name.parse::<usize>() {
                        self.expr(positional.get(index)?, depth + 1)?
                    } else if let Some(arg) = named.get(name) {
                        self.expr(arg, depth + 1)?
                    } else {
                        // An inline capture: the name in scope.
                        let capture = syn::parse_str::<Expr>(name).ok()?;
                        if !matches!(&capture, Expr::Path(path) if path.path.get_ident().is_some())
                        {
                            return None;
                        }
                        self.expr(&capture, depth + 1)?
                    };
                    variants = product(variants, [literal.clone()])?;
                    literal.clear();
                    variants = product(variants, texts.into_iter().map(|(_, text)| text))?;
                }
                '}' => return None,
                other => literal.push(other),
            }
        }
        variants = product(variants, [literal])?;
        Some(variants.into_iter().map(|text| (span, text)).collect())
    }

    /// The tokens a call of local macro `name` expands to. `None` when the
    /// macro is defined more than once, or when Rust might pick a different
    /// arm than the one found: every arm before it must be a proven
    /// mismatch.
    fn expand(&self, name: &str, input: TokenStream) -> Option<TokenStream> {
        let defs = self.globals.macros.get(name)?;
        let first = defs.first()?;
        if defs.iter().any(|def| def.text != first.text) {
            return None;
        }
        let input: Vec<TokenTree> = input.into_iter().collect();
        for (matcher, body) in &first.arms {
            let matcher: Vec<TokenTree> = matcher.clone().into_iter().collect();
            let mut binds = HashMap::new();
            match matches(&matcher, &input, &mut binds) {
                Matched::Yes => return transcribe(body.clone(), &binds),
                Matched::No => {}
                Matched::Unknown => return None,
            }
        }
        None
    }
}

fn ungrouped(expr: &Expr) -> &Expr {
    match expr {
        Expr::Group(group) => ungrouped(&group.expr),
        Expr::Paren(paren) => ungrouped(&paren.expr),
        other => other,
    }
}

/// `left` joined with each of `right`, every pair, within the caps, without
/// repeats.
fn product(left: Vec<String>, right: impl IntoIterator<Item = String>) -> Option<Vec<String>> {
    let mut right: Vec<String> = right.into_iter().collect();
    right.dedup();
    if left.len().checked_mul(right.len())? > MAX_VARIANTS {
        return None;
    }
    let left_bytes: usize = left.iter().map(String::len).sum();
    let right_bytes: usize = right.iter().map(String::len).sum();
    let total = left_bytes
        .checked_mul(right.len())?
        .checked_add(right_bytes.checked_mul(left.len())?)?;
    if total > MAX_BYTES {
        return None;
    }
    let mut joined: Vec<String> = Vec::new();
    for head in &left {
        for tail in &right {
            let text = format!("{head}{tail}");
            if !joined.contains(&text) {
                joined.push(text);
            }
        }
    }
    Some(joined)
}

/// The text a literal contributes to `concat!` or a `{}` placeholder.
fn literal_text(literal: &syn::Lit) -> Option<String> {
    match literal {
        syn::Lit::Str(text) => Some(text.value()),
        syn::Lit::Int(number) => Some(number.base10_digits().to_owned()),
        syn::Lit::Bool(value) => Some(value.value.to_string()),
        syn::Lit::Char(value) => Some(value.value().to_string()),
        _ => None,
    }
}

/// What a macro fragment captured.
struct Capture {
    /// The fragment kind (`expr`, `tt`, …).
    kind: String,
    tokens: Vec<TokenTree>,
}

/// How an input fits a macro arm.
enum Matched {
    Yes,
    /// Rust rejects the arm for this input.
    No,
    /// The lint cannot tell what Rust does (a repetition, a fragment kind it
    /// does not read, an opaque capture).
    Unknown,
}

/// Matches `input` against a macro arm's `pattern`, all of it. A repetition
/// (`$( … )*`) or a fragment kind the lint does not read is `Unknown`, and
/// so is anything it cannot tell from Rust's own matching.
fn matches(
    pattern: &[TokenTree],
    input: &[TokenTree],
    binds: &mut HashMap<String, Capture>,
) -> Matched {
    let mut at = 0;
    let mut taken = 0;
    while at < pattern.len() {
        match &pattern[at] {
            TokenTree::Punct(dollar) if dollar.as_char() == '$' => {
                let (
                    Some(TokenTree::Ident(name)),
                    Some(TokenTree::Punct(colon)),
                    Some(TokenTree::Ident(kind)),
                ) = (
                    pattern.get(at + 1),
                    pattern.get(at + 2),
                    pattern.get(at + 3),
                )
                else {
                    // `$( … )` repetitions and anything else.
                    return Matched::Unknown;
                };
                if colon.as_char() != ':' {
                    return Matched::Unknown;
                }
                let kind = kind.to_string();
                let rest = &input[taken.min(input.len())..];
                let count = match fragment(&kind, rest, pattern.get(at + 4)) {
                    Fragment::Takes(count) => count,
                    Fragment::Fails => return Matched::No,
                    Fragment::Unknown => return Matched::Unknown,
                };
                binds.insert(
                    name.to_string(),
                    Capture {
                        kind,
                        tokens: rest[..count].to_vec(),
                    },
                );
                taken += count;
                at += 4;
            }
            TokenTree::Group(group) => {
                let Some(TokenTree::Group(other)) = input.get(taken) else {
                    return Matched::No;
                };
                if other.delimiter() == Delimiter::None {
                    return Matched::Unknown;
                }
                if other.delimiter() != group.delimiter() {
                    return Matched::No;
                }
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                let given: Vec<TokenTree> = other.stream().into_iter().collect();
                match matches(&inner, &given, binds) {
                    Matched::Yes => {}
                    other => return other,
                }
                taken += 1;
                at += 1;
            }
            token => {
                match input.get(taken) {
                    // An opaque capture is not matched by tokens.
                    Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::None => {
                        return Matched::Unknown
                    }
                    Some(other) if other.to_string() == token.to_string() => {
                        // `=>` is one token to Rust, `= >` is two.
                        if let (TokenTree::Punct(a), TokenTree::Punct(b)) = (token, other) {
                            if a.spacing() != b.spacing() {
                                return Matched::Unknown;
                            }
                        }
                    }
                    _ => return Matched::No,
                }
                taken += 1;
                at += 1;
            }
        }
    }
    if taken == input.len() {
        Matched::Yes
    } else {
        Matched::No
    }
}

enum Fragment {
    /// The fragment takes this many token trees.
    Takes(usize),
    /// Rust cannot match the fragment here.
    Fails,
    Unknown,
}

/// How many token trees fragment `kind` takes from the front of `rest`.
/// `next` is the pattern token after it: an `expr`, `ty` or `path` runs up
/// to it (Rust only allows `,`, `;` or `=>` there) and must parse as one.
fn fragment(kind: &str, rest: &[TokenTree], next: Option<&TokenTree>) -> Fragment {
    let Some(first) = rest.first() else {
        return Fragment::Fails;
    };
    // A capture an earlier macro forwarded: only a fragment of its own kind
    // or `tt` takes it whole.
    if let TokenTree::Group(group) = first {
        if group.delimiter() == Delimiter::None {
            return match kind {
                "tt" => Fragment::Takes(1),
                "expr" if syn::parse2::<Expr>(group.stream()).is_ok() => Fragment::Takes(1),
                "ty" if syn::parse2::<syn::Type>(group.stream()).is_ok() => Fragment::Takes(1),
                "path" if syn::parse2::<syn::Path>(group.stream()).is_ok() => Fragment::Takes(1),
                _ => Fragment::Unknown,
            };
        }
    }
    match kind {
        "tt" => match first {
            // `=>` and `::` are one token to Rust.
            TokenTree::Punct(punct) if punct.spacing() == proc_macro2::Spacing::Joint => {
                Fragment::Unknown
            }
            _ => Fragment::Takes(1),
        },
        "ident" => match first {
            TokenTree::Ident(ident) if ident != "_" => Fragment::Takes(1),
            _ => Fragment::Fails,
        },
        "literal" => match rest {
            [TokenTree::Punct(minus), TokenTree::Literal(_), ..] if minus.as_char() == '-' => {
                Fragment::Takes(2)
            }
            [TokenTree::Literal(_), ..] => Fragment::Takes(1),
            [TokenTree::Ident(word), ..] if word == "true" || word == "false" => Fragment::Takes(1),
            _ => Fragment::Fails,
        },
        "block" => match first {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => Fragment::Takes(1),
            _ => Fragment::Fails,
        },
        "expr" | "ty" | "path" => {
            let count = match next {
                None => rest.len(),
                Some(TokenTree::Punct(punct)) if punct.as_char() == '$' => {
                    return Fragment::Unknown
                }
                Some(next) => {
                    let next = next.to_string();
                    rest.iter()
                        .position(|tree| {
                            matches!(tree, TokenTree::Punct(_) | TokenTree::Ident(_))
                                && tree.to_string() == next
                        })
                        .unwrap_or(rest.len())
                }
            };
            let tokens: TokenStream = rest[..count].iter().cloned().collect();
            let parsed = match kind {
                "expr" => syn::parse2::<Expr>(tokens).is_ok(),
                "ty" => syn::parse2::<syn::Type>(tokens).is_ok(),
                _ => syn::parse2::<syn::Path>(tokens).is_ok(),
            };
            if parsed && count > 0 {
                Fragment::Takes(count)
            } else {
                Fragment::Unknown
            }
        }
        _ => Fragment::Unknown,
    }
}

/// The arm's body with each `$name` replaced by what it captured. Every
/// kind but `tt` and `ident` is opaque to a macro it is forwarded to, so
/// it goes in as one group.
fn transcribe(body: TokenStream, binds: &HashMap<String, Capture>) -> Option<TokenStream> {
    let mut budget = MAX_TOKENS;
    transcribe_in(body, binds, &mut budget)
}

fn transcribe_in(
    body: TokenStream,
    binds: &HashMap<String, Capture>,
    budget: &mut usize,
) -> Option<TokenStream> {
    let tokens: Vec<TokenTree> = body.into_iter().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        *budget = budget.checked_sub(1)?;
        match &tokens[at] {
            TokenTree::Punct(dollar) if dollar.as_char() == '$' => match tokens.get(at + 1) {
                // `$crate::path` is `crate::path` inside the crate.
                Some(TokenTree::Ident(name)) if name == "crate" => {
                    out.push(TokenTree::Ident(name.clone()));
                    at += 2;
                }
                Some(TokenTree::Ident(name)) => {
                    let capture = binds.get(&name.to_string())?;
                    *budget = budget.checked_sub(capture.tokens.len())?;
                    if matches!(capture.kind.as_str(), "tt" | "ident") {
                        out.extend(capture.tokens.iter().cloned());
                    } else {
                        out.push(TokenTree::Group(Group::new(
                            Delimiter::None,
                            capture.tokens.iter().cloned().collect(),
                        )));
                    }
                    at += 2;
                }
                // A repetition.
                _ => return None,
            },
            TokenTree::Group(group) => {
                let mut inner = Group::new(
                    group.delimiter(),
                    transcribe_in(group.stream(), binds, budget)?,
                );
                inner.set_span(group.span());
                out.push(TokenTree::Group(inner));
                at += 1;
            }
            other => {
                out.push(other.clone());
                at += 1;
            }
        }
    }
    Some(out.into_iter().collect())
}
