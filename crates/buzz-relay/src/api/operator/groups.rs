//! Operator-mediated group management for a community member.
//!
//! A trusted operator vouches only for which person its signed-in caller is
//! (`actor_pubkey`), as for invites. Each write becomes the command a client
//! would send (kind:9007, 9002, 9000 or 9001), signed by the relay with an
//! `["actor", <pubkey>]` tag, and runs through the same validation, storage
//! and side effects as that client's event would
//! ([`side_effects::command_actor`]). The relay's group rules decide; the
//! event log records each change and who made it.
//!
//! Errors carry a stable `code`: `not_operator`, `invalid_request`,
//! `community_not_found`, `community_not_served`, `not_member`,
//! `group_not_found`, `not_admin` or `rejected`.

use std::collections::HashMap;

use buzz_core::channel::ChannelType;
use buzz_db::channel::ChannelRecord;
use nostr::{Event, EventBuilder, Kind, Tag};

use super::*;
use crate::handlers::ingest::{self, IngestError};
use crate::handlers::side_effects::{self, PutUserRefused, PutUserReport};

const GROUPS_PATH: &str = "/operator/communities/groups";
const UPDATE_PATH: &str = "/operator/communities/groups/update";
const MEMBERS_PATH: &str = "/operator/communities/groups/members";
const PEOPLE_PATH: &str = "/operator/communities/members";

/// Most people one members request may add or remove, the kind:9000 limit.
const MAX_MEMBER_CHANGES: usize = side_effects::MAX_PUT_USER_TARGETS;
/// Most people the people picker returns.
const PEOPLE_LIMIT: usize = 50;

type Error = (StatusCode, Json<Value>);

fn invalid(message: &str) -> Error {
    coded_api_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn group_not_found() -> Error {
    coded_api_error(StatusCode::NOT_FOUND, "group_not_found", "group not found")
}

/// The community member an operator request acts for.
struct Actor {
    tenant: TenantContext,
    pubkey: [u8; 32],
}

impl Actor {
    fn community(&self) -> CommunityId {
        self.tenant.community()
    }
}

/// Authenticates the deployment operator.
async fn authorize(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    raw_query: Option<&str>,
    body: Option<&[u8]>,
) -> Result<(), Error> {
    authorize_operator_request(state, slot, headers, method, path, raw_query, body)
        .await
        .map(|_| ())
        .map_err(|error| match error.0 {
            StatusCode::FORBIDDEN => {
                let (status, Json(mut body)) = error;
                body["code"] = "not_operator".into();
                (status, Json(body))
            }
            _ => error,
        })
}

/// Resolves `actor_pubkey` in `community_id`, who must be one of its
/// members.
async fn resolve_actor(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    community_id: Option<Uuid>,
    actor_pubkey: Option<&str>,
) -> Result<Actor, Error> {
    let community_id = community_id.ok_or_else(|| invalid("missing community_id"))?;
    let actor = actor_pubkey
        .and_then(validate_pubkey_hex)
        .ok_or_else(|| invalid("invalid actor_pubkey: expected 64-char hex pubkey"))?;
    let community = CommunityId::from_uuid(community_id);
    // Archived, deleted and deleting communities have no host here.
    let host = state
        .db
        .lookup_community_host(community)
        .await
        .map_err(|e| internal_error(&format!("group community host lookup: {e}")))?
        .ok_or_else(|| {
            coded_api_error(
                StatusCode::NOT_FOUND,
                "community_not_found",
                "community not found",
            )
        })?;
    if !crate::single_community::serves_host(&state.config, &host) {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "community_not_served",
            "community is not served in single-community mode",
        ));
    }
    slot.in_community(community);
    if state
        .db
        .get_relay_member(community, &actor)
        .await
        .map_err(|e| internal_error(&format!("group actor lookup: {e}")))?
        .is_none()
    {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "not_member",
            "actor is not a member of this community",
        ));
    }
    let pubkey = hex::decode(&actor)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| invalid("invalid actor_pubkey: expected 64-char hex pubkey"))?;
    Ok(Actor {
        tenant: TenantContext::resolved(community, &host),
        pubkey,
    })
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(body).map_err(|e| invalid(&format!("invalid group request JSON: {e}")))
}

