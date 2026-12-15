//! Object-store backend for git-on-object-storage.
//!
//! Implements the create-only, content-addressed write discipline (axiom A1)
//! and the CAS pointer swap (axiom A3) described in
//! `docs/git-on-object-storage.md`.
//!
//! ## The 412 sharp edge
//!
//! `rust-s3 = "0.37"` is shared across the workspace with `buzz-media`. The
//! `fail-on-err` Cargo feature is unified ON across the build graph, which
//! means non-2xx responses arrive here as `S3Error::HttpFailWithBody(code,
//! body)` *before* the caller sees `ResponseData`. The pointer-CAS path treats
//! the precondition-failure status (412) as a *semantic* result (`LostRace`),
//! not an error — see `classify_cas`. Empirically verified against MinIO in
//! `probe::probe_412_surfacing`.
//!
//! ## Content addressing (A1)
//!
//! Pack and manifest keys are the SHA-256 of their bytes. Writes use
//! `If-None-Match: *` so the same key is never overwritten. Readers verify
//! object bytes against the expected digest on `get_verified`; any mismatch is
//! *detectable*, not silent — that is what A1's "create-only + content-address"
//! discipline buys us, independent of bucket immutability features.
//!
//! ## The 503 sharp edge (backpressure != CAS loss)
//!
//! Some conforming, strongly-consistent backends answer a contended same-key
//! CAS write with HTTP **503** (`ServiceUnavailable`) rather than committing
//! or losing outright — observed against a single-node RustFS instance under
//! the A3 boot probe's 32-way `if_match_race` load. 503 is transient
//! backpressure ("try again"), not a CAS outcome: unlike 412 (a competing
//! writer genuinely won), a 503'd write was never adjudicated at all, so the
//! identical write should simply be retried. Treating it as a hard failure —
//! the pre-existing behavior — makes an otherwise-conforming backend look
//! non-conforming and refuses to boot. `is_backend_unavailable` +
//! `retry_on_backpressure` keep 503 distinct from both 2xx and 412: every
//! write path retries a 503 under a bounded jittered-exponential budget, and
//! an exhausted budget surfaces as [`StoreError::Backpressure`], never as
//! `LostRace`.

#![allow(dead_code)] // wired in by the push path in a follow-up commit

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use s3::creds::Credentials;
use s3::error::S3Error;
use s3::{Bucket, Region};
use sha2::{Digest, Sha256};

/// Opaque object-store ETag (used for `If-Match` on pointer CAS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ETag(pub String);

/// Precondition for `put_pointer`.
#[derive(Debug, Clone)]
pub enum Precond {
    /// Create-only: succeed iff the pointer does not yet exist.
    IfNoneMatchStar,
    /// CAS: succeed iff the current ETag matches.
    IfMatch(ETag),
}

/// Bounded jittered-exponential backoff for a backend that answers a
/// contended write with HTTP 503 instead of adjudicating it.
///
/// `max_retries` is the number of retries *after* the first attempt, so a
/// contended key is attempted up to `max_retries + 1` times. Delays use
/// **full jitter** (uniform in `[0, min(base * 2^attempt, max)]`) — the
/// AWS-recommended scheme that decorrelates concurrent racers so they don't
/// re-collide in lockstep against the same backpressured key.
#[derive(Debug, Clone)]
pub struct BackoffConfig {
    /// Retries after the initial attempt. `0` disables retrying.
    pub max_retries: usize,
    /// Base delay; the first backoff is jittered within `[0, base]`.
    pub base_delay: Duration,
    /// Ceiling on any single (pre-jitter) backoff delay.
    pub max_delay: Duration,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            max_retries: 5,
            base_delay: Duration::from_millis(75),
            max_delay: Duration::from_millis(2500),
        }
    }
}

impl BackoffConfig {
    /// Full-jitter backoff for a 0-based `attempt`: uniform random in
    /// `[0, min(base_delay * 2^attempt, max_delay)]`.
    fn delay_for_attempt(&self, attempt: usize) -> Duration {
        let base_ms = self.base_delay.as_millis() as u64;
        let max_ms = self.max_delay.as_millis() as u64;
        // Cap the shift so `1 << attempt` can never overflow; `min(max_ms)`
        // dominates well before the cap anyway.
        let factor = 1u64.checked_shl(attempt.min(20) as u32).unwrap_or(u64::MAX);
        let capped_ms = base_ms.saturating_mul(factor).min(max_ms);
        let jitter = rand::random::<f64>(); // [0, 1)
        Duration::from_millis((capped_ms as f64 * jitter) as u64)
    }
}

/// Does this raw PUT result carry an HTTP 503 (backend unavailable /
/// backpressure)?
///
/// Under the `fail-on-err` feature a 503 arrives as
/// `HttpFailWithBody(503, _)`; without it, as an `Ok(resp)` with status 503.
/// Detect both so the retry path is independent of feature unification.
fn is_backend_unavailable(result: &Result<s3::request::ResponseData, S3Error>) -> bool {
    match result {
        Ok(resp) => resp.status_code() == 503,
        Err(S3Error::HttpFailWithBody(503, _)) => true,
        Err(_) => false,
    }
}

/// Retry `op` while `should_retry` holds, backing off per `cfg`, up to
/// `cfg.max_retries` retries. Returns the final result (success, or the last
/// still-retryable result once the budget is spent).
///
/// Generic over the result type so the 503 backoff policy is unit-testable
/// without a live object store.
async fn retry_on_backpressure<T, E, F, Fut>(
    cfg: &BackoffConfig,
    should_retry: impl Fn(&Result<T, E>) -> bool,
    mut op: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut attempt = 0usize;
    loop {
        let result = op().await;
        if attempt >= cfg.max_retries || !should_retry(&result) {
            return result;
        }
        tokio::time::sleep(cfg.delay_for_attempt(attempt)).await;
        attempt += 1;
    }
}

/// Result of a CAS pointer write.
///
/// `LostRace` is *not* an error — it is the standard outcome of a losing CAS
/// and must be classified here so callers can decide retry vs. non-ff. On
/// `Won`, the returned `ETag` is the PUT response's ETag and can be fed
/// directly into the next `IfMatch` round (verified empirically against MinIO
/// in `probe::probe_full_roundtrip`). A backend that succeeds on the CAS PUT
/// but omits the response ETag is treated as non-conforming and fails the
/// operation with `StoreError::Backend` — see `classify_cas`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    /// CAS succeeded; the new pointer ETag (suitable for the next `IfMatch`).
    Won(ETag),
    /// CAS lost the race (server returned 412).
    LostRace,
}

/// Errors that are *actually* errors — `LostRace` is not one.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The requested key does not exist.
    #[error("object not found: {0}")]
    NotFound(String),
    /// The object is larger than the caller's bounded read budget.
    #[error("object too large: {key} is {size} bytes (max {max})")]
    ObjectTooLarge {
        /// Object key that was read.
        key: String,
        /// Object size reported by the backend.
        size: u64,
        /// Maximum bytes the caller allows for this read.
        max: u64,
    },
    /// A1 detectability fired: the bytes at `key` do not hash to `expected`.
    #[error("digest mismatch on {key}: expected {expected}, got {actual}")]
    DigestMismatch {
        /// Object key that was read.
        key: String,
        /// Digest the caller expected (the content-addressed key).
        expected: String,
        /// Digest computed from the returned bytes.
        actual: String,
    },
    /// The backend answered a write with HTTP 503 (unavailable / backpressure)
    /// even after the bounded retry budget was exhausted. **Distinct from
    /// `LostRace` (412):** the write was never adjudicated — the backend
    /// declined to answer at all — so a caller must not treat it as a lost
    /// race (that would let a false winner through unnoticed on the next
    /// `IfMatch` chain link).
    #[error("backend unavailable (503) after {attempts} retries: {key}")]
    Backpressure {
        /// Object key the throttled write targeted.
        key: String,
        /// Number of retries attempted before giving up (`BackoffConfig::max_retries`).
        attempts: usize,
    },
    /// Any other backend / transport error.
    #[error("s3 backend error: {0}")]
    Backend(#[from] S3Error),
    /// Invalid storage configuration detected at client construction.
    #[error("git store config error: {0}")]
    Config(String),
    /// Conformance probe failed — backend does not satisfy A1/A2/A3.
    #[error(transparent)]
    Probe(ProbeFailure),
}

