//! The Git read doors' conformance trace (`buzz_conformance::git_read`).
//!
//! One `read` step per HTTP request at `info/refs` or `git-upload-pack`,
//! emitted from the decision the door acted on: served, with the manifest it
//! showed and the audit row it wrote, or refused. A request that is served
//! and then fails in Git (hydration, the subprocess, a filter Git refuses)
//! stays served: it was authorized and recorded. Production's tracer is the
//! no-op, and then the trace is empty: no guard, no labels, no body read.

// Response is the natural error type for axum handlers.
#![allow(clippy::result_large_err)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use buzz_conformance::git_read::{
    ReadAction, ReadDoor, ReadGuard, ReadOutcome, ReadStep, ReadTracer,
};
use buzz_conformance::{ActorLabel, CommunityLabel, OpaqueId};
use buzz_core::governance::RepoCoordinate;

use super::transport::{GitAuth, GitRepoParams};
use crate::state::AppState;

/// One request's trace at a read door; empty when the tracer is off.
pub(super) struct ReadTrace(Option<Armed>);

struct Armed {
    _guard: ReadGuard,
    tracer: Arc<dyn ReadTracer>,
    /// The repository as the request named it, for a refusal that may come
    /// before its id is validated.
    named: String,
    community: CommunityLabel,
    actor: String,
    door: ReadDoor,
    emitted: AtomicBool,
}

impl ReadTrace {
    /// Arm the trace at the handler's entry, before anything can refuse.
    /// With the tracer off this does nothing.
    pub(super) fn arm(
        state: &AppState,
        auth: &GitAuth,
        params: &GitRepoParams,
        door: ReadDoor,
    ) -> Self {
        if !state.read_tracer.enabled() {
            return Self(None);
        }
        let seam = match door {
            ReadDoor::InfoRefs => "git_info_refs",
            ReadDoor::UploadPack => "git_upload_pack",
        };
        let (guard, tracer) = ReadGuard::arm(state.read_tracer.clone(), seam);
        Self(Some(Armed {
            _guard: guard,
            tracer,
            named: super::land::coordinate(
                &params.owner,
                params.repo.strip_suffix(".git").unwrap_or(&params.repo),
            )
            .to_string(),
            community: CommunityLabel::from_uuid(*auth.tenant.community().as_uuid()),
            actor: auth.pubkey.to_hex(),
            door,
            emitted: AtomicBool::new(false),
        }))
    }

    /// The read of `repo` (the validated id the decision and its audit row
    /// use) was decided shown at `manifest` and recorded at `record`.
    pub(super) fn served(
        &self,
        repo: &RepoCoordinate,
        manifest: &str,
        record: Option<u64>,
        filter: Option<String>,
    ) {
        if let Some(armed) = &self.0 {
            armed.emit(
                repo.to_string(),
                ReadOutcome::Served,
                Some(manifest),
                record,
                filter,
            );
        }
    }

    /// The filter the request body asks for, for [`Self::served`], with the
    /// body handed back whole. Reads the body only when the trace is armed.
    pub(super) async fn peek_filter(&self, body: Body) -> Result<(Body, Option<String>), Response> {
        if self.0.is_none() {
            return Ok((body, None));
        }
        let (body, filter) = peek_filter(
            body,
            super::transport::UPLOAD_PACK_MAX_DECODED_BYTES as usize,
        )
        .await;
        Ok((body?, filter))
    }

    /// End the request: one that returns before it was served was refused.
    pub(super) fn finish(
        &self,
        response: Result<Response, Response>,
    ) -> Result<Response, Response> {
        if let Some(armed) = &self.0 {
            if response.is_err() && !armed.emitted.load(Ordering::Relaxed) {
                armed.emit(armed.named.clone(), ReadOutcome::Refused, None, None, None);
            }
        }
        response
    }
}

impl Armed {
    fn emit(
        &self,
        repo: String,
        outcome: ReadOutcome,
        manifest: Option<&str>,
        record: Option<u64>,
        filter: Option<String>,
    ) {
        self.emitted.store(true, Ordering::Relaxed);
        self.tracer.record(ReadStep::new(ReadAction::Read {
            community: self.community,
            repo: OpaqueId(repo),
            actor: ActorLabel(self.actor.clone()),
            door: self.door,
            filter,
            outcome,
            manifest: manifest.map(|m| OpaqueId(m.to_string())),
            record,
        }));
    }
}

/// Scan through the first flush, then replay the entire request. Plain
/// bodies bypass the gzip decoder's size check, so bound the peek here too.
async fn peek_filter(body: Body, limit: usize) -> (Result<Body, Response>, Option<String>) {
    use futures_util::StreamExt;

    let mut stream = body.into_data_stream();
    let mut seen = Vec::new();
    let scan = async {
        let mut offset = 0;
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|_| (StatusCode::BAD_REQUEST, "could not read git request"))?;
            let take = chunk.len().min(limit - seen.len());
            seen.extend_from_slice(&chunk[..take]);
            if reaches_flush(&seen, &mut offset) {
                return Ok(chunk.slice(take..));
            }
            if seen.len() == limit {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "git negotiation exceeds trace limit",
                ));
            }
        }
        Ok(axum::body::Bytes::new())
    };
    // The same read bound as the ls-refs peek.
    let scanned = tokio::time::timeout(super::transport::INFO_REFS_TIMEOUT, scan)
        .await
        .unwrap_or(Err((StatusCode::REQUEST_TIMEOUT, "git request timed out")));
    let tail = match scanned {
        Ok(tail) => tail,
        Err(refused) => return (Err(refused.into_response()), None),
    };
    let filter = filter_arg(&seen);
    let replay = futures_util::stream::iter(
        [seen.into(), tail]
            .into_iter()
            .filter(|chunk: &axum::body::Bytes| !chunk.is_empty())
            .map(Ok::<_, axum::Error>),
    )
    .chain(stream);
    (Ok(Body::from_stream(replay)), filter)
}

