//! Row-zero host binding: resolve the request's community from the connection
//! host *before* any handler observes tenant data.
//!
//! Conformance "row zero": `req.community = resolve_host(connection.host)`,
//! bound at connection establishment. The host is the authoritative selector;
//! an unknown or unmapped host fails closed with a generic rejection and never
//! falls through to a default tenant. A client-supplied community (e.g. a token
//! stamp or an `h` tag) may narrow or authenticate authority but can never
//! override the host-derived community.
//!
//! This module owns the *seam* (the [`HostResolver`] trait and the fail-closed
//! [`bind_community`] helper) and the relay-side call site. The DB-backed
//! implementation that queries the `communities` table lives in `buzz-db`
//! (`Db::resolve_host`); the relay depends on the trait, not the query, so the
//! binding is testable without a database.

use buzz_core::tenant::{normalize_host, CommunityId, TenantContext, MAX_HOST_LEN};
use buzz_db::Scope;

/// Resolves a normalized connection host to its community, or `None` when the
/// host maps to no community on this deployment.
///
/// Implementors MUST treat the input as already normalized by
/// [`buzz_core::tenant::normalize_host`] — [`bind_community`] guarantees that,
/// so the stored `communities.host` key and the lookup key agree by
/// construction (the column is `UNIQUE(lower(host))`, frozen in migration
/// `0001`).
///
/// Uses a native `async fn` in trait (no `async-trait` dependency). The relay
/// holds a concrete resolver (`Db`), so callers are generic over `R:
/// HostResolver` and never need `dyn` dispatch.
pub trait HostResolver: Send + Sync {
    /// The error type surfaced when the lookup itself fails (e.g. the database
    /// is unreachable). This is distinct from "host not mapped", which is a
    /// successful lookup returning `None`.
    type Error;

    /// Look up the community for an already-normalized host.
    ///
    /// `Ok(Some(_))` — host maps to a community.
    /// `Ok(None)` — host is valid input but maps to nothing (fail closed).
    /// `Err(_)` — the lookup could not be performed.
    fn resolve_host(
        &self,
        normalized_host: &str,
    ) -> impl std::future::Future<Output = Result<Option<CommunityId>, Self::Error>> + Send;
}

/// The outcome of attempting to bind a request to a community.
#[derive(Debug)]
pub enum BindError<E> {
    /// The host did not map to any community on this deployment. Callers MUST
    /// reject the request with a *generic* error — never echo the host back or
    /// distinguish "unmapped" from other failures, so an unauthenticated
    /// caller cannot probe which hosts exist.
    UnmappedHost,
    /// The resolution lookup itself failed (e.g. database error). Treated as
    /// fail-closed: the request is rejected, never admitted to a default tenant.
    Lookup(E),
}

/// Bind a raw connection host to a [`TenantContext`], failing closed.
///
/// This is the single row-zero entry point. It normalizes the host with the
/// one shared rule, resolves it, and on any non-success (unmapped *or* lookup
/// error) returns a [`BindError`] the caller turns into a generic rejection.
/// There is deliberately no path that yields a default or fallback community.
///
/// The returned [`TenantContext`] carries the *normalized* host, so downstream
/// NIP-05 / audit labelling and the NIP-98 `u`-host check all see the same
/// canonical form the community was resolved from.
pub async fn bind_community<R: HostResolver>(
    resolver: &R,
    raw_host: &str,
) -> Result<TenantContext, BindError<R::Error>> {
    let host = normalize_host(raw_host);
    // Inv_RowZero (host-binding seam): an empty raw_host carries no community
    // evidence — there is no `connection.host` to resolve, so no community can
    // be derived from it. Fail closed BEFORE the resolver lookup. The schema
    // does not forbid an `host = ''` row in `communities`, so without this
    // guard a request with a missing/whitespace-only Host header would silently
    // bind to a misconfigured empty-host community. Reuse `UnmappedHost` (not a
    // distinct variant) so the rejection is byte-identical to any other unmapped
    // host — an unauthenticated caller cannot probe for an empty-host row.
    // A host longer than any `communities.host` can hold maps to nothing
    // either; rejecting it here keeps an unauthenticated caller's arbitrarily
    // long host out of the resolver's caches and off the database.
    if host.is_empty() || host.chars().count() > MAX_HOST_LEN {
        return Err(BindError::UnmappedHost);
    }
    match resolver.resolve_host(&host).await {
        Ok(Some(community)) => Ok(TenantContext::resolved(community, host)),
        Ok(None) => Err(BindError::UnmappedHost),
        Err(e) => Err(BindError::Lookup(e)),
    }
}

