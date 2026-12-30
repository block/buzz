//! Policy-enforcing instrumentation for logical datastore operations.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::{
    parenthesized, parse_macro_input, Error, Expr, Ident, ItemFn, LitStr, Result, ReturnType,
    Token, Type,
};

/// Pools a span may name in `db.pool.role` (labels of `buzz_db::DbPoolRole`).
const POOL_ROLES: [&str; 4] = ["writer", "reader", "audit", "search"];

struct DatastoreArgs {
    name: LitStr,
    system: LitStr,
    pool: Option<LitStr>,
    shape: Option<Expr>,
    fields: Option<TokenStream2>,
}

impl Parse for DatastoreArgs {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mut name = None;
        let mut system = None;
        let mut pool = None;
        let mut shape = None;
        let mut fields = None;

        while !input.is_empty() {
            let key: Ident = input.parse()?;
            match key.to_string().as_str() {
                "name" => {
                    if name.is_some() {
                        return Err(Error::new(key.span(), "duplicate `name` argument"));
                    }
                    input.parse::<Token![=]>()?;
                    name = Some(input.parse()?);
                }
                "system" => {
                    if system.is_some() {
                        return Err(Error::new(key.span(), "duplicate `system` argument"));
                    }
                    input.parse::<Token![=]>()?;
                    system = Some(input.parse()?);
                }
                "pool" => {
                    if pool.is_some() {
                        return Err(Error::new(key.span(), "duplicate `pool` argument"));
                    }
                    input.parse::<Token![=]>()?;
                    pool = Some(input.parse()?);
                }
                "shape" => {
                    if shape.is_some() {
                        return Err(Error::new(key.span(), "duplicate `shape` argument"));
                    }
                    input.parse::<Token![=]>()?;
                    shape = Some(input.parse()?);
                }
                "fields" => {
                    if fields.is_some() {
                        return Err(Error::new(key.span(), "duplicate `fields` argument"));
                    }
                    let content;
                    parenthesized!(content in input);
                    fields = Some(content.parse()?);
                }
                _ => {
                    return Err(Error::new(
                        key.span(),
                        "expected `name`, `system`, `pool`, `shape`, or `fields`",
                    ))
                }
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(Self {
            name: name.ok_or_else(|| Error::new(input.span(), "missing `name`"))?,
            system: system.ok_or_else(|| Error::new(input.span(), "missing `system`"))?,
            pool,
            shape,
            fields,
        })
    }
}

/// Instruments an async logical datastore operation according to Buzz policy.
///
/// PostgreSQL spans always omit function arguments, use the `buzz_datastore`
/// target, and expose only canonical semantic fields plus explicitly supplied
/// safe fields. An `Err` sets `otel.status_code` and records the error's fixed
/// classification through `buzz_db::error::DatastoreSpanError`: a constant
/// `error.type`, and for driver errors the SQLSTATE and constraint name. The
/// error's text is never formatted, so a function's error type must implement
/// that trait for the function to compile.
///
/// `db.pool.role` is the `pool` argument (default `writer`) unless the
/// operation took a route, which records the serving pool with
/// `db.route.decision` and `db.route.reason` instead. A routed read dropped
/// while it waits on the reader records the reader with no decision. Each is
/// recorded once, when the operation finishes or is dropped (see
/// `buzz_db::datastore_span`).
///
/// The optional `shape` argument is a `Display` expression that says which
/// constraints a read used, never their values (see `buzz_db`'s
/// `query_shape`). It becomes the span's `db.query.shape`. The expression is
/// evaluated once for the span and again for a logged slow completion, so it
/// may only borrow the function's arguments.
///
/// The literal `name` also labels a logical-operation duration histogram. Slow
/// completions are sampled and logged with only that name, outcome, elapsed
/// time, and shape; arguments, error values, and return values are never
/// formatted.
#[proc_macro_attribute]
pub fn datastore_span(args: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as DatastoreArgs);
    let mut function = parse_macro_input!(item as ItemFn);

    if function.sig.asyncness.is_none() {
        return Error::new_spanned(
            function.sig.fn_token,
            "`datastore_span` requires an async function",
        )
        .into_compile_error()
        .into();
    }
    if args.system.value() != "postgresql" {
        return Error::new_spanned(
            args.system,
            "unsupported datastore system; only `postgresql` is currently supported",
        )
        .into_compile_error()
        .into();
    }

    let pool = args
        .pool
        .unwrap_or_else(|| LitStr::new("writer", proc_macro2::Span::call_site()));
    if !POOL_ROLES.contains(&pool.value().as_str()) {
        return Error::new_spanned(
            pool,
            "unsupported pool; expected `writer`, `reader`, `audit`, or `search`",
        )
        .into_compile_error()
        .into();
    }

