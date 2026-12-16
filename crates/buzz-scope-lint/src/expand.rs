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
//! dynamic and needs a `manual` comment):
//!
//! - string and integer literals, and `include_str!` files;
//! - `concat!` of parts it can join;
//! - `format!` with a literal template whose `{}`, `{0}`, `{name}` and
//!   `{NAME}` placeholders are plain Display and name a part it can join (a
//!   placeholder with a format spec, such as `{:?}`, is dynamic);
//! - a `const` or `static` by name, when every item with that name joins to
//!   the same text; a `let` that is not `mut` of text it can join;
//! - a call of a crate-local `macro_rules!` macro whose arguments match one
//!   arm (fragments `expr`, `ty`, `path`, `literal`, `ident`, `tt`; no
//!   repetitions) and whose expansion joins;
//! - `if`, `match` and blocks whose every value joins (each branch is a
//!   variant, so a statement with a branch per text is checked per text).
//!
//! Anything else (a function call, a field, a parameter, a repetition in a
//! macro, more than [`MAX_VARIANTS`] texts) is not static.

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

/// How deep names and macros may refer to each other.
const MAX_DEPTH: usize = 16;

/// What a first walk of the crate learns, so a second one can expand names
/// and macros that are declared after (or in another module than) their use.
#[derive(Default, Clone)]
pub struct Globals {
    pub(crate) consts: HashMap<String, Vec<ConstDef>>,
    pub(crate) macros: HashMap<String, Vec<MacroDef>>,
    /// Names the lint does not follow: `static mut` items and `use … as`
    /// renames.
    pub(crate) opaque: HashSet<String>,
    /// Macros whose body names SQL text (see [`Globals::finish`]).
    sqlish: HashSet<String>,
}

#[derive(Clone)]
pub struct ConstDef {
    pub file: PathBuf,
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
    }

    /// Works out which macros name SQL: a literal in the body that looks
    /// like SQL, or a call of another such macro. A call the lint cannot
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
            if sqlish.len() == before {
                break;
            }
        }
        self.sqlish = sqlish;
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
            matches!(tokens.get(index + 1), Some(TokenTree::Punct(bang)) if bang.as_char() == '!')
                && sqlish.contains(&ident.to_string())
        }
        _ => false,
    })
}