/// Resolve the deployment's own community from the configured relay URL host.
///
/// For server-internal paths that have no inbound request `Host` header — the
/// git Smart-HTTP transport, the localhost pre-receive hook callback, the
/// workflow execution sink, and startup tasks — the tenant cannot come from a
/// connection. A relay deployment serves a single canonical host (its
/// `relay_url`), so we resolve that host through the same fail-closed
/// [`bind_community`] path. This is deliberately NOT a default/fallback
/// community: an unmapped `relay_url` host returns the same [`BindError`] as
/// any other unmapped host.
pub async fn bind_deployment_community<R: HostResolver>(
    resolver: &R,
    relay_url: &str,
) -> Result<TenantContext, BindError<R::Error>> {
    bind_community(resolver, &buzz_core::tenant::relay_url_authority(relay_url)).await
}

/// Extract the relay URL authority in the same normalized shape as request
/// `Host` headers and `communities.host`: host plus an explicit non-default
/// port, if present.
///
/// `pub` so startup ([`crate::main`], a separate binary crate) can seed the
/// deployment's own community under the *same* normalized host that live request
/// resolution ([`bind_community`]) will derive — the two must agree or the
/// bootstrapped owner lands in a community no request ever resolves to.
///
/// This is a thin re-export of [`buzz_core::tenant::relay_url_authority`]: the
/// canonical implementation lives in `buzz-core` so the relay seam *and* the
/// `buzz-admin` CLI derive a byte-identical authority (same port/IPv6 handling).
pub use buzz_core::tenant::relay_url_authority;

/// Production [`HostResolver`]: the relay resolves hosts against the durable
/// `communities` host map in Postgres.
///
/// This is the *only* place the relay couples the row-zero seam to buzz-db. The
/// trait keeps `bind_community` and every call site database-free and testable;
/// this impl is the thin adapter from buzz-db's `lookup_community_by_host`
/// (which returns a `CommunityRecord`) to the seam's `CommunityId`. A lookup
/// that succeeds but finds no row is `Ok(None)` — fail-closed, never a default
/// tenant; a lookup that *fails* (DB unreachable) is `Err`, also fail-closed.
impl HostResolver for buzz_db::Db {
    type Error = buzz_db::DbError;

    async fn resolve_host(
        &self,
        normalized_host: &str,
    ) -> Result<Option<CommunityId>, Self::Error> {
        Ok(self
            .lookup_community_by_host(Scope::Fleet, normalized_host)
            .await?
            .map(|record| record.id))
    }
}

/// Request-path [`HostResolver`]: [`buzz_db::Db`] behind
/// [`crate::state::AppState::tenant_host_cache`]. A connection's handshake and
/// its follow-up HTTP requests resolve the same host many times a second, so
/// a mapped host is reread at most once per
/// [`crate::state::TENANT_HOST_CACHE_MAX_AGE`], and concurrent misses share
/// one read through [`crate::state::AppState::tenant_host_reads`]. Unmapped
/// hosts and lookup errors are never cached.
impl HostResolver for crate::state::AppState {
    type Error = buzz_db::DbError;