    let name = args.name;
    let extra_fields = args.fields.map(|tokens| quote!(, #tokens));
    let shape_field = args.shape.map(|shape| quote!(db.query.shape = %#shape,));
    // The span is built here and every field is recorded through this handle,
    // never through `Span::current()`. When a filter disables this span the
    // handle is disabled and records nothing; `Span::current()` would be the
    // caller's span, and this operation's fields would land on it.
    let span = format_ident!("__buzz_datastore_span_7f3a9c");
    let build_span = quote! {
        let #span = ::tracing::span!(
            target: "buzz_datastore",
            ::tracing::Level::INFO,
            #name,
            otel.kind = "client",
            db.system.name = "postgresql",
            #shape_field
            otel.status_code = ::tracing::field::Empty,
            error.type = ::tracing::field::Empty,
            db.response.status_code = ::tracing::field::Empty,
            db.error.constraint = ::tracing::field::Empty,
            db.pool.role = ::tracing::field::Empty,
            db.route.decision = ::tracing::field::Empty,
            db.route.reason = ::tracing::field::Empty
            #extra_fields
        );
    };

    let return_type: Type = match &function.sig.output {
        ReturnType::Type(_, ty) => *ty.clone(),
        ReturnType::Default => syn::parse_quote!(()),
    };
    let returns_result = match &return_type {
        Type::Path(path) => path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "Result"),
        _ => false,
    };
    let original_body = function.block;
    let result = format_ident!("__buzz_datastore_result_7f3a9c");
    let record_error = returns_result.then(|| {
        quote! {
            if let ::std::result::Result::Err(__buzz_datastore_error_7f3a9c) = &#result {
                #span.record("otel.status_code", "ERROR");
                ::buzz_db::datastore_span::record_error(
                    &#span,
                    __buzz_datastore_error_7f3a9c,
                    __buzz_datastore_route_7f3a9c,
                );
            }
        }
    });
    let outcome = if returns_result {
        quote! {
            if #result.is_err() { "error" } else { "success" }
        }
    } else {
        quote!("success")
    };
    function.block = Box::new(syn::parse_quote!({
        #build_span
        let __buzz_datastore_started_7f3a9c = ::std::time::Instant::now();
        let (#result, __buzz_datastore_route_7f3a9c): (#return_type, _) =
            ::tracing::Instrument::instrument(
                ::buzz_db::datastore_span::scoped(async #original_body, &#span, #pool),
                #span.clone(),
            )
            .await;
        #record_error
        let __buzz_datastore_outcome_7f3a9c = #outcome;
        let __buzz_datastore_elapsed_7f3a9c = __buzz_datastore_started_7f3a9c.elapsed();
        ::metrics::histogram!(
            "buzz_db_operation_duration_seconds",
            "operation" => #name,
            "outcome" => __buzz_datastore_outcome_7f3a9c,
        )
        .record(__buzz_datastore_elapsed_7f3a9c.as_secs_f64());
        if __buzz_datastore_elapsed_7f3a9c >= ::std::time::Duration::from_millis(500) {
            static __BUZZ_DATASTORE_SLOW_SAMPLE_7F3A9C:
                ::std::sync::atomic::AtomicU64 = ::std::sync::atomic::AtomicU64::new(0);
            if __BUZZ_DATASTORE_SLOW_SAMPLE_7F3A9C.fetch_add(
                1,
                ::std::sync::atomic::Ordering::Relaxed,
            ) % 100 == 0 {
                let __buzz_datastore_elapsed_ms_7f3a9c =
                    __buzz_datastore_elapsed_7f3a9c
                        .as_millis()
                        .min(::std::primitive::u64::MAX as u128) as u64;
                ::tracing::warn!(
                    target: "buzz_datastore",
                    parent: None,
                    operation = #name,
                    outcome = __buzz_datastore_outcome_7f3a9c,
                    elapsed_ms = __buzz_datastore_elapsed_ms_7f3a9c,
                    #shape_field
                    "slow datastore operation"
                );
            }
        }
        #result
    }));

    quote!(#function).into()
}

#[cfg(test)]
mod tests {
    use super::DatastoreArgs;

    #[test]
    fn parses_safe_tracing_fields() {
        let args: DatastoreArgs = syn::parse_str(
            r#"name = "audit", system = "postgresql", fields(action = %entry.action, from_seq = from_seq, limit = limit)"#,
        )
        .expect("valid arguments");
        assert!(args.fields.is_some());
    }

    #[test]
    fn parses_pool_argument() {
        let args: DatastoreArgs =
            syn::parse_str(r#"name = "search", system = "postgresql", pool = "search""#)
                .expect("valid arguments");
        assert_eq!(
            args.pool.map(|pool| pool.value()).as_deref(),
            Some("search")
        );
    }

    #[test]
    fn parses_shape_argument() {
        let args: DatastoreArgs = syn::parse_str(
            r#"name = "read", system = "postgresql", shape = Shape(q), fields(limit = limit)"#,
        )
        .expect("valid arguments");
        assert!(args.shape.is_some() && args.fields.is_some());
    }

    #[test]
    fn rejects_duplicate_arguments() {
        for args in [
            r#"name = "one", name = "two", system = "postgresql""#,
            r#"name = "one", system = "postgresql", pool = "writer", pool = "search""#,
            r#"name = "one", system = "postgresql", system = "postgresql""#,
            r#"name = "one", system = "postgresql", shape = a, shape = b"#,
            r#"name = "one", system = "postgresql", fields(a = 1), fields(b = 2)"#,
        ] {
            let error = match syn::parse_str::<DatastoreArgs>(args) {
                Ok(_) => panic!("duplicate accepted"),
                Err(error) => error,
            };
            assert!(error.to_string().starts_with("duplicate `"));
        }
    }
}