/// A refusal's text without the `invalid: ` prefix event OK messages carry.
fn refusal_text(message: &str) -> String {
    message
        .strip_prefix("invalid: ")
        .unwrap_or(message)
        .to_owned()
}

/// The command a client would send for this change, signed by the relay for
/// `actor`.
fn command(
    state: &AppState,
    kind: u16,
    actor: &Actor,
    tags: Vec<Vec<String>>,
) -> Result<Event, Error> {
    // Each request is its own command: without a unique tag, two identical
    // requests in the same second would sign the same event, and the second
    // would be taken for a resend of the first and not applied.
    let actor_tag = vec!["actor".to_owned(), hex::encode(actor.pubkey)];
    let request_tag = vec!["request".to_owned(), Uuid::new_v4().to_string()];
    let tags = tags
        .into_iter()
        .chain([actor_tag, request_tag])
        .map(Tag::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| internal_error(&format!("group command tag: {e}")))?;
    EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .sign_with_keys(&state.relay_keypair)
        .map_err(|e| internal_error(&format!("group command signing: {e}")))
}

/// Refuses a write from a banned or timed-out actor, as ingest does.
async fn check_may_write(state: &AppState, actor: &Actor, kind: u16) -> Result<(), Error> {
    let pubkey = nostr::PublicKey::from_slice(&actor.pubkey)
        .map_err(|e| internal_error(&format!("group actor key: {e}")))?;
    ingest::enforce_write_restriction(state, &actor.tenant, u32::from(kind), &pubkey)
        .await
        .map_err(|error| ingest_error(error, "rejected"))
}

/// Maps an ingest refusal to `code`, and anything else to a server error.
fn ingest_error(error: IngestError, code: &'static str) -> Error {
    match error {
        IngestError::Rejected(message) | IngestError::AuthFailed(message) => coded_api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            code,
            &refusal_text(&message),
        ),
        IngestError::Ban { legacy, .. } => ingest_error(*legacy, code),
        IngestError::CanvasConflict(message) | IngestError::Internal(message) => {
            internal_error(&message)
        }
    }
}

/// A refusal the group's rules gave: `not_admin` when the actor is not one
/// of its owners or admins, `rejected` otherwise. This only names the
/// refusal; the rules already decided it.
async fn refusal(state: &Arc<AppState>, actor: &Actor, group: Uuid, message: &str) -> Error {
    match side_effects::actor_has_channel_authority(state, actor.community(), group, &actor.pubkey)
        .await
    {
        Ok(true) => coded_api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "rejected",
            &refusal_text(message),
        ),
        Ok(false) => coded_api_error(StatusCode::FORBIDDEN, "not_admin", &refusal_text(message)),
        Err(e) => internal_error(&format!("group authority lookup: {e}")),
    }
}

/// The refusal for a failed store: the client's error under the lock, or
/// ours.
async fn store_error(
    state: &Arc<AppState>,
    actor: &Actor,
    group: Uuid,
    error: anyhow::Error,
) -> Error {
    match error.downcast_ref::<buzz_db::DbError>() {
        Some(buzz_db::DbError::AccessDenied(reason)) => refusal(state, actor, group, reason).await,
        Some(taken @ buzz_db::DbError::ChannelNameTaken(_)) => coded_api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "rejected",
            &taken.to_string(),
        ),
        _ => internal_error(&format!("group write: {error}")),
    }
}

/// The group `group_id` names, or `group_not_found` for any other channel.
async fn load_group(
    state: &AppState,
    actor: &Actor,
    group_id: Uuid,
) -> Result<ChannelRecord, Error> {
    match state
        .db
        .get_channel_for_event_write(actor.community(), group_id)
        .await
    {
        Ok(channel) if crate::handlers::groups::is_group(&channel.channel_type) => Ok(channel),
        Ok(_) | Err(buzz_db::DbError::ChannelNotFound(_)) => Err(group_not_found()),
        Err(e) => Err(internal_error(&format!("group lookup: {e}"))),
    }
}