    async fn resolve_host(
        &self,
        normalized_host: &str,
    ) -> Result<Option<CommunityId>, Self::Error> {
        let fresh = || {
            self.tenant_host_cache
                .get(normalized_host)
                .filter(|(_, read_at)| read_at.elapsed() < crate::state::TENANT_HOST_CACHE_MAX_AGE)
                .map(|(community, _)| community)
        };
        if let Some(community) = fresh() {
            metrics::counter!("buzz_tenant_host_cache_hits_total").increment(1);
            return Ok(Some(community));
        }
        let _turn = self
            .tenant_host_reads
            .turn(normalized_host.to_owned())
            .await;
        if let Some(community) = fresh() {
            metrics::counter!("buzz_tenant_host_cache_hits_total").increment(1);
            return Ok(Some(community));
        }
        metrics::counter!("buzz_tenant_host_cache_misses_total").increment(1);
        let read = self
            .db
            .lookup_community_by_host_read_at(Scope::Fleet, normalized_host)
            .await?;
        let community = read.value.map(|record| record.id);
        if let Some(community) = community {
            self.tenant_host_cache
                .insert(normalized_host.to_owned(), (community, read.read_at));
        }
        Ok(community)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use uuid::Uuid;

    /// In-memory resolver over a fixed host→community map, so the binding seam
    /// is testable without a database.
    struct MapResolver {
        map: HashMap<String, CommunityId>,
        fail: bool,
    }

    impl HostResolver for MapResolver {
        type Error = &'static str;
        async fn resolve_host(
            &self,
            normalized_host: &str,
        ) -> Result<Option<CommunityId>, Self::Error> {
            if self.fail {
                return Err("db down");
            }
            Ok(self.map.get(normalized_host).copied())
        }
    }

    fn resolver_with(host: &str, id: u128) -> MapResolver {
        let mut map = HashMap::new();
        map.insert(
            host.to_string(),
            CommunityId::from_uuid(Uuid::from_u128(id)),
        );
        MapResolver { map, fail: false }
    }

    #[tokio::test]
    async fn maps_known_host_to_its_community() {
        let r = resolver_with("relay.example", 1);
        let ctx = bind_community(&r, "relay.example").await.expect("bound");
        assert_eq!(ctx.community().as_uuid(), &Uuid::from_u128(1));
        assert_eq!(ctx.host(), "relay.example");
    }

    #[tokio::test]
    async fn normalizes_before_lookup_so_variants_resolve_to_one_tenant() {
        // The map holds the canonical form; case/dot/default-port variants must
        // all bind to the same community (they cannot split a tenant).
        let r = resolver_with("relay.example", 7);
        for variant in ["RELAY.EXAMPLE", "relay.example.", "relay.example:443"] {
            let ctx = bind_community(&r, variant)
                .await
                .unwrap_or_else(|_| panic!("variant {variant:?} should bind"));
            assert_eq!(
                ctx.community().as_uuid(),
                &Uuid::from_u128(7),
                "variant {variant:?}"
            );
            assert_eq!(ctx.host(), "relay.example", "variant {variant:?}");
        }
    }

    #[tokio::test]
    async fn deployment_url_keeps_nondefault_port_for_lookup() {
        // `localhost` folds to the canonical `127.0.0.1` (normalize_host), so
        // the seeded key and the derived authority agree on the folded form.
        let r = resolver_with("127.0.0.1:3000", 42);
        let ctx = bind_deployment_community(&r, "ws://localhost:3000")
            .await
            .expect("deployment host should bind with non-default port");
        assert_eq!(ctx.community().as_uuid(), &Uuid::from_u128(42));
        assert_eq!(ctx.host(), "127.0.0.1:3000");

        let wrong = resolver_with("127.0.0.1", 42);
        let err = bind_deployment_community(&wrong, "ws://localhost:3000")
            .await
            .unwrap_err();
        assert!(matches!(err, BindError::UnmappedHost));
    }

    #[tokio::test]
    async fn deployment_loopback_spellings_bind_to_one_community() {
        // A community seeded from any loopback RELAY_URL spelling must be
        // reachable by clients that canonicalized the URL to 127.0.0.1 —
        // this is the localhost-vs-127.0.0.1 agent 404 regression.
        let r = resolver_with("127.0.0.1:3000", 42);
        for url in ["ws://localhost:3000", "ws://127.0.0.1:3000", "ws://[::1]:3000"] {
            let ctx = bind_deployment_community(&r, url)
                .await
                .unwrap_or_else(|_| panic!("url {url:?} should bind"));
            assert_eq!(ctx.community().as_uuid(), &Uuid::from_u128(42), "url {url:?}");
            assert_eq!(ctx.host(), "127.0.0.1:3000", "url {url:?}");
        }
    }

    #[tokio::test]
    async fn deployment_url_normalizes_default_ports() {
        let r = resolver_with("relay.example", 9);
        for url in ["ws://relay.example:80", "wss://relay.example:443"] {
            let ctx = bind_deployment_community(&r, url)
                .await
                .unwrap_or_else(|_| panic!("url {url:?} should bind"));
            assert_eq!(ctx.community().as_uuid(), &Uuid::from_u128(9));
            assert_eq!(ctx.host(), "relay.example", "url {url:?}");
        }
    }

    #[test]
    fn relay_url_authority_preserves_ipv6_brackets() {
        assert_eq!(
            relay_url_authority("ws://[2001:db8::1]:3000"),
            "[2001:db8::1]:3000"
        );
        assert_eq!(relay_url_authority("wss://[2001:db8::1]:443"), "[2001:db8::1]");
        // Loopback IPv6 folds with the other loopback spellings.
        assert_eq!(relay_url_authority("ws://[::1]:3000"), "127.0.0.1:3000");
    }

    #[tokio::test]
    async fn unmapped_host_fails_closed() {
        let r = resolver_with("relay.example", 1);
        let err = bind_community(&r, "evil.example").await.unwrap_err();
        assert!(matches!(err, BindError::UnmappedHost));
    }

    #[tokio::test]
    async fn lookup_error_fails_closed_not_default_tenant() {
        let r = MapResolver {
            map: HashMap::new(),
            fail: true,
        };
        let err = bind_community(&r, "relay.example").await.unwrap_err();
        assert!(matches!(err, BindError::Lookup("db down")));
    }

    mod redteam_attack2 {
        use super::*;

        /// RED gate. Configures a resolver with an `""→CommunityId` mapping
        /// (the schema permits it; no CHECK against empty host exists), then
        /// asks `bind_community` to bind an empty raw_host as a request with
        /// a missing/invalid Host header would. Today this returns
        /// `Ok(TenantContext{community=X})` — the fence collapses to the
        /// misconfigured row. The fix: short-circuit in `bind_community` so
        /// that `normalize_host(raw_host).is_empty()` returns
        /// `Err(BindError::UnmappedHost)` before any resolver lookup.
        ///
        /// Generic-rejection note: we reuse `UnmappedHost` (not a new
        /// `EmptyHost` variant) so the door's response is byte-identical to
        /// any other unmapped host — an unauthenticated caller cannot probe
        /// whether the deployment has an empty-host row.
        ///
        /// Delete this `#[ignore]` when the fix lands; verified RED with
        /// `cargo test -p buzz-relay --include-ignored
        ///   tenant::tests::redteam_attack2::empty_raw_host_fails_closed_even_if_db_has_empty_host_row`

        #[tokio::test]
        async fn empty_raw_host_fails_closed_even_if_db_has_empty_host_row() {
            // Simulate operator misconfig / buggy migration: an empty-host row
            // exists in `communities`. The schema does not forbid this.
            let r = resolver_with("", 0xdeadbeef);

            // A request with a missing or unreadable Host header reaches
            // `bind_community` with raw_host = "" (router.rs:169-172). The
            // fence must reject — the request never supplied a host.
            let err = bind_community(&r, "").await.expect_err(
                "Inv_RowZero: an empty raw_host carries no community evidence; \
                 bind_community must fail closed regardless of the host map",
            );
            assert!(
                matches!(err, BindError::UnmappedHost),
                "fence must produce a generic UnmappedHost (no info leak about \
                 whether an empty-host row exists); got {err:?}",
            );
        }

        /// RED gate. Same property, whitespace-only host: `normalize_host`
        /// trims to empty (`buzz-core::tenant::normalize_host_empty_stays_empty`),
        /// so this is the same fence collapse via a different raw input.
        ///
        /// Delete `#[ignore]` when the fix lands.

        #[tokio::test]
        async fn whitespace_only_raw_host_fails_closed_even_if_db_has_empty_host_row() {
            let r = resolver_with("", 0xdeadbeef);

            let err = bind_community(&r, "   ").await.expect_err(
                "Inv_RowZero: whitespace-only raw_host normalizes to empty \
                 (see buzz-core::tenant::normalize_host) and carries no \
                 community evidence",
            );
            assert!(
                matches!(err, BindError::UnmappedHost),
                "fence must produce a generic UnmappedHost; got {err:?}",
            );
        }

        /// Negative control: a *non-empty* unmapped host must still fail
        /// closed (this already passes — included so the redteam_attack2
        /// module documents both shapes of the fence's intended behavior and
        /// catches a fix that accidentally over-narrows to only-empty).
        #[tokio::test]
        async fn non_empty_unmapped_host_still_fails_closed_after_fix() {
            let r = resolver_with("", 0xdeadbeef);
            let err = bind_community(&r, "evil.example").await.unwrap_err();
            assert!(matches!(err, BindError::UnmappedHost));
        }
    }

    /// A host longer than `communities.host` can hold fails closed as
    /// unmapped before the request-path resolver sees it: no cache or gate
    /// entry and no lookup. The database is unreachable, so a lookup would
    /// fail as `Lookup`, as it does for a host at the limit.
    /// Mutation: drop the length check, or count bytes past the column's
    /// characters → RED.
    #[tokio::test]
    async fn an_overlong_host_fails_closed_before_the_resolver() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://buzz@127.0.0.1:1/buzz",
        )
        .await;
        let overlong = "a".repeat(MAX_HOST_LEN + 1);
        assert!(matches!(
            bind_community(&*state, &overlong).await,
            Err(BindError::UnmappedHost)
        ));
        assert!(state.tenant_host_reads.gate(&overlong).is_none());

