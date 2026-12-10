//! The Git read doors' conformance trace (`buzz_conformance::git_read`).
//!
//! One `read` step per HTTP request at `info/refs` or `git-upload-pack`,
//! emitted from the decision the door acted on: served, with the manifest it
//! showed and the audit row it wrote, or refused. A request that is served
//! and then fails in Git (hydration, the subprocess, a filter Git refuses)
//! stays served: it was authorized and recorded. Production's tracer is the
//! no-op, and then nothing here reads the request.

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
use buzz_conformance::{ActorLabel, OpaqueId};

use super::transport::{GitAuth, GitRepoParams};
use crate::state::AppState;

/// The most request bytes read looking for a filter: every filter line Git
/// sends comes before the request's first flush packet.
const FILTER_SCAN_BYTES: usize = 64 * 1024;

/// One request's trace at a read door.
pub(super) struct ReadTrace {
    _guard: ReadGuard,
    tracer: Arc<dyn ReadTracer>,
    repo: String,
    actor: String,
    door: ReadDoor,
    emitted: AtomicBool,
}

impl ReadTrace {
    /// Arm the trace at the handler's entry, before anything can refuse.
    pub(super) fn arm(
        state: &AppState,
        auth: &GitAuth,
        params: &GitRepoParams,
        door: ReadDoor,
    ) -> Self {
        let seam = match door {
            ReadDoor::InfoRefs => "git_info_refs",
            ReadDoor::UploadPack => "git_upload_pack",
        };
        let (guard, tracer) = ReadGuard::arm(state.read_tracer.clone(), seam);
        Self {
            _guard: guard,
            tracer,
            repo: super::land::coordinate(&params.owner, &params.repo).to_string(),
            actor: auth.pubkey.to_hex(),
            door,
            emitted: AtomicBool::new(false),
        }
    }

    fn emit(
        &self,
        outcome: ReadOutcome,
        manifest: Option<&str>,
        record: Option<u64>,
        filter: Option<String>,
    ) {
        self.emitted.store(true, Ordering::Relaxed);
        if !self.tracer.enabled() {
            return;
        }
        self.tracer.record(ReadStep::new(ReadAction::Read {
            repo: OpaqueId(self.repo.clone()),
            actor: ActorLabel(self.actor.clone()),
            door: self.door,
            filter,
            outcome,
            manifest: manifest.map(|m| OpaqueId(m.to_string())),
            record,
        }));
    }

    /// The read was decided shown at `manifest` and recorded at `record`.
    pub(super) fn served(&self, manifest: &str, record: Option<u64>, filter: Option<String>) {
        self.emit(ReadOutcome::Served, Some(manifest), record, filter);
    }

    /// [`Self::served`], with the filter the request body asks for. Reads
    /// the body only when the trace is observed, and hands it back whole.
    pub(super) async fn served_with_filter(
        &self,
        manifest: &str,
        record: Option<u64>,
        body: Body,
    ) -> Result<Body, Response> {
        if !self.tracer.enabled() {
            self.served(manifest, record, None);
            return Ok(body);
        }
        let (body, filter) = peek_filter(body).await;
        self.served(manifest, record, filter);
        body
    }

    /// End the request: one that returns before it was served was refused.
    pub(super) fn finish(
        &self,
        response: Result<Response, Response>,
    ) -> Result<Response, Response> {
        if response.is_err() && !self.emitted.load(Ordering::Relaxed) {
            self.emit(ReadOutcome::Refused, None, None, None);
        }
        response
    }
}

/// Read the request's pkt-lines up to its first flush packet, at most
/// [`FILTER_SCAN_BYTES`], and return the body replayed whole with the
/// `filter <spec>` argument it carries, if any.
async fn peek_filter(body: Body) -> (Result<Body, Response>, Option<String>) {
    use futures_util::StreamExt;

    let mut stream = body.into_data_stream();
    let mut seen = Vec::new();
    while seen.len() < FILTER_SCAN_BYTES && !reaches_flush(&seen) {
        match stream.next().await {
            Some(Ok(chunk)) => seen.extend_from_slice(&chunk),
            Some(Err(_)) => {
                let refused =
                    (StatusCode::BAD_REQUEST, "could not read git request").into_response();
                return (Err(refused), None);
            }
            None => break,
        }
    }
    let filter = filter_arg(&seen);
    let replay =
        futures_util::stream::once(async move { Ok::<_, axum::Error>(seen.into()) }).chain(stream);
    (Ok(Body::from_stream(replay)), filter)
}

/// The pkt-lines of `bytes`, up to the first flush packet or a frame that
/// does not parse: `None` for a flush.
fn pkt_lines(bytes: &[u8]) -> impl Iterator<Item = Option<&[u8]>> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        let len = usize::from_str_radix(std::str::from_utf8(rest.get(..4)?).ok()?, 16).ok()?;
        match len {
            0 => {
                rest = &[];
                Some(None)
            }
            1 | 2 => {
                rest = &rest[4..];
                Some(Some(&[][..]))
            }
            3 => None,
            _ => {
                let line = rest.get(4..len)?;
                rest = &rest[len..];
                Some(Some(line))
            }
        }
    })
}

fn reaches_flush(bytes: &[u8]) -> bool {
    pkt_lines(bytes).any(|line| line.is_none())
}

fn filter_arg(bytes: &[u8]) -> Option<String> {
    pkt_lines(bytes).flatten().find_map(|line| {
        let spec = line.strip_prefix(b"filter ")?;
        let spec = spec.strip_suffix(b"\n").unwrap_or(spec);
        Some(String::from_utf8_lossy(spec).into_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(reaches_flush(v2.as_bytes()));

        let v0 = format!(
            "{}{}0000{}",
            pkt("want 0123456789012345678901234567890123456789 ofs-delta\n"),
            pkt("filter tree:0\n"),
            pkt("filter blob:limit=1\n"),
        );
        assert_eq!(filter_arg(v0.as_bytes()).as_deref(), Some("tree:0"));

        let ls_refs = format!("{}0001{}0000", pkt("command=ls-refs\n"), pkt("symrefs\n"));
        assert_eq!(filter_arg(ls_refs.as_bytes()), None);
        assert!(!reaches_flush(pkt("command=fetch\n").as_bytes()));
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
        let (body, filter) = peek_filter(body).await;
        assert_eq!(filter.as_deref(), Some("blob:none"));
        let replayed = axum::body::to_bytes(body.unwrap(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(replayed, request.as_bytes());
    }
}