/// The pkt-lines of `bytes`, up to the first flush packet or a frame that
/// does not parse: `None` for a flush.
fn pkt_lines<'a>(bytes: &'a [u8], offset: &'a mut usize) -> impl Iterator<Item = Option<&'a [u8]>> {
    let mut rest = &bytes[*offset..];
    std::iter::from_fn(move || {
        let len = usize::from_str_radix(std::str::from_utf8(rest.get(..4)?).ok()?, 16).ok()?;
        match len {
            0 => {
                rest = &[];
                Some(None)
            }
            1 | 2 => {
                *offset += 4;
                rest = &rest[4..];
                Some(Some(&[][..]))
            }
            3 => None,
            _ => {
                let line = rest.get(4..len)?;
                *offset += len;
                rest = &rest[len..];
                Some(Some(line))
            }
        }
    })
}

fn reaches_flush(bytes: &[u8], offset: &mut usize) -> bool {
    pkt_lines(bytes, offset).any(|line| line.is_none())
}

fn filter_arg(bytes: &[u8]) -> Option<String> {
    pkt_lines(bytes, &mut 0).flatten().find_map(|line| {
        let spec = line.strip_prefix(b"filter ")?;
        let spec = spec.strip_suffix(b"\n").unwrap_or(spec);
        Some(String::from_utf8_lossy(spec).into_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn pkt(s: &str) -> String {
        format!("{:04x}{s}", s.len() + 4)
    }

    #[test]
    fn finds_the_filter_before_the_first_flush() {
        let v2 = format!(
            "{}{}0001{}{}{}0000",
            pkt("command=fetch\n"),
            pkt("object-format=sha1\n"),
            pkt("thin-pack\n"),
            pkt("want 0123456789012345678901234567890123456789\n"),
            pkt("filter blob:none\n"),
        );
        assert_eq!(filter_arg(v2.as_bytes()).as_deref(), Some("blob:none"));
        assert!(reaches_flush(v2.as_bytes(), &mut 0));

        let v0 = format!(
            "{}{}0000{}",
            pkt("want 0123456789012345678901234567890123456789 ofs-delta\n"),
            pkt("filter tree:0\n"),
            pkt("filter blob:limit=1\n"),
        );
        assert_eq!(filter_arg(v0.as_bytes()).as_deref(), Some("tree:0"));

        let ls_refs = format!("{}0001{}0000", pkt("command=ls-refs\n"), pkt("symrefs\n"));
        assert_eq!(filter_arg(ls_refs.as_bytes()), None);
        assert!(!reaches_flush(pkt("command=fetch\n").as_bytes(), &mut 0));
    }

    #[tokio::test(start_paused = true)]
    async fn the_filter_peek_times_out_on_a_stalled_request() {
        let stalled = futures_util::stream::once(async {
            Ok::<_, std::io::Error>(pkt("command=fetch\n").into_bytes())
        })
        .chain(futures_util::stream::pending());
        let (body, filter) = peek_filter(Body::from_stream(stalled), 1024).await;
        assert_eq!(filter, None);
        assert_eq!(body.unwrap_err().status(), StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn requires_a_flush_within_the_scan_limit() {
        let request = format!("{}0000tail", pkt("filter blob:none\n"));
        let limit = request.len() - 4;
        let no_flush = pkt("filter blob:none\n");
        let (body, _) = peek_filter(Body::from(no_flush.clone()), no_flush.len() - 1).await;
        assert_eq!(body.unwrap_err().status(), StatusCode::PAYLOAD_TOO_LARGE);
        let (body, filter) = peek_filter(Body::from(request.clone()), limit).await;
        assert_eq!(filter.as_deref(), Some("blob:none"));
        assert_eq!(
            axum::body::to_bytes(body.unwrap(), usize::MAX)
                .await
                .unwrap(),
            request.as_bytes()
        );
    }

    #[tokio::test]
    async fn traces_a_filter_after_more_than_64_kib_of_wants() {
        let mut wants = format!("{}0001", pkt("command=fetch\n"));
        for id in 1..=1400 {
            wants.push_str(&pkt(&format!("want {id:040x}\n")));
        }
        assert!(wants.len() > 64 * 1024);
        let tail = format!("{}0000", pkt("filter blob:none\n"));
        let request = format!("{wants}{tail}");
        let chunks = [wants, tail].map(Ok::<_, std::io::Error>);
        let (body, filter) = peek_filter(
            Body::from_stream(futures_util::stream::iter(chunks)),
            request.len(),
        )
        .await;
        assert_eq!(filter.as_deref(), Some("blob:none"));
        let replayed = axum::body::to_bytes(body.unwrap(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replayed, request.as_bytes());
    }

    #[tokio::test]
    async fn the_filter_peek_replays_the_request_whole() {
        let request = format!(
            "{}0001{}0000{}",
            pkt("command=fetch\n"),
            pkt("filter blob:none\n"),
            "trailing bytes"
        );
        let chunks: Vec<Result<Vec<u8>, std::io::Error>> = request
            .as_bytes()
            .chunks(3)
            .map(|c| Ok(c.to_vec()))
            .collect();
        let body = Body::from_stream(futures_util::stream::iter(chunks));
        let (body, filter) = peek_filter(body, 1024).await;
        assert_eq!(filter.as_deref(), Some("blob:none"));
        let replayed = axum::body::to_bytes(body.unwrap(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replayed, request.as_bytes());
    }
}
