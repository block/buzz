//! Evaluating checked expressions against a delivery, within a [`Budget`].
//!
//! An expression's cost is bounded three ways: its syntax tree by compile
//! ([`MAX_EXPRESSION_BYTES`](super::MAX_EXPRESSION_BYTES) and the depth
//! limit), its loops by the budget's iteration count and time, which the
//! interpreter checks on every comprehension iteration, and its rendered text
//! or message data by the budget's output size. Without loops, an expression's
//! work is bounded by its size and the payload's.
//!
//! The time limit also bounds memory: an expression that copies the payload on
//! each iteration allocates until the deadline stops it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use cel::objects::{Key, Map};
use cel::{Context, Deadline, Env, ExecutionError, Interrupt, Value};

use super::{Filter, MentionsExpr, MessageDataExpr, MessageExpr, ThreadKeyExpr, PARSE_STACK_BYTES};

/// Why evaluating an expression failed. Each is the expression's fault, or its
/// input's, except [`EvalError::Unavailable`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    /// CEL raised an error, such as a missing field or no matching overload.
    #[error("{0}")]
    Failed(String),
    /// The expression ran more comprehension iterations than the budget allows.
    #[error("expression exceeded {0} loop iterations")]
    TooManyIterations(u64),
    /// The expression ran longer than the budget allows.
    #[error("expression exceeded {0:?}")]
    TimedOut(Duration),
    /// The expression returned a value of the wrong type.
    #[error("expression must return {0}")]
    WrongResult(&'static str),
    /// The rendered text or message data is longer than the budget allows.
    #[error("expression result exceeds {0} bytes")]
    TooLarge(usize),
    /// The thread that evaluates expressions could not start. Not the expression's
    /// fault.
    #[error("could not start the expression evaluator: {0}")]
    Unavailable(String),
}

/// The limits on one expression's evaluation.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Most comprehension iterations, nested ones included.
    pub max_iterations: u64,
    /// Longest evaluation.
    pub timeout: Duration,
    /// Longest rendered text or serialized message data, in UTF-8 bytes.
    pub max_output_bytes: usize,
}

/// A delivery as expressions read it, converted once and shared by every
/// subscription it is evaluated for.
#[derive(Debug, Clone)]
pub struct Delivery {
    event: Value,
    payload: Value,
}

impl Delivery {
    /// The delivery's provider, event type, and the provider's JSON body.
    ///
    /// A JSON number becomes an `int` when it is an integer that fits one,
    /// otherwise a `uint` when it fits that, and a `double` otherwise, so
    /// `payload.number == 42` and `type(payload.number) == int` hold for 42.
    pub fn new(provider: &str, event_type: &str, payload: &serde_json::Value) -> Self {
        let event = HashMap::from([
            ("provider", Value::from(provider)),
            ("type", Value::from(event_type)),
        ]);
        Self {
            event: event.into(),
            payload: to_value(payload),
        }
    }
}

impl Filter {
    /// Whether `delivery` matches this filter.
    pub fn matches(&self, delivery: &Delivery, budget: &Budget) -> Result<bool, EvalError> {
        match evaluate(self.expression(), delivery, budget)? {
            Value::Bool(matched) => Ok(matched),
            _ => Err(EvalError::WrongResult("a boolean")),
        }
    }
}

impl MessageExpr {
    /// The message text this expression renders for `delivery`.
    pub fn render(&self, delivery: &Delivery, budget: &Budget) -> Result<String, EvalError> {
        match evaluate(self.expression(), delivery, budget)? {
            Value::String(text) if text.len() > budget.max_output_bytes => {
                Err(EvalError::TooLarge(budget.max_output_bytes))
            }
            Value::String(text) => Ok(text.to_string()),
            _ => Err(EvalError::WrongResult("a string")),
        }
    }
}