/// Groups as `{id, name, about, members: [{pubkey, role, display_name?,
/// handle?, picture?}]}`.
async fn groups_json(
    state: &AppState,
    community: CommunityId,
    groups: &[ChannelRecord],
) -> Result<Vec<Value>, Error> {
    let ids: Vec<Uuid> = groups.iter().map(|group| group.id).collect();
    let members = state
        .db
        .get_members_bulk(community, &ids)
        .await
        .map_err(|e| internal_error(&format!("group members: {e}")))?;
    let mut pubkeys: Vec<Vec<u8>> = members.iter().map(|m| m.pubkey.clone()).collect();
    pubkeys.sort();
    pubkeys.dedup();
    let profiles: HashMap<Vec<u8>, Value> = state
        .db
        .get_users_bulk(community, &pubkeys)
        .await
        .map_err(|e| internal_error(&format!("group member profiles: {e}")))?
        .into_iter()
        .map(|user| {
            let profile = profile_fields(user.display_name, user.nip05_handle, user.avatar_url);
            (user.pubkey, profile)
        })
        .collect();
    Ok(groups
        .iter()
        .map(|group| {
            let members: Vec<Value> = members
                .iter()
                .filter(|m| m.channel_id == group.id)
                .map(|m| {
                    let mut member = profiles
                        .get(&m.pubkey)
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));
                    member["pubkey"] = hex::encode(&m.pubkey).into();
                    member["role"] = m.role.clone().into();
                    member
                })
                .collect();
            serde_json::json!({
                "id": group.id.to_string(),
                "name": group.name,
                "about": group.description.clone().unwrap_or_default(),
                "members": members,
            })
        })
        .collect())
}

/// A person's `display_name`, `handle` and `picture`, leaving out the ones
/// they have not set.
fn profile_fields(
    display_name: Option<String>,
    handle: Option<String>,
    picture: Option<String>,
) -> Value {
    let mut fields = serde_json::Map::new();
    for (key, value) in [
        ("display_name", display_name),
        ("handle", handle),
        ("picture", picture),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            fields.insert(key.into(), value.into());
        }
    }
    Value::Object(fields)
}

async fn group_response(
    state: &AppState,
    actor: &Actor,
    group_id: Uuid,
) -> Result<Json<Value>, Error> {
    let group = load_group(state, actor, group_id).await?;
    let group = groups_json(state, actor.community(), std::slice::from_ref(&group))
        .await?
        .pop()
        .ok_or_else(group_not_found)?;
    Ok(Json(serde_json::json!({ "group": group })))
}