/// Whether a probe racer's outcome is unknown rather than evidence about A3:
/// it never got a classified response (`Reqwest`/`Http`/`Io` — socket or send
/// failure), or the backend answered 5xx, which S3 documents as a retryable
/// server fault that classifies neither a win nor a precondition loss. The
/// race phases drop these from the observer set; a backend that fails every
/// racer this way still fails closed on the two-observer floor.
fn racer_outcome_unknown(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Backend(
            S3Error::Reqwest(_)
                | S3Error::Http(_)
                | S3Error::Io(_)
                | S3Error::HttpFailWithBody(500..=599, _)
        )
    )
}

/// Configuration for `GitStore::run_conformance_probe`.
///
/// Defaults: 32-way concurrency, 3 rounds. The probe is a deployment gate —
/// run at startup, fail-closed. See `docs/git-on-object-storage.md` §Conformance.
#[derive(Debug, Clone)]
pub struct ProbeConfig {
    /// How many tasks race per round. Must be ≥ 2.
    pub race_width: usize,
    /// How many rounds to run each race phase.
    pub race_rounds: usize,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            race_width: 32,
            race_rounds: 3,
        }
    }
}

/// Returned on a successful probe run. Kept intentionally thin — failure
/// detail lives in `ProbeFailure` (the error variant).
#[derive(Debug, Clone)]
pub struct ProbeReport {
    /// Concurrency used.
    pub race_width: usize,
    /// Rounds executed per race phase.
    pub race_rounds: usize,
    /// Total number of *transport-unknown* per-racer outcomes across all
    /// race rounds (sum of both `if_match_race` and `if_none_match_race`
    /// phases). A "transport-unknown" is a pre-classification failure —
    /// `S3Error::{Reqwest, Http, Io}` — or a 5xx response, meaning the racer
    /// never got a classified response from the backend, so its outcome is
    /// neither evidence for nor against A3 linearizability. Such racers are
    /// dropped from the observer set (see the race phases for the
    /// invariant: `classified >= 2` and `winners == 1` *among classified
    /// observers*).
    ///
    /// Surfaced on the admission log line so a slowly-degrading backend
    /// shows up before it's a probe failure: a passing probe with
    /// non-zero `transport_drops` is "admitted with degraded
    /// observation count," not silently flaky.
    pub transport_drops: usize,
}

/// Failure carrying the phase that failed plus enough context to diagnose.
#[derive(Debug, thiserror::Error)]
#[error("conformance probe failed in phase '{phase}' (round {round}, key {key}): {reason}")]
pub struct ProbeFailure {
    /// One of `sequential`, `if_match_race`, `if_none_match_race`, `etag_consistency`.
    pub phase: &'static str,
    /// Round index (0-based) when this phase ran multiple rounds.
    pub round: usize,
    /// Object key the failure concerns (or `""` if not key-specific).
    pub key: String,
    /// Human-readable detail.
    pub reason: String,
}

impl From<ProbeFailure> for StoreError {
    fn from(f: ProbeFailure) -> Self {
        StoreError::Probe(f)
    }
}

/// Object-store client for git refs.
#[derive(Clone)]
pub struct GitStore {
    bucket: Arc<Bucket>,
    /// Backoff budget for HTTP 503 (backpressure) retries on write paths.
    backoff: BackoffConfig,
}

impl GitStore {
    /// Build a client against an S3-compatible endpoint (e.g. MinIO).
    ///
    /// `addressing_style` is shared with media storage so both paths sign and
    /// route requests consistently. Path style supports the bundled MinIO DNS;
    /// virtual-hosted style supports standard S3 and providers such as Railway.
    ///
    /// Credential selection mirrors [`buzz_media::MediaStorage::new`]:
    /// - both `access_key` and `secret_key` non-empty → static credentials
    ///   (MinIO/local/dev, or any static-key deployment);
    /// - both empty → the AWS default credential chain via
    ///   [`Credentials::default`] (env, profile, web-identity/IRSA, container,
    ///   instance metadata), so the relay can use its pod IAM role;
    /// - exactly one empty → a config error, to surface a half-configured
    ///   static deployment instead of silently falling back to the chain.
    pub fn new(
        endpoint: &str,
        access_key: &str,
        secret_key: &str,
        bucket_name: &str,
        region: &str,
        addressing_style: buzz_media::config::S3AddressingStyle,
    ) -> Result<Self, StoreError> {
        let region = Region::Custom {
            region: region.into(),
            endpoint: endpoint.into(),
        };
        let creds = match (access_key.is_empty(), secret_key.is_empty()) {
            (false, false) => Credentials::new(Some(access_key), Some(secret_key), None, None, None),
            (true, true) => {
                // No static keys configured: resolve from the AWS credential
                // chain (IRSA web-identity, env, profile, instance metadata).
                Credentials::default()
            }
            _ => {
                return Err(StoreError::Config(
                    "s3 access_key and secret_key must be configured together, or both empty to use the AWS credential chain".to_string(),
                ));
            }
        }
        .map_err(|e| StoreError::Backend(S3Error::Credentials(e)))?;
        let bucket = Bucket::new(bucket_name, region, creds).map_err(StoreError::Backend)?;
        let bucket = match addressing_style {
            buzz_media::config::S3AddressingStyle::Path => bucket.with_path_style(),
            buzz_media::config::S3AddressingStyle::Virtual => bucket,
        };
        Ok(Self {
            bucket: Arc::from(bucket),
            backoff: BackoffConfig::default(),
        })
    }

    /// Override the 503 backoff budget (mainly for tests that need a tiny
    /// budget so a persistent 503 surfaces quickly).
    pub fn with_backoff_config(mut self, backoff: BackoffConfig) -> Self {
        self.backoff = backoff;
        self
    }

    /// PUT `key` with 503 backoff-retry applied. Returns the raw retried
    /// result so callers can classify 2xx / 412 / other themselves; a
    /// persistent 503 is left for the caller to map to
    /// `StoreError::Backpressure` (see `backpressure_err`).
    async fn put_with_backoff(
        &self,
        key: &str,
        body: &[u8],
        content_type: &str,
        headers: axum::http::HeaderMap,
    ) -> Result<s3::request::ResponseData, S3Error> {
        retry_on_backpressure(&self.backoff, is_backend_unavailable, || {
            let headers = headers.clone();
            async move {
                self.bucket
                    .put_object_with_content_type_and_headers(
                        key,
                        body,
                        content_type,
                        Some(headers),
                    )
                    .await
            }
        })
        .await
    }

    /// Build the `Backpressure` error for `key` from the configured budget.
    fn backpressure_err(&self, key: &str) -> StoreError {
        StoreError::Backpressure {
            key: key.to_string(),
            attempts: self.backoff.max_retries,
        }
    }

    /// Compute the hex SHA-256 of `bytes`. The content-addressed key.
    pub fn content_key(prefix: &str, bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        format!("{prefix}/{}", hex::encode(h.finalize()))
    }