impl ThreadKeyExpr {
    /// The thread key this expression yields for `delivery`; `None` for null.
    pub fn render(
        &self,
        delivery: &Delivery,
        budget: &Budget,
    ) -> Result<Option<String>, EvalError> {
        match evaluate(self.expression(), delivery, budget)? {
            Value::Null => Ok(None),
            Value::String(text) if text.len() > budget.max_output_bytes => {
                Err(EvalError::TooLarge(budget.max_output_bytes))
            }
            Value::String(text) => Ok(Some(text.to_string())),
            _ => Err(EvalError::WrongResult("a string")),
        }
    }
}

impl MentionsExpr {
    /// The strings this expression yields for `delivery`. Null is an empty
    /// list; an item that is not a string is skipped and counted in the
    /// second element.
    pub fn render(
        &self,
        delivery: &Delivery,
        budget: &Budget,
    ) -> Result<(Vec<String>, usize), EvalError> {
        match evaluate(self.expression(), delivery, budget)? {
            Value::Null => Ok((Vec::new(), 0)),
            Value::List(items) => {
                let mut bytes = 0usize;
                let mut strings = Vec::new();
                let mut skipped = 0;
                for item in items.iter() {
                    match item {
                        Value::String(text) => {
                            bytes = bytes
                                .saturating_add(std::mem::size_of::<String>())
                                .saturating_add(text.len());
                            if bytes > budget.max_output_bytes {
                                return Err(EvalError::TooLarge(budget.max_output_bytes));
                            }
                            strings.push(text.to_string());
                        }
                        _ => skipped += 1,
                    }
                }
                Ok((strings, skipped))
            }
            _ => Err(EvalError::WrongResult("a list of strings")),
        }
    }
}

impl MessageDataExpr {
    /// The structured data this expression renders for `delivery`, as compact JSON.
    pub fn render(&self, delivery: &Delivery, budget: &Budget) -> Result<String, EvalError> {
        let json = evaluate(self.expression(), delivery, budget)?
            .json()
            .map_err(|_| EvalError::WrongResult("a value that converts to JSON"))?
            .to_string();
        if json.len() > budget.max_output_bytes {
            return Err(EvalError::TooLarge(budget.max_output_bytes));
        }
        Ok(json)
    }
}

/// The environment every expression runs in: the standard library. Its own
/// iteration limit is unset; [`evaluate`]'s interrupt counts iterations
/// against each budget instead.
static ENV: LazyLock<Arc<Env>> = LazyLock::new(|| Arc::new(Env::stdlib()));

fn evaluate(
    expression: &cel::IdedExpr,
    delivery: &Delivery,
    budget: &Budget,
) -> Result<Value, EvalError> {
    // Evaluation recurses once per tree level, as parsing does, so it runs
    // where the stack fits the deepest tree compile admits.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("webhook-filter-eval".into())
            .stack_size(PARSE_STACK_BYTES)
            .spawn_scoped(scope, || {
                // The interpreter polls this once per comprehension
                // iteration, nested ones included.
                let deadline = Deadline::after(budget.timeout);
                let iterations = AtomicU64::new(0);
                let out_of_iterations = AtomicBool::new(false);
                let interrupt = || {
                    if iterations.fetch_add(1, Ordering::Relaxed) >= budget.max_iterations {
                        out_of_iterations.store(true, Ordering::Relaxed);
                        return true;
                    }
                    deadline.is_interrupted()
                };
                let mut context = Context::with_env(Arc::clone(&ENV));
                context.add_variable_from_value("event", delivery.event.clone());
                context.add_variable_from_value("payload", delivery.payload.clone());
                context.set_interrupt(&interrupt);
                context.resolve(expression).map_err(|error| match error {
                    ExecutionError::Interrupted if out_of_iterations.load(Ordering::Relaxed) => {
                        EvalError::TooManyIterations(budget.max_iterations)
                    }
                    ExecutionError::Interrupted => EvalError::TimedOut(budget.timeout),
                    other => EvalError::Failed(other.to_string()),
                })
            })
            .map_err(|error| EvalError::Unavailable(error.to_string()))?
            .join()
            .unwrap_or_else(|_| {
                Err(EvalError::Failed(
                    "expression could not be evaluated".into(),
                ))
            })
    })
}