#[derive(Deserialize)]
pub struct ActorQuery {
    community_id: Option<Uuid>,
    actor_pubkey: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

/// `GET /operator/communities/groups`: the community's groups, with their
/// members. Anyone in the community can read them.
pub async fn list_groups(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<ActorQuery>,
) -> Result<Json<Value>, Error> {
    authorize(
        &state,
        &slot,
        &headers,
        "GET",
        GROUPS_PATH,
        raw_query.as_deref(),
        None,
    )
    .await?;
    let actor = resolve_actor(
        &state,
        &slot,
        query.community_id,
        query.actor_pubkey.as_deref(),
    )
    .await?;
    let groups = state
        .db
        .list_channels_of_type(actor.community(), ChannelType::Group)
        .await
        .map_err(|e| internal_error(&format!("list groups: {e}")))?;
    let groups = groups_json(&state, actor.community(), &groups).await?;
    Ok(Json(serde_json::json!({ "groups": groups })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    community_id: Uuid,
    actor_pubkey: String,
    name: String,
    #[serde(default)]
    about: Option<String>,
    #[serde(default)]
    members: Vec<String>,
}

/// `POST /operator/communities/groups`: create a group. The actor becomes
/// its owner.
pub async fn create_group(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize(
        &state,
        &slot,
        &headers,
        "POST",
        GROUPS_PATH,
        None,
        Some(&body),
    )
    .await?;
    let request: CreateRequest = parse_body(&body)?;
    let actor = resolve_actor(
        &state,
        &slot,
        Some(request.community_id),
        Some(&request.actor_pubkey),
    )
    .await?;
    check_may_write(&state, &actor, 9007).await?;

    let group_id = Uuid::new_v4();
    let mut tags = vec![
        vec!["h".to_owned(), group_id.to_string()],
        vec!["name".to_owned(), request.name],
        vec![
            "channel_type".to_owned(),
            ChannelType::Group.as_str().to_owned(),
        ],
        vec!["visibility".to_owned(), "open".to_owned()],
    ];
    if let Some(about) = request.about.filter(|about| !about.is_empty()) {
        tags.push(vec!["about".to_owned(), about]);
    }
    for member in request.members {
        let member = validate_pubkey_hex(&member)
            .ok_or_else(|| invalid("invalid members: expected 64-char hex pubkeys"))?;
        tags.push(vec!["p".to_owned(), member]);
    }
    let event = command(&state, 9007, &actor, tags)?;

    side_effects::validate_admin_event(&actor.tenant, 9007, &event, &state)
        .await
        .map_err(|e| {
            coded_api_error(StatusCode::UNPROCESSABLE_ENTITY, "rejected", &e.to_string())
        })?;
    let create = ingest::channel_create_request(&state, &event, Some(group_id))
        .map_err(|error| ingest_error(error, "rejected"))?;
    match ingest::create_channel_with_event(&actor.tenant, &state, &create, &event)
        .await
        .map_err(|error| ingest_error(error, "rejected"))?
    {
        buzz_db::channel::ChannelCreate::Created(_) => {}
        // A fresh UUID taken: nothing was written.
        buzz_db::channel::ChannelCreate::Exists { .. } => {
            return Err(internal_error("group id collision"));
        }
    }
    if let Err(e) = side_effects::handle_side_effects(&actor.tenant, 9007, &event, &state).await {
        // As in ingest: the group exists, but its announcements did not run.
        tracing::error!(group = %group_id, "group create side effects failed: {e}");
    }
    group_response(&state, &actor, group_id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    community_id: Uuid,
    actor_pubkey: String,
    group_id: Uuid,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    about: Option<String>,
}

/// `POST /operator/communities/groups/update`: rename a group or change its
/// description.
pub async fn update_group(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize(
        &state,
        &slot,
        &headers,
        "POST",
        UPDATE_PATH,
        None,
        Some(&body),
    )
    .await?;
    let request: UpdateRequest = parse_body(&body)?;
    let actor = resolve_actor(
        &state,
        &slot,
        Some(request.community_id),
        Some(&request.actor_pubkey),
    )
    .await?;
    let group = load_group(&state, &actor, request.group_id).await?;
    let mut tags = vec![vec!["h".to_owned(), group.id.to_string()]];
    if let Some(name) = request.name {
        tags.push(vec!["name".to_owned(), name]);
    }
    if let Some(about) = request.about {
        tags.push(vec!["about".to_owned(), about]);
    }
    if tags.len() == 1 {
        return Err(invalid("nothing to change: give name or about"));
    }
    check_may_write(&state, &actor, 9002).await?;
    let event = command(&state, 9002, &actor, tags)?;

    if let Err(e) = side_effects::validate_admin_event(&actor.tenant, 9002, &event, &state).await {
        return Err(refusal(&state, &actor, group.id, &e.to_string()).await);
    }
    if let Err(e) = side_effects::persist_edit_metadata(&actor.tenant, &event, &state).await {
        return Err(store_error(&state, &actor, group.id, e).await);
    }
    group_response(&state, &actor, group.id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberAdd {
    pubkey: String,
    #[serde(default)]
    role: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MembersRequest {
    community_id: Uuid,
    actor_pubkey: String,
    group_id: Uuid,
    #[serde(default)]
    add: Vec<MemberAdd>,
    #[serde(default)]
    remove: Vec<String>,
}

/// `POST /operator/communities/groups/members`: add people (one kind:9000)
/// and remove people (a kind:9001 each). Responds with what happened to
/// each person, as the kind:9000 report: `added`, `updated`,
/// `already_member`, `removed` and `rejected` (`[{reason, pubkeys}]`). When
/// nobody changed, the response is a `not_admin` or `rejected` error that
/// carries the same lists.
pub async fn update_members(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize(
        &state,
        &slot,
        &headers,
        "POST",
        MEMBERS_PATH,
        None,
        Some(&body),
    )
    .await?;
    let request: MembersRequest = parse_body(&body)?;
    let actor = resolve_actor(
        &state,
        &slot,
        Some(request.community_id),
        Some(&request.actor_pubkey),
    )
    .await?;
    if request.add.is_empty() && request.remove.is_empty() {
        return Err(invalid("nothing to change: give add or remove"));
    }
    if request.add.len() + request.remove.len() > MAX_MEMBER_CHANGES {
        return Err(invalid(&format!(
            "a request may add or remove at most {MAX_MEMBER_CHANGES} people"
        )));
    }
    let group = load_group(&state, &actor, request.group_id).await?;

    let mut add_tags = vec![vec!["h".to_owned(), group.id.to_string()]];
    for add in request.add {
        let pubkey = validate_pubkey_hex(&add.pubkey)
            .ok_or_else(|| invalid("invalid add: expected 64-char hex pubkeys"))?;
        add_tags.push(match add.role {
            Some(role) => {
                role.parse::<buzz_core::channel::MemberRole>()
                    .map_err(|_| invalid(&format!("invalid role: {role}")))?;
                vec!["p".to_owned(), pubkey, role]
            }
            None => vec!["p".to_owned(), pubkey],
        });
    }
    let removes = request
        .remove
        .iter()
        .map(|pubkey| {
            validate_pubkey_hex(pubkey)
                .ok_or_else(|| invalid("invalid remove: expected 64-char hex pubkeys"))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut report = PutUserReport::default();
    let mut removed = Vec::new();
    // The refusal for the whole request, when nobody changed: the first
    // refusal from the group's rules.
    let mut first_refusal: Option<String> = None;

    if add_tags.len() > 1 {
        check_may_write(&state, &actor, 9000).await?;
        let event = command(&state, 9000, &actor, add_tags)?;
        match side_effects::validate_put_user(&actor.tenant, &event, &state).await {
            Ok(plan) => {
                match side_effects::persist_put_user(&actor.tenant, &event, &state, plan, None)
                    .await
                {
                    Ok((_, _, _, done)) => report = done,
                    Err(e) => match e.downcast_ref::<buzz_db::DbError>() {
                        Some(buzz_db::DbError::AccessDenied(reason)) => {
                            first_refusal = Some(reason.clone());
                        }
                        _ => return Err(internal_error(&format!("group member add: {e}"))),
                    },
                }
            }
            Err(e) => match e.downcast::<PutUserRefused>() {
                Ok(refused) => {
                    first_refusal = Some(refused.to_string());
                    report = refused.report;
                }
                Err(e) => first_refusal = Some(e.to_string()),
            },
        }
    }

    if !removes.is_empty() {
        check_may_write(&state, &actor, 9001).await?;
    }
    for target in removes {
        let event = command(
            &state,
            9001,
            &actor,
            vec![
                vec!["h".to_owned(), group.id.to_string()],
                vec!["p".to_owned(), target.clone()],
            ],
        )?;
        let target_bytes = hex::decode(&target).unwrap_or_default();
        if let Err(e) =
            side_effects::validate_admin_event(&actor.tenant, 9001, &event, &state).await
        {
            let reason = e.to_string();
            first_refusal.get_or_insert_with(|| reason.clone());
            report.reject(&target_bytes, reason);
            continue;
        }
        match side_effects::persist_remove_user(&actor.tenant, &event, &state, None).await {
            Ok(_) => removed.push(target),
            Err(e) => match e.downcast_ref::<buzz_db::DbError>() {
                Some(buzz_db::DbError::MemberNotFound(_)) => {
                    report.reject(&target_bytes, "not_member".to_owned());
                }
                Some(buzz_db::DbError::AccessDenied(reason)) => {
                    first_refusal.get_or_insert_with(|| reason.clone());
                    report.reject(&target_bytes, reason.clone());
                }
                _ => return Err(internal_error(&format!("group member removal: {e}"))),
            },
        }
    }

    let mut body = report.json();
    if !removed.is_empty() {
        body["removed"] = removed.into();
    }
    if report.any_applied() || body.get("removed").is_some() {
        return Ok(Json(body));
    }
    let (status, Json(mut error)) = match &first_refusal {
        Some(message) => refusal(&state, &actor, group.id, message).await,
        // Only people who were not in the group were named.
        None => coded_api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "rejected",
            "nobody in this request was changed",
        ),
    };
    if let (Some(error), Value::Object(lists)) = (error.as_object_mut(), body) {
        error.extend(lists);
    }
    Err((status, Json(error)))
}

/// `GET /operator/communities/members`: people (not agents) in the
/// community for a people picker, best match for `q` first, at most
/// [`PEOPLE_LIMIT`]. Without `q`, the community's longest-standing members.
pub async fn search_people(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<ActorQuery>,
) -> Result<Json<Value>, Error> {
    authorize(
        &state,
        &slot,
        &headers,
        "GET",
        PEOPLE_PATH,
        raw_query.as_deref(),
        None,
    )
    .await?;
    let actor = resolve_actor(
        &state,
        &slot,
        query.community_id,
        query.actor_pubkey.as_deref(),
    )
    .await?;
    let community = actor.community();
    let members: std::collections::HashSet<Vec<u8>> = state
        .db
        .list_relay_members(community)
        .await
        .map_err(|e| internal_error(&format!("community members: {e}")))?
        .into_iter()
        .filter_map(|member| hex::decode(member.pubkey).ok())
        .collect();
    let q = query.q.as_deref().map(str::trim).unwrap_or_default();
    let candidates: Vec<(Vec<u8>, Value)> = if q.is_empty() {
        let pubkeys: Vec<Vec<u8>> = members.iter().cloned().collect();
        state
            .db
            .get_users_bulk(community, &pubkeys)
            .await
            .map_err(|e| internal_error(&format!("community member profiles: {e}")))?
            .into_iter()
            .map(|u| {
                (
                    u.pubkey,
                    profile_fields(u.display_name, u.nip05_handle, u.avatar_url),
                )
            })
            .collect()
    } else {
        state
            .db
            .search_users(community, q, 500)
            .await
            .map_err(|e| internal_error(&format!("community member search: {e}")))?
            .into_iter()
            .filter(|u| members.contains(&u.pubkey))
            .map(|u| {
                (
                    u.pubkey,
                    profile_fields(u.display_name, u.nip05_handle, u.avatar_url),
                )
            })
            .collect()
    };
    let pubkeys: Vec<Vec<u8>> = candidates
        .iter()
        .map(|(pubkey, _)| pubkey.clone())
        .collect();
    let agents = state
        .db
        .get_agent_channel_policies(community, &pubkeys)
        .await
        .map_err(|e| internal_error(&format!("community member agents: {e}")))?;
    let people: Vec<Value> = candidates
        .into_iter()
        .filter(|(pubkey, _)| agents.get(pubkey).is_none_or(|(_, owner)| owner.is_none()))
        .take(PEOPLE_LIMIT)
        .map(|(pubkey, mut person)| {
            person["pubkey"] = hex::encode(pubkey).into();
            person
        })
        .collect();
    Ok(Json(serde_json::json!({ "members": people })))
}