        // At the limit, even in multibyte characters, the host is looked up.
        for longest in ["a".repeat(MAX_HOST_LEN), "é".repeat(MAX_HOST_LEN)] {
            assert!(matches!(
                bind_community(&*state, &longest).await,
                Err(BindError::Lookup(_))
            ));
        }
    }

    /// The request-path resolver serves a mapped host from the cache only
    /// while the entry is younger than `TENANT_HOST_CACHE_MAX_AGE`; past
    /// that it rereads, and a failed reread fails closed. The database is
    /// unreachable, so any reread errors.
    /// Mutation: drop the cache read, or its max-age check → RED.
    #[tokio::test]
    async fn app_state_resolver_serves_fresh_cached_hosts_only() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://buzz@127.0.0.1:1/buzz",
        )
        .await;
        let community = CommunityId::from_uuid(Uuid::from_u128(3));
        state.tenant_host_cache.insert(
            "relay.example".into(),
            (community, std::time::Instant::now()),
        );
        let ctx = bind_community(&*state, "RELAY.example")
            .await
            .expect("a fresh cached host binds without the database");
        assert_eq!(ctx.community(), community);

        let aged = std::time::Instant::now()
            .checked_sub(crate::state::TENANT_HOST_CACHE_MAX_AGE)
            .expect("instant past max age");
        state
            .tenant_host_cache
            .insert("relay.example".into(), (community, aged));
        assert!(matches!(
            bind_community(&*state, "relay.example").await,
            Err(BindError::Lookup(_))
        ));
    }
}