fn to_value(json: &serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(Value::Int)
            .or_else(|| n.as_u64().map(Value::UInt))
            .unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN))),
        serde_json::Value::String(s) => Value::from(s.as_str()),
        serde_json::Value::Array(items) => {
            Value::List(Arc::new(items.iter().map(to_value).collect()))
        }
        serde_json::Value::Object(fields) => Value::Map(Map {
            map: Arc::new(
                fields
                    .iter()
                    .map(|(k, v)| (Key::from(k.as_str()), to_value(v)))
                    .collect(),
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{compile_filter, compile_message_data_expr, compile_message_expr};
    use serde_json::json;

    const BUDGET: Budget = Budget {
        max_iterations: 10_000,
        timeout: Duration::from_secs(5),
        max_output_bytes: 1024,
    };

    fn delivery() -> Delivery {
        let items: Vec<u64> = (0..200).collect();
        Delivery::new(
            "github",
            "pull_request",
            &json!({
                "action": "opened", "number": 42, "big": u64::MAX, "ratio": 1.5,
                "title": "Fix the build", "labels": [{"name": "sev1"}], "items": items,
            }),
        )
    }

    #[test]
    fn mentions_charge_each_item_against_the_output_budget() {
        use crate::filter::compile_mentions_expr;
        let delivery = delivery();
        let render = |source: &str, budget: &Budget| {
            compile_mentions_expr(source)
                .unwrap()
                .render(&delivery, budget)
        };
        assert!(matches!(
            render("payload.items.map(i, '')", &BUDGET),
            Err(EvalError::TooLarge(_))
        ));

        let hex = "0123456789abcdef".repeat(4);
        let budget = Budget {
            max_output_bytes: 50 * (std::mem::size_of::<String>() + hex.len()),
            ..BUDGET
        };
        let (strings, skipped) = render(
            &format!("payload.items.filter(i, i < 50).map(i, '{hex}')"),
            &budget,
        )
        .unwrap();
        assert_eq!((strings.len(), skipped), (50, 0));
    }

    #[test]
    fn thread_key_and_mentions_render_their_results() {
        use crate::filter::{compile_mentions_expr, compile_thread_key_expr};
        let delivery = delivery();
        let key = |source: &str| {
            compile_thread_key_expr(source)
                .unwrap()
                .render(&delivery, &BUDGET)
        };
        assert_eq!(
            key("payload.title").unwrap().as_deref(),
            Some("Fix the build")
        );
        assert_eq!(key("null").unwrap(), None);
        assert_eq!(key(r#""""#).unwrap().as_deref(), Some(""));
        assert!(key("payload.number").is_err());

        let list = |source: &str| {
            compile_mentions_expr(source)
                .unwrap()
                .render(&delivery, &BUDGET)
        };
        assert_eq!(
            list(r#"["@a", "b"] + (has(payload.missing) ? ["c"] : [])"#).unwrap(),
            (vec!["@a".to_owned(), "b".to_owned()], 0)
        );
        assert_eq!(list("null").unwrap(), (vec![], 0));
        assert_eq!(
            list(r#"["a", 1, "b"]"#)
                .map(|(v, skipped)| (v.len(), skipped))
                .ok(),
            Some((2, 1)),
            "a non-string entry is skipped and counted"
        );
        assert!(list("payload.title").is_err());
    }

    #[test]
    fn launchdarkly_example_renders_only_the_selected_field() {
        let delivery = Delivery::new(
            "launchdarkly",
            "flag",
            &json!({
                "_id": "audit-42", "kind": "flag", "name": "Example flag",
                "description": "sensitive targeting details"
            }),
        );
        assert_eq!(
            compile_filter(r#"event.type == "flag""#)
                .unwrap()
                .matches(&delivery, &BUDGET),
            Ok(true)
        );
        assert_eq!(
            compile_message_expr(r#""Flag changed: " + payload.name"#)
                .unwrap()
                .render(&delivery, &BUDGET),
            Ok("Flag changed: Example flag".to_owned())
        );
    }

    #[test]
    fn filters_match_deliveries() {
        let delivery = delivery();
        for (source, expected) in [
            (
                r#"event.provider == "github" && event.type == "pull_request""#,
                Ok(true),
            ),
            (
                r#"has(payload.action) && payload.action == "opened""#,
                Ok(true),
            ),
            (r#"payload.action == "closed""#, Ok(false)),
            ("has(payload.missing)", Ok(false)),
            (
                "payload.number == 42 && type(payload.number) == int",
                Ok(true),
            ),
            (
                "type(payload.big) == uint && type(payload.ratio) == double",
                Ok(true),
            ),
            (
                r#"payload.labels.exists(l, l.name.startsWith("sev"))"#,
                Ok(true),
            ),
            ("payload.items.exists(i, i == 199)", Ok(true)),
            ("payload.action", Err(EvalError::WrongResult("a boolean"))),
            (
                "payload.missing == 1",
                Err(EvalError::Failed(String::new())),
            ),
            // 200 × 200 iterations, and `||` cannot absorb the refusal.
            (
                "payload.items.all(a, payload.items.all(b, true)) || true",
                Err(EvalError::TooManyIterations(10_000)),
            ),
        ] {
            let result = compile_filter(source).unwrap().matches(&delivery, &BUDGET);
            match expected {
                Err(EvalError::Failed(_)) => {
                    assert!(
                        matches!(result, Err(EvalError::Failed(ref m)) if !m.is_empty()),
                        "{source}: {result:?}"
                    )
                }
                expected => assert_eq!(result, expected, "{source}"),
            }
        }

        let slow = Budget {
            max_iterations: u64::MAX,
            timeout: Duration::ZERO,
            ..BUDGET
        };
        assert_eq!(
            compile_filter("payload.items.all(i, true)")
                .unwrap()
                .matches(&delivery, &slow),
            Err(EvalError::TimedOut(Duration::ZERO))
        );
    }

    #[test]
    fn messages_render_deliveries() {
        let delivery = delivery();
        let render = |source: &str, budget: &Budget| {
            compile_message_expr(source)
                .unwrap()
                .render(&delivery, budget)
        };
        assert_eq!(
            render(
                r#""PR #" + string(payload.number) + " " + payload.action + ": " + payload.title"#,
                &BUDGET
            ),
            Ok("PR #42 opened: Fix the build".to_owned())
        );
        assert_eq!(
            render("payload.number", &BUDGET),
            Err(EvalError::WrongResult("a string"))
        );
        let tight = Budget {
            max_output_bytes: 13,
            ..BUDGET
        };
        assert!(render("payload.title", &tight).is_ok());
        assert_eq!(
            render(r#"payload.title + "!""#, &tight),
            Err(EvalError::TooLarge(13))
        );
    }

    #[test]
    fn message_data_renders_deliveries_as_json() {
        let delivery = delivery();
        let render = |source: &str| {
            compile_message_data_expr(source)
                .unwrap()
                .render(&delivery, &BUDGET)
        };
        assert_eq!(
            render(r#"{"number": payload.number, "labels": payload.labels.map(l, l.name)}"#),
            Ok(r#"{"labels":["sev1"],"number":42}"#.to_owned())
        );
        assert_eq!(render("payload.title"), Ok(r#""Fix the build""#.to_owned()));
        let tight = Budget {
            max_output_bytes: 13,
            ..BUDGET
        };
        assert_eq!(
            compile_message_data_expr("payload.title")
                .unwrap()
                .render(&delivery, &tight),
            Err(EvalError::TooLarge(13))
        );
        assert!(matches!(
            render("payload.missing"),
            Err(EvalError::Failed(_))
        ));
    }
}
