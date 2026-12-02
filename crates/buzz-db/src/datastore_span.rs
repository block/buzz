//! Runtime support for `#[datastore_span]`; not a public API.
//!
//! Every field here is written to the span exactly once, when the operation
//! finishes or is dropped unfinished. A second `Span::record` of a field does
//! not replace the first in exported traces: tracing-opentelemetry appends
//! another attribute with the same key, so a span could claim both `writer`
//! and `reader`. Route decisions therefore go to a slot scoped to the
//! innermost datastore span, where a later decision (a writer re-run after a
//! replica failure) replaces an earlier one, and the slot is recorded once at
//! the end.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::DatastoreSpanError;
use crate::DbPoolRole;

/// `error.type` of a history read that waited out its admission permit. The
/// error it returns is the retryable [`sqlx::Error::PoolTimedOut`], but no
/// pool was asked for a connection, so exporting that name would blame a
/// reader pool that may be idle.
pub const ADMISSION_TIMED_OUT: &str = "admission_timed_out";

/// The pool that served an operation, and the route that chose it. Opaque.
#[derive(Clone, Copy)]
pub struct Route {
    pool: DbPoolRole,
    /// `None` while the operation is on `pool` but has not decided a route
    /// yet (waiting on admission, checkout or proof).
    decided: Option<(&'static str, &'static str)>,
    admission_expired: bool,
}

/// The innermost datastore span's route slot. Shared with that span's
/// [`RouteOnDrop`], which records it even if the operation is cancelled.
type RouteSlot = Arc<Mutex<Option<Route>>>;

tokio::task_local! {
    static ROUTE: RouteSlot;
}

fn read_slot(slot: &RouteSlot) -> Option<Route> {
    *slot.lock().unwrap_or_else(PoisonError::into_inner)
}

fn update_slot(slot: &RouteSlot, update: impl FnOnce(Option<Route>) -> Option<Route>) {
    let mut route = slot.lock().unwrap_or_else(PoisonError::into_inner);
    *route = update(*route);
}

/// Record that the innermost enclosing `#[datastore_span]` was served by
/// `pool` through `decision` for `reason`. Each value is a fixed label. A
/// later call within the same span replaces this one; outside any datastore
/// span it does nothing.
pub(crate) fn set_route(pool: DbPoolRole, decision: &'static str, reason: &'static str) {
    let _ = ROUTE.try_with(|slot| {
        update_slot(slot, |_| {
            Some(Route {
                pool,
                decided: Some((decision, reason)),
                admission_expired: false,
            })
        })
    });
}

/// Record that the innermost enclosing `#[datastore_span]` is now waiting on
/// or working in `pool` without having decided its route, so an operation
/// cancelled in that wait exports the pool it was using rather than the
/// macro's default. A later [`set_route`] replaces it.
pub(crate) fn set_pending_pool(pool: DbPoolRole) {
    let _ = ROUTE.try_with(|slot| {
        update_slot(slot, |_| {
            Some(Route {
                pool,
                decided: None,
                admission_expired: false,
            })
        })
    });
}

/// Mark the route of the innermost enclosing `#[datastore_span]` as ended by
/// an expired admission wait: the operation's `PoolTimedOut` is then recorded
/// as [`ADMISSION_TIMED_OUT`]. Call it right after the rejecting
/// [`set_route`]; a later route decision clears the mark.
pub(crate) fn mark_admission_expired() {
    let _ = ROUTE.try_with(|slot| {
        update_slot(slot, |route| {
            route.map(|route| Route {
                admission_expired: true,
                ..route
            })
        })
    });
}

/// Run one datastore operation with its own route slot, returning the route
/// it recorded, if any, and record that route on `span` (see
/// [`record_route`]) exactly once: when the operation finishes, or when it is
/// dropped unfinished. A cancelled read (a sibling filter failed, the client
/// went away) therefore still exports the pool it was using.
///
/// The operation is boxed before it is wrapped. Unboxed, every datastore
/// span would add the whole operation's state plus the task-local scope to
/// its caller's future, and debug builds of deeply nested operations
/// overflow a 2 MiB test-thread stack.
#[doc(hidden)]
pub fn scoped<F: Future>(
    operation: F,
    span: &tracing::Span,
    default_pool: &'static str,
) -> impl Future<Output = (F::Output, Option<Route>)> {
    let operation = Box::pin(operation);
    let slot = RouteSlot::default();
    let on_drop = RouteOnDrop {
        span: span.clone(),
        default_pool,
        slot: Arc::clone(&slot),
    };
    ROUTE.scope(slot, async move {
        // Owned by this future, so it drops when the operation finishes or
        // when the caller drops the operation.
        let on_drop = on_drop;
        let output = operation.await;
        (output, read_slot(&on_drop.slot))
    })
}

/// Records a datastore span's route when its operation ends, however it ends.
struct RouteOnDrop {
    span: tracing::Span,
    default_pool: &'static str,
    slot: RouteSlot,
}

impl Drop for RouteOnDrop {
    fn drop(&mut self) {
        record_route(&self.span, self.default_pool, read_slot(&self.slot));
    }
}

/// Record `db.pool.role`, and for a routed operation `db.route.decision`
/// and `db.route.reason`, on `span`. `default_pool` is the macro's `pool`
/// argument, used when no route was recorded. An operation that ended
/// before deciding its route records only its pool.
fn record_route(span: &tracing::Span, default_pool: &'static str, route: Option<Route>) {
    match route {
        Some(route) => {
            span.record("db.pool.role", route.pool.as_str());
            if let Some((decision, reason)) = route.decided {
                span.record("db.route.decision", decision);
                span.record("db.route.reason", reason);
            }
        }
        None => {
            span.record("db.pool.role", default_pool);
        }
    }
}

/// Record `error`'s fixed classification on `span`: `error.type`, and for a
/// Postgres error `db.response.status_code` (SQLSTATE) and
/// `db.error.constraint`. `route` is the one recorded for the same span; an
/// admission expiry replaces the `PoolTimedOut` it returns with
/// [`ADMISSION_TIMED_OUT`].
///
/// Both driver fields are checked against their expected shape, so a value
/// that is not a SQLSTATE or a plain identifier is dropped rather than
/// recorded.
#[doc(hidden)]
pub fn record_error<E: DatastoreSpanError + ?Sized>(
    span: &tracing::Span,
    error: &E,
    route: Option<Route>,
) {
    let driver = error.span_driver_error().map(|driver| driver.0);
    let error_type = match (route, driver) {
        (Some(route), Some(sqlx::Error::PoolTimedOut)) if route.admission_expired => {
            ADMISSION_TIMED_OUT
        }
        _ => error.span_error_type(),
    };
    span.record("error.type", error_type);
    let Some(sqlx::Error::Database(db)) = driver else {
        return;
    };
    if let Some(code) = db.code().filter(|code| is_sqlstate(code)) {
        span.record("db.response.status_code", code.as_ref());
    }
    if let Some(constraint) = db.constraint().filter(|name| is_plain_identifier(name)) {
        span.record("db.error.constraint", constraint);
    }
}

/// A SQLSTATE is five characters from `[0-9A-Z]`.
fn is_sqlstate(code: &str) -> bool {
    code.len() == 5
        && code
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
}

/// An unquoted Postgres identifier of at most 63 bytes. Buzz names its
/// constraints this way; anything else is not a schema name we chose.
fn is_plain_identifier(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