    /// Derive the idx sidecar key for a content-addressed pack digest.
    ///
    /// The idx is a pure cache derived from `packs/<pack_digest>`, so it is
    /// keyed by the pack digest rather than by the idx bytes. This keeps the
    /// manifest schema unchanged: readers can derive `idx/<pack_digest>` from
    /// each manifest pack key.
    pub fn idx_key_for_pack_digest(pack_digest: &str) -> Result<String, StoreError> {
        if pack_digest.len() != 64 || !pack_digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(StoreError::Backend(S3Error::HttpFailWithBody(
                400,
                format!("invalid pack digest for idx sidecar: {pack_digest:?}"),
            )));
        }
        Ok(format!("idx/{pack_digest}"))
    }

    /// Create-only write of a content-addressed object (pack or manifest).
    ///
    /// **The caller does not choose the key.** It is derived as
    /// `<prefix>/<hex sha256(bytes)>` inside this method. This makes the
    /// idempotency claim *constructive*: a 412 collision means the key already
    /// holds bytes whose digest equals `sha256(these bytes)`, so by A1
    /// (content-addressing) the stored bytes equal these bytes. Without this
    /// enforcement, a buggy caller passing the wrong key would silently break
    /// A1 detectability on read.
    ///
    /// Returns the key under which the object was written.
    async fn put_immutable(
        &self,
        prefix: &str,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<String, StoreError> {
        let key = Self::content_key(prefix, bytes);
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::IF_NONE_MATCH, "*".parse().unwrap());
        match self
            .put_with_backoff(&key, bytes, content_type, headers)
            .await
        {
            Ok(resp) if (200..300).contains(&resp.status_code()) => Ok(key),
            // 412 on a content-addressed key means the key already holds the
            // same bytes (by construction — the key is the digest). A1 is
            // preserved without a defensive GET.
            Err(S3Error::HttpFailWithBody(412, _)) => Ok(key),
            // Retry budget spent on a persistent 503: backpressure, not a
            // semantic outcome — surface it as `Backpressure`.
            Err(S3Error::HttpFailWithBody(503, _)) => Err(self.backpressure_err(&key)),
            Ok(resp) => Err(StoreError::Backend(S3Error::HttpFailWithBody(
                resp.status_code(),
                "unexpected status".into(),
            ))),
            Err(e) => Err(StoreError::Backend(e)),
        }
    }

    /// Write a pack object. Returns the content-addressed key (`packs/<hex>`).
    pub async fn put_pack(&self, bytes: &[u8]) -> Result<String, StoreError> {
        self.put_immutable("packs", bytes, "application/x-git-pack")
            .await
    }

    /// Best-effort create-only write of an idx sidecar for `packs/<pack_digest>`.
    ///
    /// Unlike packs/manifests, the key is not the SHA-256 of `idx_bytes`; it is
    /// `idx/<pack_digest>` so hydrates can derive it without changing manifest
    /// bytes. A 412 is idempotent success for the cache layer: the first writer
    /// already produced the sidecar for this pack, and hydrate validates before
    /// trusting it.
    pub async fn put_idx(&self, pack_digest: &str, idx_bytes: &[u8]) -> Result<String, StoreError> {
        let key = Self::idx_key_for_pack_digest(pack_digest)?;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::IF_NONE_MATCH, "*".parse().unwrap());
        match self
            .put_with_backoff(&key, idx_bytes, "application/x-git-index", headers)
            .await
        {
            Ok(resp) if (200..300).contains(&resp.status_code()) => Ok(key),
            Err(S3Error::HttpFailWithBody(412, _)) => Ok(key),
            Err(S3Error::HttpFailWithBody(503, _)) => Err(self.backpressure_err(&key)),
            Ok(resp) => Err(StoreError::Backend(S3Error::HttpFailWithBody(
                resp.status_code(),
                "unexpected status".into(),
            ))),
            Err(e) => Err(StoreError::Backend(e)),
        }
    }

    /// Read an idx sidecar for `packs/<pack_digest>`.
    ///
    /// A missing idx is a cache miss, not a hydrate failure; callers should
    /// regenerate with `git index-pack`. Other backend failures are surfaced so
    /// callers can decide whether to fall back or fail.
    pub async fn get_idx(
        &self,
        pack_digest: &str,
        max_bytes: u64,
    ) -> Result<Option<Bytes>, StoreError> {
        let key = Self::idx_key_for_pack_digest(pack_digest)?;
        match self.get_limited(&key, max_bytes).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write a manifest object. Returns the content-addressed key (`manifests/<hex>`).
    pub async fn put_manifest(&self, bytes: &[u8]) -> Result<String, StoreError> {
        self.put_immutable("manifests", bytes, "application/json")
            .await
    }

    /// GET an object without digest verification.
    ///
    /// Prefer `get_verified` for pack/manifest reads — that is what enforces A1
    /// detectability. This raw `get` exists for the pointer (whose key is not a
    /// digest).
    pub async fn get(&self, key: &str) -> Result<Bytes, StoreError> {
        match self.bucket.get_object(key).await {
            Ok(resp) => Ok(Bytes::from(resp.to_vec())),
            Err(S3Error::HttpFailWithBody(404, _)) => Err(StoreError::NotFound(key.into())),
            Err(e) => Err(StoreError::Backend(e)),
        }
    }

    /// GET an object and verify its bytes hash to `expected_digest` (hex SHA-256).
    ///
    /// This is the read-side enforcement of A1 — any deviation from the
    /// content-addressed invariant becomes a `DigestMismatch` error, never a
    /// silent corruption.
    pub async fn get_verified(
        &self,
        key: &str,
        expected_digest: &str,
    ) -> Result<Bytes, StoreError> {
        let bytes = self.get(key).await?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let actual = hex::encode(hasher.finalize());
        if actual != expected_digest {
            return Err(StoreError::DigestMismatch {
                key: key.into(),
                expected: expected_digest.into(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// GET an immutable object after rejecting objects larger than `max_bytes`.
    ///
    /// Pack and manifest objects are content addressed and create-only, so the
    /// HEAD result cannot race with a different body at the same key. The
    /// second length check protects against a backend that reports a bad
    /// Content-Length header.
    pub async fn get_verified_limited(
        &self,
        key: &str,
        expected_digest: &str,
        max_bytes: u64,
    ) -> Result<Bytes, StoreError> {
        let bytes = self.get_limited(key, max_bytes).await?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let actual = hex::encode(hasher.finalize());
        if actual != expected_digest {
            return Err(StoreError::DigestMismatch {
                key: key.into(),
                expected: expected_digest.into(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// GET an object after rejecting bodies larger than `max_bytes`.
    pub async fn get_limited(&self, key: &str, max_bytes: u64) -> Result<Bytes, StoreError> {
        let (head, status) = self.bucket.head_object(key).await.map_err(|e| match e {
            S3Error::HttpFailWithBody(404, _) => StoreError::NotFound(key.into()),
            other => StoreError::Backend(other),
        })?;
        if status == 404 {
            return Err(StoreError::NotFound(key.into()));
        }
        if !(200..300).contains(&status) {
            return Err(StoreError::Backend(S3Error::HttpFailWithBody(
                status,
                "unexpected status".into(),
            )));
        }
        if let Some(content_length) = head.content_length {
            let size = u64::try_from(content_length).unwrap_or(u64::MAX);
            if size > max_bytes {
                return Err(StoreError::ObjectTooLarge {
                    key: key.into(),
                    size,
                    max: max_bytes,
                });
            }
        }

        let bytes = self.get(key).await?;
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > max_bytes {
            return Err(StoreError::ObjectTooLarge {
                key: key.into(),
                size,
                max: max_bytes,
            });
        }
        Ok(bytes)
    }

    /// GET the pointer object, returning its ETag and bytes *from the same
    /// response* — atomic snapshot.
    ///
    /// Returns `Ok(None)` if the pointer does not exist (first-push case).
    ///
    /// **Why one GET, not HEAD-then-GET.** A separate HEAD followed by GET
    /// can straddle a concurrent writer: the HEAD's ETag and the GET's body
    /// would describe different pointer versions, and a caller that later
    /// did `IfMatch(etag_from_head)` would be predicating on a version it
    /// never actually read. Reading both fields from the GET response keeps
    /// the snapshot consistent (A2: a single GET observes a single committed
    /// object). Verified empirically in `probe::probe_get_exposes_etag`.
    pub async fn get_pointer(&self, key: &str) -> Result<Option<(ETag, Bytes)>, StoreError> {
        match self.bucket.get_object(key).await {
            Ok(resp) => {
                let headers = resp.headers();
                let etag = headers
                    .get("etag")
                    .or_else(|| headers.get("ETag"))
                    .cloned()
                    .ok_or_else(|| {
                        StoreError::Backend(S3Error::HttpFailWithBody(
                            500,
                            "GET pointer: response missing ETag".into(),
                        ))
                    })?;
                Ok(Some((ETag(etag), Bytes::from(resp.to_vec()))))
            }
            Err(S3Error::HttpFailWithBody(404, _)) => Ok(None),
            Err(e) => Err(StoreError::Backend(e)),
        }
    }

    /// Write the pointer under a precondition (§Push step 7 — the CAS).
    ///
    /// Returns `CasOutcome::LostRace` on 412 (the standard losing outcome).
    /// On `CasOutcome::Won`, the returned `ETag` is read from the response
    /// headers — callers use it as the `If-Match` value for the next CAS.
    pub async fn put_pointer(
        &self,
        key: &str,
        body: &[u8],
        precond: Precond,
    ) -> Result<CasOutcome, StoreError> {
        let mut headers = axum::http::HeaderMap::new();
        match &precond {
            Precond::IfNoneMatchStar => {
                headers.insert(axum::http::header::IF_NONE_MATCH, "*".parse().unwrap());
            }
            Precond::IfMatch(ETag(tag)) => {
                headers.insert(
                    axum::http::header::IF_MATCH,
                    tag.parse().map_err(|_| {
                        StoreError::Backend(S3Error::HttpFailWithBody(
                            400,
                            format!("invalid etag {tag}"),
                        ))
                    })?,
                );
            }
        }
        // 503 (backpressure) is retried with backoff inside `put_with_backoff`;
        // a persistent 503 falls through to `classify_cas` as
        // `HttpFailWithBody(503, _)` and becomes `StoreError::Backpressure` —
        // never `LostRace` (412).
        let result = self
            .put_with_backoff(key, body, "application/json", headers)
            .await;
        self.classify_cas(key, result)
    }

    /// Map a rust-s3 PUT outcome to a `CasOutcome`.
    ///
    /// 412 → `LostRace`. 503 → `StoreError::Backpressure` (backend unavailable
    /// surviving the retry budget — a distinct signal from a lost race). 2xx →
    /// `Won(etag)` (etag read from response headers, empty if missing —
    /// callers must tolerate empty etag and re-HEAD if they need it strictly).
    /// Everything else bubbles as `StoreError::Backend`.
    fn classify_cas(
        &self,
        key: &str,
        result: Result<s3::request::ResponseData, S3Error>,
    ) -> Result<CasOutcome, StoreError> {
        match result {
            Ok(resp) if (200..300).contains(&resp.status_code()) => {
                let headers = resp.headers();
                let etag = headers
                    .get("etag")
                    .or_else(|| headers.get("ETag"))
                    .cloned()
                    .ok_or_else(|| {
                        // Fail closed: a CAS that we can't chain (because the
                        // backend didn't return an ETag) is not a `Won` — it's
                        // a non-conforming backend. The conformance probe will
                        // catch this; in production we'd rather refuse than
                        // hand the caller `ETag("")` and force-fail the next CAS.
                        StoreError::Backend(S3Error::HttpFailWithBody(
                            resp.status_code(),
                            "CAS succeeded but response missing ETag header \
                             (backend does not satisfy ETag-token consistency)"
                                .into(),
                        ))
                    })?;
                Ok(CasOutcome::Won(ETag(etag)))
            }
            Err(S3Error::HttpFailWithBody(412, _)) => Ok(CasOutcome::LostRace),
            Err(S3Error::HttpFailWithBody(503, _)) => Err(self.backpressure_err(key)),
            Ok(resp) => Err(StoreError::Backend(S3Error::HttpFailWithBody(
                resp.status_code(),
                "unexpected status".into(),
            ))),
            Err(e) => Err(StoreError::Backend(e)),
        }
    }

    /// Conformance probe — deployment gate per `docs/git-on-object-storage.md`
    /// §Conformance. Fail-closed: any phase failure returns
    /// `StoreError::Probe(ProbeFailure)` and the caller (relay startup) MUST
    /// refuse to come up.
    ///
    /// Four phases:
    ///
    /// 1. **`sequential`** — write a content-addressed object, read it back,
    ///    verify bytes. Tests A1 (content-addressed write) + A2
    ///    (read-after-write).
    /// 2. **`if_match_race`** — `race_width` parallel `put_pointer` calls
    ///    predicated on the same ETag. Exactly one must `Won`; the rest must
    ///    `LostRace`, apart from racers whose outcome is unknown (dropped, see
    ///    `racer_outcome_unknown`). After each round the pointer must read back
    ///    as the winner's body and ETag, so a dropped racer's write that
    ///    landed anyway cannot pass. Tests A3.
    /// 3. **`if_none_match_race`** — `race_width` parallel create-only writes
    ///    against the same digest-shaped key (the same `put_immutable` path
    ///    `put_pack`/`put_manifest` use). Tests A1 + A3 on the create-only
    ///    primitive. Counts raw HTTP outcomes (exactly one 2xx, rest 412) and
    ///    asserts final stored bytes equal the racers' bytes.
    /// 4. **`etag_consistency`** — round-trip an ETag from `get_pointer` into
    ///    `put_pointer(IfMatch(...))` and assert `Won`. Tests that the token
    ///    is opaque and stable between read and CAS.
    pub async fn run_conformance_probe(&self, cfg: ProbeConfig) -> Result<ProbeReport, StoreError> {
        use std::sync::Arc;
        if cfg.race_width < 2 || cfg.race_rounds == 0 {
            return Err(ProbeFailure {
                phase: "config",
                round: 0,
                key: String::new(),
                reason: format!(
                    "race_width must be ≥ 2 and race_rounds ≥ 1, got {}/{}",
                    cfg.race_width, cfg.race_rounds
                ),
            }
            .into());
        }
        let nonce = uuid::Uuid::new_v4();
        let pointer_key = format!("probe/pointer-{nonce}");
        // Accumulator for *transport-unknown* per-racer outcomes across both
        // race phases. See `ProbeReport::transport_drops` for the rationale.
        let mut transport_drops = 0usize;

        // -- Phase 1: sequential --------------------------------------------------
        for round in 0..cfg.race_rounds {
            let body = format!("probe-sequential-{nonce}-{round}").into_bytes();
            let key = self.put_pack(&body).await?;
            let got = self
                .get_verified(&key, &Self::digest_hex(&body))
                .await
                .map_err(|e| ProbeFailure {
                    phase: "sequential",
                    round,
                    key: key.clone(),
                    reason: format!("read-after-write failed: {e}"),
                })?;
            if got[..] != body[..] {
                return Err(ProbeFailure {
                    phase: "sequential",
                    round,
                    key,
                    reason: "read-after-write bytes mismatch".into(),
                }
                .into());
            }
        }

        // -- Phase 2: if_match_race -----------------------------------------------
        // Seed the pointer with a known value, then race N IfMatch updates.
        let seed = b"probe-pointer-seed".to_vec();
        let _ = self.bucket.delete_object(&pointer_key).await; // ignore 404
        let seed_outcome = self
            .put_pointer(&pointer_key, &seed, Precond::IfNoneMatchStar)
            .await?;
        let mut etag = match seed_outcome {
            CasOutcome::Won(e) => e,
            CasOutcome::LostRace => {
                return Err(ProbeFailure {
                    phase: "if_match_race",
                    round: 0,
                    key: pointer_key,
                    reason: "could not seed pointer (lost race against self)".into(),
                }
                .into())
            }
        };
        for round in 0..cfg.race_rounds {
            let arc_self: Arc<&Self> = Arc::new(self);
            let bodies: Vec<Vec<u8>> = (0..cfg.race_width)
                .map(|i| format!("round={round},racer={i},nonce={nonce}").into_bytes())
                .collect();
            let mut tasks = Vec::with_capacity(cfg.race_width);
            for body in &bodies {
                let me = Arc::clone(&arc_self);
                let pkey = pointer_key.clone();
                let et = etag.clone();
                tasks.push(async move { me.put_pointer(&pkey, body, Precond::IfMatch(et)).await });
            }
            let outcomes = futures_util::future::join_all(tasks).await;
            // Drop-and-floor classification. A `Reqwest`/`Http`/`Io` error
            // means the racer never got a classified response from the
            // backend (couldn't open a socket, send flaked, etc.), and a 5xx
            // is the backend declining to classify it; its outcome is
            // *unknown*, not negative (`racer_outcome_unknown`). A3 is a claim about
            // **observers**: dropping unknowns from the observer set
            // sharpens the assertion ("exactly one winner among observers")
            // and avoids smuggling a network-stack test into the
            // conformance probe. Parse/decode errors (`Utf8`,
            // `ReqwestHeaderToStr`, `SerdeXml`, ...) and non-5xx
            // `HttpFailWithBody` stay in the catch-all — those
            // mean the backend *did* answer but not in the contract shape,
            // which is a real conformance signal.
            let mut classified = 0usize;
            let mut winners = 0usize;
            let mut winner: Option<(ETag, &[u8])> = None;
            for (i, outcome) in outcomes.into_iter().enumerate() {
                match outcome {
                    Ok(CasOutcome::Won(e)) => {
                        classified += 1;
                        winners += 1;
                        winner = Some((e, &bodies[i]));
                    }
                    Ok(CasOutcome::LostRace) => {
                        classified += 1;
                    }
                    Err(e) if racer_outcome_unknown(&e) => {
                        transport_drops += 1;
                        tracing::warn!(
                            phase = "if_match_race",
                            round,
                            racer = i,
                            error = %e,
                            "transport drop (outcome unknown: socket/send failure or 5xx)"
                        );
                    }
                    // A 503 that survived the backoff budget is *unknown*, not
                    // negative: the racer was backpressured and never got a
                    // classified CAS answer. Drop it from the observer set
                    // exactly like a transport drop — the `classified >= 2`
                    // floor still guards A3, and a backend that legitimately
                    // sheds load under contention no longer false-fails.
                    Err(StoreError::Backpressure { .. }) => {
                        transport_drops += 1;
                        tracing::warn!(
                            phase = "if_match_race",
                            round,
                            racer = i,
                            "backpressure drop (503 past retry budget; unknown observation)"
                        );
                    }
                    Err(e) => {
                        return Err(ProbeFailure {
                            phase: "if_match_race",
                            round,
                            key: pointer_key,
                            reason: format!("racer {i}: {e}"),
                        }
                        .into())
                    }
                }
            }
            // A3 needs ≥2 observers to *see* a race. With 31/32 classified
            // and 1 transport drop, the race is well-observed; with 0/32
            // classified the probe didn't run at all — fail closed.
            if classified < 2 {
                return Err(ProbeFailure {
                    phase: "if_match_race",
                    round,
                    key: pointer_key,
                    reason: format!(
                        "race not observed: classified={classified}, transport_drops={}",
                        cfg.race_width - classified
                    ),
                }
                .into());
            }
            let (won_etag, won_body) = match winner {
                Some(w) if winners == 1 => w,
                _ => {
                    return Err(ProbeFailure {
                        phase: "if_match_race",
                        round,
                        key: pointer_key,
                        reason: format!(
                            "expected exactly 1 winner among {classified} classified observers, got {winners}"
                        ),
                    }
                    .into())
                }
            };
            // Counting outcomes alone can't see a dropped racer whose write
            // landed anyway (a backend that commits a stale `If-Match` PUT
            // and then answers 5xx). Read the pointer back and require the
            // winner's exact body and ETag before the next round predicates
            // on that ETag. Without this, the last round has no next round
            // to catch it.
            let stored = self
                .get_pointer(&pointer_key)
                .await
                .map_err(|e| ProbeFailure {
                    phase: "if_match_race",
                    round,
                    key: pointer_key.clone(),
                    reason: format!("post-race read failed: {e}"),
                })?;
            match stored {
                Some((stored_etag, stored_body))
                    if stored_etag == won_etag && stored_body[..] == won_body[..] => {}
                Some((stored_etag, _)) => {
                    return Err(ProbeFailure {
                        phase: "if_match_race",
                        round,
                        key: pointer_key,
                        reason: format!(
                            "post-race read is not the winner's write: \
                             winner etag {}, stored etag {}",
                            won_etag.0, stored_etag.0
                        ),
                    }
                    .into())
                }
                None => {
                    return Err(ProbeFailure {
                        phase: "if_match_race",
                        round,
                        key: pointer_key,
                        reason: "pointer vanished after the race".into(),
                    }
                    .into())
                }
            }
            etag = won_etag;
        }

        // -- Phase 3: if_none_match_race ------------------------------------------
        // N parallel create-only writes targeting the same digest-shaped key.
        // Bypass `put_immutable`'s 412-swallow to count raw outcomes.
        for round in 0..cfg.race_rounds {
            let body = format!("probe-inm-race-{nonce}-{round}").into_bytes();
            let key = Self::content_key("probe/inm-race", &body);
            // Clean slate.
            let _ = self.bucket.delete_object(&key).await;
            let arc_self: Arc<&Self> = Arc::new(self);
            let mut tasks = Vec::with_capacity(cfg.race_width);
            for _ in 0..cfg.race_width {
                let me = Arc::clone(&arc_self);
                let k = key.clone();
                let b = body.clone();
                tasks.push(async move { me.put_immutable_raw(&k, &b).await });
            }
            let results = futures_util::future::join_all(tasks).await;
            // Drop-and-floor: same classification rule as Phase 2. Drop
            // unknown outcomes (socket/send failure or 5xx); count 2xx + 412
            // as the classified observers. Any
            // other status or any non-transport `StoreError` is a real
            // conformance signal and fails closed.
            let mut classified = 0usize;
            let mut twos = 0usize;
            let mut twelves = 0usize;
            for (i, r) in results.into_iter().enumerate() {
                match r {
                    Ok(200..=299) => {
                        classified += 1;
                        twos += 1;
                    }
                    Ok(412) => {
                        classified += 1;
                        twelves += 1;
                    }
                    Ok(code) => {
                        return Err(ProbeFailure {
                            phase: "if_none_match_race",
                            round,
                            key,
                            reason: format!("racer {i}: unexpected status {code}"),
                        }
                        .into())
                    }
                    Err(e) if racer_outcome_unknown(&e) => {
                        transport_drops += 1;
                        tracing::warn!(
                            phase = "if_none_match_race",
                            round,
                            racer = i,
                            error = %e,
                            "transport drop (outcome unknown: socket/send failure or 5xx)"
                        );
                    }
                    // Persistent 503 → unknown observation (see the
                    // `if_match_race` arm): drop it rather than false-fail a
                    // backend that legitimately sheds load under contention.
                    Err(StoreError::Backpressure { .. }) => {
                        transport_drops += 1;
                        tracing::warn!(
                            phase = "if_none_match_race",
                            round,
                            racer = i,
                            "backpressure drop (503 past retry budget; unknown observation)"
                        );
                    }
                    Err(e) => {
                        return Err(ProbeFailure {
                            phase: "if_none_match_race",
                            round,
                            key,
                            reason: format!("racer {i} backend error: {e}"),
                        }
                        .into())
                    }
                }
            }
            // Floor: A3 needs ≥2 observers to *see* a race.
            if classified < 2 {
                return Err(ProbeFailure {
                    phase: "if_none_match_race",
                    round,
                    key,
                    reason: format!(
                        "race not observed: classified={classified}, transport_drops={}",
                        cfg.race_width - classified
                    ),
                }
                .into());
            }
            // Create-only contract: exactly 1×2xx + (classified − 1)×412
            // *among observers*. The previous fixed `race_width − 1` would
            // false-positive on any transport drop; this expression honors
            // the drop-and-floor invariant.
            if twos != 1 || twelves != classified - 1 {
                return Err(ProbeFailure {
                    phase: "if_none_match_race",
                    round,
                    key,
                    reason: format!(
                        "expected 1×2xx + {}×412 among {classified} classified observers, got {twos}×2xx + {twelves}×412",
                        classified - 1
                    ),
                }
                .into());
            }
            // Final bytes must equal the racers' bytes (content-addressed: any
            // winner stored the same bytes by construction).
            let read = self
                .get_verified(&key, &Self::digest_hex(&body))
                .await
                .map_err(|e| ProbeFailure {
                    phase: "if_none_match_race",
                    round,
                    key: key.clone(),
                    reason: format!("post-race verified read failed: {e}"),
                })?;
            if read[..] != body[..] {
                return Err(ProbeFailure {
                    phase: "if_none_match_race",
                    round,
                    key,
                    reason: "post-race bytes mismatch".into(),
                }
                .into());
            }
        }

        // -- Phase 4: etag_consistency --------------------------------------------
        // GET pointer, take its ETag, CAS-update with that ETag, expect Won.
        // Proves the token round-trips opaquely between read and write.
        for round in 0..cfg.race_rounds {
            let (et, _bytes) =
                self.get_pointer(&pointer_key)
                    .await?
                    .ok_or_else(|| ProbeFailure {
                        phase: "etag_consistency",
                        round,
                        key: pointer_key.clone(),
                        reason: "pointer vanished mid-probe".into(),
                    })?;
            let body = format!("probe-etag-{round}-{nonce}").into_bytes();
            match self
                .put_pointer(&pointer_key, &body, Precond::IfMatch(et))
                .await?
            {
                CasOutcome::Won(_) => {}
                CasOutcome::LostRace => {
                    return Err(ProbeFailure {
                        phase: "etag_consistency",
                        round,
                        key: pointer_key,
                        reason: "GET-ETag → IfMatch chain lost race in a quiescent probe".into(),
                    }
                    .into())
                }
            }
        }

        // Cleanup pointer (immutable probe writes accumulate by design; the
        // bucket's retention policy handles them, not the probe).
        let _ = self.bucket.delete_object(&pointer_key).await;

        Ok(ProbeReport {
            race_width: cfg.race_width,
            race_rounds: cfg.race_rounds,
            transport_drops,
        })
    }

    /// Helper: hex SHA-256 of bytes.
    fn digest_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex::encode(h.finalize())
    }

    /// Raw create-only PUT exposed for the probe's race-counting phase, where
    /// we need to *see* 412 outcomes rather than swallow them as idempotent.
    /// Returns the HTTP status code on success-or-412; bubbles other errors.
    async fn put_immutable_raw(&self, key: &str, bytes: &[u8]) -> Result<u16, StoreError> {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::IF_NONE_MATCH, "*".parse().unwrap());
        match self
            .put_with_backoff(key, bytes, "application/octet-stream", headers)
            .await
        {
            Ok(resp) => Ok(resp.status_code()),
            Err(S3Error::HttpFailWithBody(412, _)) => Ok(412),
            // Persistent 503 after the retry budget: report it as a typed
            // `Backpressure` so the probe can drop it as an *unknown*
            // observation (like a transport drop) rather than false-fail the
            // conformance gate against a correctly backpressuring backend.
            Err(S3Error::HttpFailWithBody(503, _)) => Err(self.backpressure_err(key)),
            Err(e) => Err(StoreError::Backend(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idx_key_uses_pack_digest_namespace() {
        let digest = "a".repeat(64);
        assert_eq!(
            GitStore::idx_key_for_pack_digest(&digest).unwrap(),
            format!("idx/{digest}")
        );
    }

    #[test]
    fn idx_key_rejects_non_digest_input() {
        for bad in ["packs/abc", "abc", "../escape", &"g".repeat(64)] {
            assert!(GitStore::idx_key_for_pack_digest(bad).is_err());
        }
    }

    fn test_store() -> GitStore {
        // `Bucket::new` does not open a connection, so this builds a usable
        // `GitStore` for pure classification tests without any live backend.
        GitStore::new(
            "http://localhost:9000",
            "buzz_dev",
            "buzz_dev_secret",
            "buzz-git",
            "us-east-1",
        )
        .expect("build store")
    }

    #[test]
    fn classify_cas_412_is_lost_race() {
        let r = Err(S3Error::HttpFailWithBody(412, "PreconditionFailed".into()));
        assert_eq!(
            test_store().classify_cas("probe/pointer", r).unwrap(),
            CasOutcome::LostRace
        );
    }

    #[test]
    fn classify_cas_503_is_backpressure_not_lost_race() {
        // The core RustFS edge case: a 503 (backend unavailable under
        // contention) must NOT collapse into `LostRace` (412). It is a
        // distinct, typed "unadjudicated" signal.
        let r = Err(S3Error::HttpFailWithBody(503, "ServiceUnavailable".into()));
        let err = test_store()
            .classify_cas("probe/pointer", r)
            .expect_err("503 must not be a CasOutcome");
        match err {
            StoreError::Backpressure { key, attempts } => {
                assert_eq!(key, "probe/pointer");
                assert_eq!(attempts, BackoffConfig::default().max_retries);
            }
            other => panic!("expected Backpressure, got {other:?}"),
        }
    }

    /// Regression: an S3 `500 InternalError` on one probe racer killed relay
    /// startup. A 5xx is an unknown outcome (dropped from the observer set);
    /// every answer in the contract's shape — 412 or another 4xx — still
    /// counts as evidence.
    #[test]
    fn probe_drops_5xx_racers_but_keeps_4xx_as_evidence() {
        let http = |code: u16| StoreError::Backend(S3Error::HttpFailWithBody(code, String::new()));
        for code in [500, 503, 599] {
            assert!(racer_outcome_unknown(&http(code)), "{code} is unknown");
        }
        for code in [400, 403, 412, 499] {
            assert!(!racer_outcome_unknown(&http(code)), "{code} is evidence");
        }
        let io = StoreError::Backend(S3Error::Io(std::io::Error::other("reset")));
        assert!(racer_outcome_unknown(&io));
    }

    #[test]
    fn classify_cas_other_4xx_bubbles() {
        let r = Err(S3Error::HttpFailWithBody(403, "AccessDenied".into()));
        assert!(matches!(
            test_store().classify_cas("probe/pointer", r),
            Err(StoreError::Backend(S3Error::HttpFailWithBody(403, _)))
        ));
    }

    #[test]
    fn is_backend_unavailable_distinguishes_503_from_412() {
        assert!(is_backend_unavailable(&Err(S3Error::HttpFailWithBody(
            503,
            "ServiceUnavailable".into()
        ))));
        assert!(!is_backend_unavailable(&Err(S3Error::HttpFailWithBody(
            412,
            "PreconditionFailed".into()
        ))));
    }

    #[test]
    fn backoff_delay_never_exceeds_configured_max() {
        let cfg = BackoffConfig {
            max_retries: 5,
            base_delay: Duration::from_millis(75),
            max_delay: Duration::from_millis(2500),
        };
        for attempt in 0..10 {
            assert!(cfg.delay_for_attempt(attempt) <= cfg.max_delay);
        }
    }

    #[tokio::test]
    async fn retry_on_backpressure_retries_then_succeeds() {
        let cfg = BackoffConfig {
            max_retries: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        };
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result: Result<u32, u32> = retry_on_backpressure(
            &cfg,
            |r: &Result<u32, u32>| matches!(r, Err(503)),
            || {
                let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err(503)
                    } else {
                        Ok(n as u32)
                    }
                }
            },
        )
        .await;
        assert_eq!(result, Ok(2));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn retry_on_backpressure_stops_at_budget() {
        let cfg = BackoffConfig {
            max_retries: 2,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
        };
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let result: Result<u32, u32> = retry_on_backpressure(
            &cfg,
            |r: &Result<u32, u32>| matches!(r, Err(503)),
            || {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { Err(503) }
            },
        )
        .await;
        assert_eq!(result, Err(503));
        // Initial attempt + max_retries retries = 3 total calls.
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn static_keys_build_store_with_configured_region() {
        let store = GitStore::new(
            "http://localhost:9000",
            "buzz_dev",
            "buzz_dev_secret",
            "buzz-git",
            "us-west-2",
            buzz_media::config::S3AddressingStyle::Path,
        )
        .expect("static creds should build a git store");
        match store.bucket.region {
            Region::Custom { ref region, .. } => assert_eq!(region, "us-west-2"),
            ref other => panic!("expected Custom region, got {other:?}"),
        }
    }

    #[test]
    fn constructor_applies_both_addressing_styles() {
        for (style, expected_url, path_style) in [
            (
                buzz_media::config::S3AddressingStyle::Path,
                "https://storage.example/buzz-git",
                true,
            ),
            (
                buzz_media::config::S3AddressingStyle::Virtual,
                "https://buzz-git.storage.example",
                false,
            ),
        ] {
            let store = GitStore::new(
                "https://storage.example",
                "buzz_dev",
                "buzz_dev_secret",
                "buzz-git",
                "us-east-1",
                style,
            )
            .expect("construct git store");
            assert_eq!(store.bucket.url(), expected_url);
            assert_eq!(store.bucket.is_path_style(), path_style);
        }
    }

    #[test]
    fn partial_static_keys_are_rejected() {
        for (access, secret) in [("buzz_dev", ""), ("", "buzz_dev_secret")] {
            let err = match GitStore::new(
                "http://localhost:9000",
                access,
                secret,
                "buzz-git",
                "us-east-1",
                buzz_media::config::S3AddressingStyle::Path,
            ) {
                Ok(_) => {
                    panic!("partial static creds must not silently use the credential chain")
                }
                Err(err) => err,
            };
            assert!(
                matches!(err, StoreError::Config(_)),
                "expected Config error, got {err:?}"
            );
        }
    }
}

#[cfg(test)]
mod fault_probe {
    //! `run_conformance_probe` against an in-process S3 fake that injects
    //! racer faults at the HTTP boundary, so the responses go through
    //! rust-s3's real `fail-on-err` mapping before the race phases classify
    //! them.

    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    use axum::extract::State;
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};

    use super::*;

    const BUCKET: &str = "buzz-git";

    /// Which `if_none_match_race` PUTs the fake faults.
    #[derive(Clone, Copy)]
    enum InmFault {
        None,
        /// Every racer PUT.
        All(u16),
        /// Every racer PUT once the winner has created the object, leaving
        /// the winner as the only classified observer.
        AllButWinner(u16),
        /// The first racer PUT. Phase-3 racers send identical bytes, so the
        /// fake picks by arrival order.
        First(u16),
    }

    #[derive(Clone)]
    struct Faults {
        /// `if_match_race` racer indices answered with `if_match_status`.
        /// Their bodies carry `racer=<i>`, which is how the fake finds them.
        if_match_racers: Vec<usize>,
        if_match_status: u16,
        /// A non-linearizable backend: a faulted `if_match_race` PUT whose
        /// `If-Match` is already stale is committed anyway before the fault
        /// status goes out. A faulted PUT whose `If-Match` still matches is
        /// answered without mutating and committed late, right after the
        /// round's real winner.
        if_match_stale_commit: bool,
        inm: InmFault,
    }

    #[derive(Default)]
    struct Objects {
        /// key → (body, ETag)
        objects: HashMap<String, (Bytes, String)>,
        versions: u64,
        inm_seen: HashSet<String>,
        late: Option<(String, Bytes)>,
    }

    struct Fake {
        faults: Faults,
        state: Mutex<Objects>,
    }

    fn status(code: u16) -> Response {
        let code = StatusCode::from_u16(code).expect("valid status");
        (code, format!("<Error><Code>{code}</Code></Error>")).into_response()
    }

    impl Fake {
        fn fault(&self, key: &str, body: &[u8], st: &mut Objects) -> Option<u16> {
            if key.starts_with("probe/pointer-") {
                let body = std::str::from_utf8(body).unwrap_or_default();
                let hit = self
                    .faults
                    .if_match_racers
                    .iter()
                    .any(|i| body.contains(&format!(",racer={i},")));
                return hit.then_some(self.faults.if_match_status);
            }
            if key.starts_with("probe/inm-race/") {
                let first = st.inm_seen.insert(key.to_string());
                return match self.faults.inm {
                    InmFault::None => None,
                    InmFault::All(code) => Some(code),
                    InmFault::AllButWinner(code) => st.objects.contains_key(key).then_some(code),
                    InmFault::First(code) => first.then_some(code),
                };
            }
            None
        }

        fn commit(st: &mut Objects, key: String, body: Bytes) -> String {
            st.versions += 1;
            let etag = format!("\"v{}\"", st.versions);
            st.objects.insert(key, (body, etag.clone()));
            etag
        }

        /// A stale write lands now; one that still matches lands after the
        /// next winner.
        fn stale_write(st: &mut Objects, key: String, body: Bytes, stale: bool) {
            if stale {
                Self::commit(st, key, body);
            } else {
                st.late = Some((key, body));
            }
        }

        fn commit_winner(st: &mut Objects, key: String, body: Bytes) -> String {
            let etag = Self::commit(st, key, body);
            if let Some((key, body)) = st.late.take() {
                Self::commit(st, key, body);
            }
            etag
        }

        fn handle(&self, method: Method, key: String, headers: HeaderMap, body: Bytes) -> Response {
            let mut st = self.state.lock().unwrap();
            match method {
                Method::GET => match st.objects.get(&key) {
                    Some((bytes, etag)) => {
                        ([("etag", etag.clone())], bytes.clone()).into_response()
                    }
                    None => status(404),
                },
                Method::DELETE => {
                    st.objects.remove(&key);
                    StatusCode::NO_CONTENT.into_response()
                }
                Method::PUT => {
                    let current = st.objects.get(&key).map(|(_, etag)| etag.as_str());
                    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
                    let precondition_failed = match (header("if-none-match"), header("if-match")) {
                        (Some("*"), _) => current.is_some(),
                        (_, Some(tag)) => current != Some(tag),
                        _ => false,
                    };
                    if let Some(code) = self.fault(&key, &body, &mut st) {
                        if self.faults.if_match_stale_commit {
                            Self::stale_write(&mut st, key, body, precondition_failed);
                        }
                        return status(code);
                    }
                    if precondition_failed {
                        return status(412);
                    }
                    let etag = Self::commit_winner(&mut st, key, body);
                    ([("etag", etag)], "").into_response()
                }
                _ => status(405),
            }
        }
    }

    async fn serve(
        State(fake): State<Arc<Fake>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let prefix = format!("/{BUCKET}/");
        let Some(key) = uri.path().strip_prefix(&prefix) else {
            return status(404);
        };
        fake.handle(method, key.to_string(), headers, body)
    }

    async fn run(faults: Faults) -> Result<ProbeReport, StoreError> {
        let fake = Arc::new(Fake {
            faults,
            state: Mutex::default(),
        });
        let app = axum::Router::new().fallback(serve).with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let store = GitStore::new(
            &format!("http://{addr}"),
            "fake",
            "fake",
            BUCKET,
            "us-east-1",
            buzz_media::config::S3AddressingStyle::Path,
        )
        .expect("construct git store");
        let result = store
            .run_conformance_probe(ProbeConfig {
                race_width: 3,
                race_rounds: 1,
            })
            .await;
        server.abort();
        result
    }

    fn clean() -> Faults {
        Faults {
            if_match_racers: Vec::new(),
            if_match_status: 500,
            if_match_stale_commit: false,
            inm: InmFault::None,
        }
    }

    fn assert_probe_failure(result: Result<ProbeReport, StoreError>, phase: &str, reason: &str) {
        match result {
            Err(StoreError::Probe(f)) => {
                assert_eq!(f.phase, phase, "{f}");
                assert!(f.reason.contains(reason), "{f}");
            }
            other => panic!("expected {phase} probe failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fake_backend_passes_clean_probe() {
        let report = run(clean()).await.expect("clean probe passes");
        assert_eq!(report.transport_drops, 0);
    }

    /// Regression: an S3 `500 InternalError` on one probe racer killed relay
    /// startup. With a winner and a 412 still observed, each race phase drops
    /// the 5xx racer and admits the backend.
    #[tokio::test]
    async fn one_5xx_racer_per_phase_is_dropped_and_admitted() {
        for (phase, faults) in [
            (
                "if_match_race",
                Faults {
                    if_match_racers: vec![0],
                    ..clean()
                },
            ),
            (
                "if_none_match_race",
                Faults {
                    inm: InmFault::First(500),
                    ..clean()
                },
            ),
        ] {
            let report = run(faults)
                .await
                .unwrap_or_else(|e| panic!("{phase}: one 5xx racer must not fail: {e}"));
            assert_eq!(report.transport_drops, 1, "{phase}");
        }
    }

    #[tokio::test]
    async fn too_few_classified_observers_fail_closed() {
        let one_observer = Faults {
            if_match_racers: vec![0, 1],
            ..clean()
        };
        assert_probe_failure(
            run(one_observer).await,
            "if_match_race",
            "race not observed",
        );
        let winner_only = Faults {
            inm: InmFault::AllButWinner(500),
            ..clean()
        };
        assert_probe_failure(
            run(winner_only).await,
            "if_none_match_race",
            "race not observed",
        );
        let all_5xx = Faults {
            inm: InmFault::All(503),
            ..clean()
        };
        assert_probe_failure(
            run(all_5xx).await,
            "if_none_match_race",
            "race not observed",
        );
    }

    /// A racer answered 5xx is dropped as unknown, but its stale write
    /// landed. In the final `if_match_race` round no later `If-Match` round
    /// trips over it, so only the post-race readback stops the backend
    /// from being admitted with a failed payload as the pointer.
    #[tokio::test]
    async fn dropped_racer_whose_stale_write_lands_fails_closed() {
        let stale_commit = Faults {
            if_match_racers: vec![0],
            if_match_stale_commit: true,
            ..clean()
        };
        assert_probe_failure(
            run(stale_commit).await,
            "if_match_race",
            "not the winner's write",
        );
    }

    #[tokio::test]
    async fn unexpected_4xx_racer_fails_closed() {
        let if_match = Faults {
            if_match_racers: vec![0],
            if_match_status: 403,
            ..clean()
        };
        assert_probe_failure(run(if_match).await, "if_match_race", "racer 0");
        let inm = Faults {
            inm: InmFault::First(403),
            ..clean()
        };
        assert_probe_failure(run(inm).await, "if_none_match_race", "backend error");
    }
}

#[cfg(test)]
mod probe {
    //! Empirical probe of rust-s3 + `fail-on-err` + MinIO surfacing of 412.
    //!
    //! Run manually:
    //!   BUZZ_GIT_S3_PROBE=1 cargo test -p buzz-relay --lib \
    //!     api::git::store::probe -- --nocapture --test-threads=1
    //!
    //! Pre-req: `docker compose up minio` and the `buzz-git` bucket exists.

    use super::*;

    fn probe_enabled() -> bool {
        std::env::var("BUZZ_GIT_S3_PROBE").as_deref() == Ok("1")
    }

    fn store() -> GitStore {
        // This is the dedicated backend conformance path, so all connection and
        // signing inputs are overridable for a real provider such as Railway.
        // The hydrate/CAS live tests use explicit local MinIO fixtures instead.
        let endpoint =
            std::env::var("BUZZ_S3_ENDPOINT").unwrap_or_else(|_| "http://localhost:9000".into());
        let access_key = std::env::var("BUZZ_S3_ACCESS_KEY").unwrap_or_else(|_| "buzz_dev".into());
        let secret_key =
            std::env::var("BUZZ_S3_SECRET_KEY").unwrap_or_else(|_| "buzz_dev_secret".into());
        let bucket = std::env::var("BUZZ_S3_BUCKET").unwrap_or_else(|_| "buzz-git".into());
        let region = std::env::var("BUZZ_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
        let addressing_style = std::env::var("BUZZ_S3_ADDRESSING_STYLE")
            .unwrap_or_else(|_| "path".into())
            .parse()
            .expect("BUZZ_S3_ADDRESSING_STYLE must be path or virtual");
        GitStore::new(
            &endpoint,
            &access_key,
            &secret_key,
            &bucket,
            &region,
            addressing_style,
        )
        .expect("connect S3-compatible storage")
    }

    fn sha256_hex(b: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(b);
        hex::encode(h.finalize())
    }

    #[tokio::test]
    async fn probe_412_surfacing() {
        if !probe_enabled() {
            eprintln!("skipping: set BUZZ_GIT_S3_PROBE=1 to run against live MinIO");
            return;
        }
        let st = store();
        let key = format!("probe/cas-{}.txt", uuid::Uuid::new_v4());
        let mut hdrs = axum::http::HeaderMap::new();
        hdrs.insert(axum::http::header::IF_NONE_MATCH, "*".parse().unwrap());
        let r1 = st
            .bucket
            .put_object_with_content_type_and_headers(
                &key,
                b"first",
                "text/plain",
                Some(hdrs.clone()),
            )
            .await;
        assert!((200..300).contains(&r1.expect("first ok").status_code()));
        let r2 = st
            .bucket
            .put_object_with_content_type_and_headers(&key, b"second", "text/plain", Some(hdrs))
            .await;
        assert!(matches!(r2, Err(S3Error::HttpFailWithBody(412, _))));
        let _ = st.bucket.delete_object(&key).await;
    }

    #[tokio::test]
    async fn probe_full_roundtrip() {
        if !probe_enabled() {
            return;
        }
        let st = store();

        // 1. put_pack returns the content-addressed key; get_verified happy path.
        let bytes = b"hello, git on object store".to_vec();
        let key = st.put_pack(&bytes).await.expect("put_pack");
        assert_eq!(key, format!("packs/{}", sha256_hex(&bytes)));
        let got = st
            .get_verified(&key, &sha256_hex(&bytes))
            .await
            .expect("verified read");
        assert_eq!(&got[..], &bytes[..]);

        // 2. put_pack is idempotent — second call returns the same key.
        let key2 = st.put_pack(&bytes).await.expect("idempotent");
        assert_eq!(key, key2);

        // 3. get_verified detects corruption — wrong expected digest fails.
        let bogus = "0".repeat(64);
        let err = st.get_verified(&key, &bogus).await.unwrap_err();
        assert!(matches!(err, StoreError::DigestMismatch { .. }));

        // 4. pointer lifecycle: get_pointer (None) → put_pointer(IfNoneMatchStar)
        //    → get_pointer (Some) → put_pointer(IfMatch correct) → put_pointer(IfMatch wrong, LostRace).
        let pkey = format!("pointers/{}.json", uuid::Uuid::new_v4());
        assert!(st.get_pointer(&pkey).await.expect("get none").is_none());

        let p1 = br#"{"manifest":"d1"}"#;
        let r = st
            .put_pointer(&pkey, p1, Precond::IfNoneMatchStar)
            .await
            .expect("first cas");
        let e1 = match r {
            CasOutcome::Won(e) => e,
            CasOutcome::LostRace => panic!("first INM* should win"),
        };
        eprintln!("Won.etag from PUT response: {:?}", e1.0);

        // Second INM* must lose.
        let r = st
            .put_pointer(&pkey, b"{}", Precond::IfNoneMatchStar)
            .await
            .expect("second cas");
        assert_eq!(r, CasOutcome::LostRace, "second INM* must lose");

        // Chain CAS directly on the PUT-returned ETag (no HEAD round-trip).
        // MinIO returns the ETag in the PUT response; this proves callers can
        // chain `Won → IfMatch → Won` without re-reading the pointer.
        assert!(!e1.0.is_empty(), "MinIO should populate PUT response ETag");
        let p2 = br#"{"manifest":"d2"}"#;
        let r = st
            .put_pointer(&pkey, p2, Precond::IfMatch(e1.clone()))
            .await
            .expect("cas2");
        let e2 = match r {
            CasOutcome::Won(e) => e,
            CasOutcome::LostRace => panic!("IfMatch with fresh etag should win"),
        };

        // Stale IfMatch (reuse the *first* etag, which has been superseded) → LostRace.
        let r = st
            .put_pointer(&pkey, b"{}", Precond::IfMatch(e1))
            .await
            .expect("cas3");
        assert_eq!(r, CasOutcome::LostRace, "stale IfMatch must lose");

        // get_pointer's etag matches the most recent PUT-returned etag.
        let (etag_now, _body) = st.get_pointer(&pkey).await.expect("get").expect("exists");
        assert_eq!(etag_now, e2, "get_pointer etag matches PUT-response etag");

        // Cleanup.
        let _ = st.bucket.delete_object(&pkey).await;
        let _ = st.bucket.delete_object(&key).await;
    }

    /// End-to-end conformance probe against MinIO. This is the same code path
    /// that will run at relay startup as a deployment gate.
    #[tokio::test]
    async fn probe_conformance() {
        if !probe_enabled() {
            return;
        }
        let st = store();
        let report = st
            .run_conformance_probe(ProbeConfig {
                race_width: 8,
                race_rounds: 2,
            })
            .await
            .expect("conformance probe");
        eprintln!("✓ probe report: {report:?}");
        assert_eq!(report.race_width, 8);
        assert_eq!(report.race_rounds, 2);
    }

    /// Quick probe: confirm rust-s3's `get_object` exposes ETag on the response.
    #[tokio::test]
    async fn probe_get_exposes_etag() {
        if !probe_enabled() {
            return;
        }
        let st = store();
        let key = format!("probe/etag-{}.txt", uuid::Uuid::new_v4());
        st.bucket
            .put_object_with_content_type(&key, b"hi", "text/plain")
            .await
            .expect("put");
        let resp = st.bucket.get_object(&key).await.expect("get");
        let headers = resp.headers();
        eprintln!("GET headers: {headers:?}");
        let etag = headers.get("etag").or_else(|| headers.get("ETag")).cloned();
        assert!(etag.is_some(), "GET response must carry ETag header");
        eprintln!("ETag from GET: {etag:?}");
        let _ = st.bucket.delete_object(&key).await;
    }
}