/// Evaluates expressions to the texts they can be.
pub struct Texts<'a> {
    pub globals: &'a Globals,
    /// The file the expression is in, for `include_str!`.
    pub file: &'a Path,
    /// The function the expression is in, for its `let` bindings; `None`
    /// for an item such as a `const`.
    pub function: Option<&'a Function>,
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
            Expr::Reference(inner) => self.expr(&inner.expr, depth),
            Expr::Paren(inner) => self.expr(&inner.expr, depth),
            Expr::Group(inner) => self.expr(&inner.expr, depth),
            Expr::Macro(mac) => self.mac(&mac.mac, depth),
            Expr::Path(path) => {
                let name = path.path.segments.last()?.ident.to_string();
                if path.path.get_ident().is_some() {
                    if let Some(binding) =
                        self.function.and_then(|function| function.binding(&name))
                    {
                        return binding.texts.clone();
                    }
                }
                self.constant(&name, span, depth)
            }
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
                let mut texts = self.block(&choice.then_branch, depth)?;
                let (_, other) = choice.else_branch.as_ref()?;
                texts.extend(self.expr(other, depth)?);
                Some(texts)
            }
            Expr::Match(choice) => {
                let mut texts = Vec::new();
                for arm in &choice.arms {
                    texts.extend(self.expr(&arm.body, depth)?);
                }
                Some(texts)
            }
            Expr::Block(block) => self.block(&block.block, depth),
            // A branch that leaves sends nothing.
            Expr::Return(_) => Some(Vec::new()),
            _ => None,
        }
    }

    fn block(&self, block: &syn::Block, depth: usize) -> Option<Vec<(Span, String)>> {
        match block.stmts.last()? {
            syn::Stmt::Expr(expr, None) => self.expr(expr, depth),
            _ => None,
        }
    }

    /// The text of the `const` or `static` named `name`: every item with
    /// that name must join to the same texts.
    fn constant(&self, name: &str, at: Span, depth: usize) -> Option<Vec<(Span, String)>> {
        if self.globals.opaque.contains(name) {
            return None;
        }
        let defs = self.globals.consts.get(name)?;
        let mut found: Option<Vec<String>> = None;
        for def in defs {
            let item = Texts {
                globals: self.globals,
                file: &def.file,
                function: None,
            };
            let texts: Vec<String> = item
                .expr(&def.expr, depth + 1)?
                .into_iter()
                .map(|(_, text)| text)
                .collect();
            match &found {
                Some(other) if *other != texts => return None,
                _ => found = Some(texts),
            }
        }
        Some(found?.into_iter().map(|text| (at, text)).collect())
    }

    fn mac(&self, mac: &syn::Macro, depth: usize) -> Option<Vec<(Span, String)>> {
        let span = syn::spanned::Spanned::span(mac);
        let name = mac.path.segments.last()?.ident.to_string();
        match name.as_str() {
            "concat" => {
                let parts = Punctuated::<Expr, Token![,]>::parse_terminated
                    .parse2(mac.tokens.clone())
                    .ok()?;
                let mut variants = vec![String::new()];
                for part in &parts {
                    let texts = self.expr(part, depth + 1)?;
                    variants = product(variants, texts.into_iter().map(|(_, text)| text))?;
                }
                if parts.is_empty() {
                    return None;
                }
                Some(variants.into_iter().map(|text| (span, text)).collect())
            }
            "format" => self.format(mac, span, depth),
            "include_str" => {
                let path = syn::parse2::<syn::LitStr>(mac.tokens.clone()).ok()?;
                let dir = self.file.parent().unwrap_or(Path::new(""));
                let text = fs::read_to_string(dir.join(path.value())).ok()?;
                Some(vec![(path.span(), text)])
            }
            _ if self.globals.is_macro(&name) => {
                let expansion = self.expand(&name, mac.tokens.clone())?;
                let expr = syn::parse2::<Expr>(expansion).ok()?;
                let texts = self.expr(&expr, depth + 1)?;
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
        let template = match args.next()? {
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

    /// The tokens a call of local macro `name` expands to, or `None` when
    /// no arm matches (or the macro is defined more than once).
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
            if matches(&matcher, &input, &mut binds) {
                return transcribe(body.clone(), &binds);
            }
        }
        None
    }
}

/// `left` joined with each of `right`, every pair, up to [`MAX_VARIANTS`].
fn product(left: Vec<String>, right: impl IntoIterator<Item = String>) -> Option<Vec<String>> {
    let right: Vec<String> = right.into_iter().collect();
    if left.len().checked_mul(right.len())? > MAX_VARIANTS {
        return None;
    }
    Some(
        left.iter()
            .flat_map(|head| right.iter().map(move |tail| format!("{head}{tail}")))
            .collect(),
    )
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
    expr: bool,
    tokens: Vec<TokenTree>,
}

/// Matches `input` against a macro arm's `pattern`, all of it. Repetitions
/// (`$( … )*`) are not supported.
fn matches(
    pattern: &[TokenTree],
    input: &[TokenTree],
    binds: &mut HashMap<String, Capture>,
) -> bool {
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
                    return false;
                };
                if colon.as_char() != ':' {
                    return false;
                }
                let kind = kind.to_string();
                let rest = &input[taken.min(input.len())..];
                let count = match kind.as_str() {
                    "tt" | "block" | "lifetime" => usize::from(!rest.is_empty()),
                    "ident" => usize::from(matches!(rest.first(), Some(TokenTree::Ident(_)))),
                    "literal" => match rest {
                        [TokenTree::Punct(minus), TokenTree::Literal(_), ..]
                            if minus.as_char() == '-' =>
                        {
                            2
                        }
                        [TokenTree::Literal(_), ..] => 1,
                        _ => 0,
                    },
                    "expr" | "ty" | "path" | "pat" | "stmt" => {
                        // Up to the literal token that follows the fragment.
                        match pattern.get(at + 4) {
                            None => rest.len(),
                            Some(TokenTree::Punct(next)) if next.as_char() == '$' => return false,
                            Some(next) => {
                                let next = next.to_string();
                                rest.iter()
                                    .position(|tree| {
                                        matches!(tree, TokenTree::Punct(_) | TokenTree::Ident(_))
                                            && tree.to_string() == next
                                    })
                                    .unwrap_or(rest.len())
                            }
                        }
                    }
                    _ => return false,
                };
                if count == 0 {
                    return false;
                }
                binds.insert(
                    name.to_string(),
                    Capture {
                        expr: kind == "expr",
                        tokens: rest[..count].to_vec(),
                    },
                );
                taken += count;
                at += 4;
            }
            TokenTree::Group(group) => {
                let Some(TokenTree::Group(other)) = input.get(taken) else {
                    return false;
                };
                if other.delimiter() != group.delimiter() {
                    return false;
                }
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                let given: Vec<TokenTree> = other.stream().into_iter().collect();
                if !matches(&inner, &given, binds) {
                    return false;
                }
                taken += 1;
                at += 1;
            }
            token => {
                match input.get(taken) {
                    Some(other) if other.to_string() == token.to_string() => {}
                    _ => return false,
                }
                taken += 1;
                at += 1;
            }
        }
    }
    taken == input.len()
}

/// The arm's body with each `$name` replaced by what it captured.
fn transcribe(body: TokenStream, binds: &HashMap<String, Capture>) -> Option<TokenStream> {
    let tokens: Vec<TokenTree> = body.into_iter().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        match &tokens[at] {
            TokenTree::Punct(dollar) if dollar.as_char() == '$' => match tokens.get(at + 1) {
                // `$crate::path` is `crate::path` inside the crate.
                Some(TokenTree::Ident(name)) if name == "crate" => {
                    out.push(TokenTree::Ident(name.clone()));
                    at += 2;
                }
                Some(TokenTree::Ident(name)) => {
                    let capture = binds.get(&name.to_string())?;
                    if capture.expr && capture.tokens.len() > 1 {
                        // Keeps `a + b` one operand, as the compiler does.
                        out.push(TokenTree::Group(Group::new(
                            Delimiter::None,
                            capture.tokens.iter().cloned().collect(),
                        )));
                    } else {
                        out.extend(capture.tokens.iter().cloned());
                    }
                    at += 2;
                }
                // A repetition.
                _ => return None,
            },
            TokenTree::Group(group) => {
                let mut inner = Group::new(group.delimiter(), transcribe(group.stream(), binds)?);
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
