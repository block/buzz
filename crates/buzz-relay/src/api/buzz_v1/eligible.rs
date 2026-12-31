use super::auth::{self, Error};
use crate::state::AppState;
use axum::{
    body::Bytes,
    extract::{OriginalUri, State},
    http::HeaderMap,
    response::Response,
};
use buzz_db::{personal_read::parse_event_id, Scope};
use serde::Deserialize;
use std::{collections::HashSet, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidates {
    installation_id: String,
    event_ids: Vec<String>,
}

impl Candidates {
    fn ids(&self) -> Result<Vec<Vec<u8>>, Error> {
        if !(1..=64).contains(&self.installation_id.len())
            || self.installation_id.contains('\0')
            || !(1..=64).contains(&self.event_ids.len())
        {
            return Err(Error::invalid());
        }
        let mut seen = HashSet::new();
        self.event_ids
            .iter()
            .map(|id| {
                if id.bytes().any(|b| b.is_ascii_uppercase()) || !seen.insert(id) {
                    return Err(Error::invalid());
                }
                parse_event_id(id)
                    .map(|bytes| bytes.to_vec())
                    .ok_or_else(Error::invalid)
            })
            .collect()
    }
}

fn preview_allowed(row: &buzz_db::push::PreviewCandidate, skip_agents_only: bool) -> bool {
    buzz_core::filter::reader_authorized_for_kind(row.kind, || row.reader_tag)
        && (!row.needs_mention || row.mentioned)
        && !(skip_agents_only && row.skip_aware && row.agents_only && (row.title || !row.tagged))
}

pub(super) async fn lookup(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Response, Error> {
    let body = body.map_err(|_| Error::invalid())?;
    if uri.query().is_some() || body.len() > 8192 {
        return Err(Error::invalid());
    }
    let principal = auth::authorize(&state, &slot, &headers, &uri, "POST", Some(&body)).await?;
    let request: Candidates = serde_json::from_slice(&body).map_err(|_| Error::invalid())?;
    let ids = request.ids()?;
    let scope = Scope::User(principal.tenant.community(), principal.actor);
    if !state
        .db
        .push_author_admitted(scope.clone(), crate::push_runtime::push_admission(&state))
        .await
        .map_err(|_| Error::unavailable())?
    {
        return auth::response(serde_json::json!({"eligible_event_ids":[]}));
    }
    let group_kinds: &[u32] = if state.config.mentionable_groups {
        &crate::handlers::groups::MENTIONS_GROUPS_KINDS
    } else {
        &[]
    };
    let rows = state
        .db
        .push_preview_candidates(
            scope,
            &request.installation_id,
            &ids,
            group_kinds,
            crate::handlers::groups::MAX_GROUP_MENTIONS,
        )
        .await
        .map_err(|err| {
            tracing::warn!(%err, "push eligibility lookup failed");
            Error::unavailable()
        })?;
    let eligible: Vec<_> = rows
        .into_iter()
        .filter(|row| preview_allowed(row, state.config.push_skip_agents_only_enabled))
        .map(|row| hex::encode(row.id))
        .collect();
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_preview_recheck(principal.tenant.community()).await;
    auth::recheck(&state, &headers, &principal).await?;
    auth::response(serde_json::json!({"eligible_event_ids":eligible}))
}

#[cfg(test)]
mod tests {
    use super::Candidates;

    #[test]
    fn eligible_pushes_require_bounded_distinct_canonical_ids() {
        let valid = "ab".repeat(32);
        let check = |event_ids| {
            Candidates {
                installation_id: "phone".into(),
                event_ids,
            }
            .ids()
            .is_ok()
        };
        assert!(check((0..64).map(|n| format!("{n:064x}")).collect()));
        assert!(!check((0..65).map(|n| format!("{n:064x}")).collect()));
        assert!(!check(vec![]));
        assert!(!check(vec![valid.clone(), valid.clone()]));
        assert!(!check(vec![valid.to_uppercase()]));
        assert!(!check(vec!["z".repeat(64)]));
    }
}
