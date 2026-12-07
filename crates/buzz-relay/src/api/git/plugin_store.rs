//! The community plugin store: one relay-owned Git repository per community.
//!
//! Every community has exactly one repository named [`PLUGIN_STORE_REPO_ID`].
//! The relay announces it with a kind:30617 signed by the relay key, so its
//! coordinate is `30617:<relay pubkey>:plugin-store` and only the relay can
//! replace or delete it. It has no `buzz-channel` binding: its permissions
//! come from community roles instead of a channel's.
//!
//! - **Read:** any unbanned community member in its own right (a NIP-43
//!   `relay_members` row), or anyone the transport admits on a relay that
//!   does not require membership. An agent admitted only through its owner
//!   needs its own row (see [`community_role`]).
//! - **Push:** the community owner pushes as `Owner`; every other reader
//!   pushes as `Member`. The announcement protects `refs/heads/main` (owner only, no
//!   force-push, no delete), and the hook also gives the branch the
//!   manifest's `HEAD` names owner-only protection, because the default
//!   branch is the approved content.
//! - **Default branch:** only the current community owner may change it.
//!   Authority comes from the live `relay_members` role; the `maintainers`
//!   tag mirrors it for clients.
//!
//! See `docs/git-on-object-storage.md` ("Community plugin store").

use std::sync::Arc;

use buzz_core::channel::MemberRole;
use buzz_core::git_perms::{parse_protection_tags, ProtectionRule};
use buzz_core::kind::KIND_GIT_REPO_ANNOUNCEMENT;
use buzz_core::{CommunityId, TenantContext};
use buzz_db::{EventQuery, Scope};
use nostr::{Event, EventBuilder, Kind, PublicKey, Tag};
use tracing::{info, warn};

use crate::state::AppState;

/// The `d` tag, and Git repository name, of every community's plugin store.
pub const PLUGIN_STORE_REPO_ID: &str = "plugin-store";

/// Display name in the announcement's `name` tag.
const PLUGIN_STORE_NAME: &str = "Plugin store";

/// The announcement's `description` tag.
const PLUGIN_STORE_DESCRIPTION: &str = "Plugins for this community. Members propose one by \
     pushing a branch and opening a pull request; the community owner approves it by moving \
     the default branch.";

/// The branch holding the store's approved content until its owner picks another.
const PLUGIN_STORE_DEFAULT_BRANCH: &str = "refs/heads/main";

/// The `HEAD` a push to `repo` publishes when `repo` is the plugin store:
/// the one it already had. `None` for any other repository.
///
/// Other repositories move `HEAD` to a branch that exists. Here the default
/// branch is the approved content, so it never follows a push: while only
/// members' submission branches exist it names a branch that is not there
/// yet, instead of publishing an unapproved plugin as approved. Only the
/// owner's default-branch setting changes it. `repo` is the name as
/// requested, with or without `.git`.
pub(crate) fn published_head(repo: &str, parent_head: &str) -> Option<String> {
    (repo.strip_suffix(".git").unwrap_or(repo) == PLUGIN_STORE_REPO_ID).then(|| {
        if parent_head.is_empty() {
            PLUGIN_STORE_DEFAULT_BRANCH.to_owned()
        } else {
            parent_head.to_owned()
        }
    })
}

/// The announcement's `buzz-protect` rule.
const PLUGIN_STORE_PROTECTION: [&str; 5] = [
    "buzz-protect",
    PLUGIN_STORE_DEFAULT_BRANCH,
    "push:owner",
    "no-force-push",
    "no-delete",
];

/// Rejection for a client kind:30617 that claims the reserved name.
pub const RESERVED_NAME_REJECTION: &str =
    "restricted: repository name 'plugin-store' is reserved for the community plugin store";

/// Communities the startup sweep reads per statement.
const SWEEP_PAGE: i64 = 200;

/// The first `d` tag's value: the rule storage keys the coordinate with
/// (`buzz_db::event::extract_d_tag`).
fn d_tag(event: &Event) -> Option<&str> {
    event.tags.iter().find_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == "d" => Some(value.as_str()),
        _ => None,
    })
}

/// Whether `event` is a plugin store announcement: a kind:30617 signed by
/// `relay` whose `d` tag is [`PLUGIN_STORE_REPO_ID`].
pub fn is_plugin_store(event: &Event, relay: &PublicKey) -> bool {
    event.kind == Kind::Custom(KIND_GIT_REPO_ANNOUNCEMENT as u16)
        && event.pubkey == *relay
        && d_tag(event) == Some(PLUGIN_STORE_REPO_ID)
}

/// Refuse a client kind:30617 that claims [`PLUGIN_STORE_REPO_ID`].
///
/// Ingest calls this for every kind:30617 before storage. The relay's own
/// announcement never passes through ingest, so every claimant here is a
/// client.
pub fn check_client_announcement(event: &Event) -> Result<(), &'static str> {
    if event.kind == Kind::Custom(KIND_GIT_REPO_ANNOUNCEMENT as u16)
        && d_tag(event) == Some(PLUGIN_STORE_REPO_ID)
    {
        return Err(RESERVED_NAME_REJECTION);
    }
    Ok(())
}

/// The announcement's tags for a community whose owners are `owners`. With no
/// owner there is no `maintainers` tag.
///
/// Never add an `actor` or `p` tag: on a relay-signed event the relay treats
/// that pubkey as the effective author (`effective_message_author`), which
/// would let it delete the store with a kind:5.
fn announcement_tags(owners: &[String]) -> Vec<Vec<String>> {
    let mut tags = vec![
        vec!["d".to_owned(), PLUGIN_STORE_REPO_ID.to_owned()],
        vec!["name".to_owned(), PLUGIN_STORE_NAME.to_owned()],
        vec![
            "description".to_owned(),
            PLUGIN_STORE_DESCRIPTION.to_owned(),
        ],
    ];
    if !owners.is_empty() {
        let mut maintainers = vec!["maintainers".to_owned()];
        maintainers.extend(owners.iter().cloned());
        tags.push(maintainers);
    }
    tags.push(PLUGIN_STORE_PROTECTION.map(str::to_owned).to_vec());
    tags
}

fn tag_values(event: &Event) -> Vec<Vec<String>> {
    event
        .tags
        .iter()
        .map(|tag| tag.as_slice().to_vec())
        .collect()
}

/// The git role a plugin store push gets from a `relay_members` role.
fn role_for_community_role(role: &str) -> MemberRole {
    if role == "owner" {
        MemberRole::Owner
    } else {
        MemberRole::Member
    }
}

/// The role `pubkey_hex` holds in the plugin store, or `None` when it is not
/// a member: the store's read and push authority.
///
/// A `relay_members` row decides: `owner` is `Owner`, any other role is
/// `Member`. Without a row, the caller is a `Member` only on a relay that
/// does not require membership (`open_relay`), where the transport admits
/// everyone. An agent that the transport admitted through its NIP-OA owner
/// needs a row of its own: an agent reaches a repository through its own
/// membership, never its owner's (VISION_GOVERNANCE.md).
pub(crate) async fn community_role(
    db: &buzz_db::Db,
    open_relay: bool,
    community: CommunityId,
    pubkey_hex: &str,
) -> buzz_db::Result<Option<MemberRole>> {
    if let Some(member) = db
        .get_relay_member(Scope::Home(community), pubkey_hex)
        .await?
    {
        return Ok(Some(role_for_community_role(&member.role)));
    }
    Ok(open_relay.then_some(MemberRole::Member))
}

/// The role `pusher_hex` pushes to the plugin store with; see
/// [`community_role`].
pub(crate) async fn push_role(
    state: &AppState,
    community: CommunityId,
    pusher_hex: &str,
) -> buzz_db::Result<Option<MemberRole>> {
    community_role(
        &state.db,
        !state.config.require_relay_membership,
        community,
        pusher_hex,
    )
    .await
}

/// Whether `caller` currently holds the community `owner` role.
pub(crate) async fn is_community_owner(
    state: &AppState,
    community: CommunityId,
    caller: &PublicKey,
) -> buzz_db::Result<bool> {
    Ok(state
        .db
        .get_relay_member(Scope::Home(community), &caller.to_hex())
        .await?
        .is_some_and(|member| member.role == "owner"))
}

/// An owner-only rule for the branch the plugin store's published `HEAD`
/// names, or `None` before the store has published state.
///
/// The default branch is the approved content, so a member may not move it
/// even when the owner approved a branch other than `refs/heads/main`.
pub(crate) async fn default_branch_rule(
    state: &AppState,
    community: CommunityId,
) -> anyhow::Result<Option<ProtectionRule>> {
    let host = state
        .db
        .lookup_community_host(Scope::Fleet, community)
        .await?
        .ok_or_else(|| anyhow::anyhow!("community has no host"))?;
    let tenant = TenantContext::resolved(community, host);
    let relay_hex = state.relay_keypair.public_key().to_hex();
    let Some((_, _, manifest)) =
        super::hydrate::load_pointer(&state.git_store, &tenant, &relay_hex, PLUGIN_STORE_REPO_ID)
            .await?
    else {
        return Ok(None);
    };
    owner_only_rule(manifest.head).map(Some)
}

/// `ref_name` with the protection [`PLUGIN_STORE_PROTECTION`] gives main.
fn owner_only_rule(ref_name: String) -> anyhow::Result<ProtectionRule> {
    let mut tag = PLUGIN_STORE_PROTECTION.map(str::to_owned).to_vec();
    tag[1] = ref_name;
    let parsed = parse_protection_tags(&[tag]).map_err(|e| anyhow::anyhow!("{e}"))?;
    match <[ProtectionRule; 1]>::try_from(parsed.rules) {
        Ok([rule]) => Ok(rule),
        Err(_) => Err(anyhow::anyhow!("default branch is not a protectable ref")),
    }
}

/// What [`ensure_plugin_store`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnsureOutcome {
    /// A new announcement was signed and stored.
    Published,
    /// The live announcement and its name reservation were already current.
    Unchanged,
    /// Another key holds the name in this community; nothing was written.
    NameTaken,
}

/// Make the community's plugin store exist with current `maintainers`.
///
/// Idempotent. A current store costs three indexed reads and no writes.
/// Otherwise it reserves the name and seeds the empty manifest pointer through
/// the same handler a client kind:30617 uses, then stores a newly signed
/// announcement. Reserving first means a name a member already holds is
/// never shadowed by a relay announcement; that case is logged and skipped.
pub async fn ensure_plugin_store(
    state: &Arc<AppState>,
    tenant: &TenantContext,
) -> anyhow::Result<EnsureOutcome> {
    let community = tenant.community();
    let relay = state.relay_keypair.public_key();
    let relay_hex = relay.to_hex();

    let holder = state
        .db
        .repo_name_owner(Scope::Home(community), PLUGIN_STORE_REPO_ID)
        .await?;
    if holder.as_ref().is_some_and(|holder| *holder != relay_hex) {
        warn!(
            community = %community,
            "plugin store skipped: the repository name 'plugin-store' is reserved by another key"
        );
        return Ok(EnsureOutcome::NameTaken);
    }

    let owners = state.db.community_owners(Scope::Home(community)).await?;
    let desired = announcement_tags(&owners);
    let query = EventQuery {
        kinds: Some(vec![KIND_GIT_REPO_ANNOUNCEMENT as i32]),
        pubkey: Some(relay.to_bytes().to_vec()),
        d_tag: Some(PLUGIN_STORE_REPO_ID.to_owned()),
        global_only: true,
        limit: Some(1),
        ..EventQuery::for_community(community)
    };
    let head = state
        .db
        .query_events(query.scope(), &query)
        .await?
        .pop()
        .map(|stored| stored.event);
    let current = head
        .as_ref()
        .filter(|event| tag_values(event) == desired)
        .cloned();
    if current.is_some() && holder.is_some() {
        return Ok(EnsureOutcome::Unchanged);
    }

    let event = match current {
        Some(event) => event,
        None => {
            // One second past the live event, so the replacement never loses
            // a same-second tiebreak (NIP-33: lower event id wins).
            let now = nostr::Timestamp::now().as_secs();
            let created_at = head
                .as_ref()
                .map_or(now, |event| now.max(event.created_at.as_secs() + 1));
            let tags = desired
                .into_iter()
                .map(Tag::parse)
                .collect::<Result<Vec<_>, _>>()?;
            EventBuilder::new(Kind::Custom(KIND_GIT_REPO_ANNOUNCEMENT as u16), "")
                .tags(tags)
                .custom_created_at(nostr::Timestamp::from(created_at))
                .sign_with_keys(&state.relay_keypair)?
        }
    };

    crate::handlers::side_effects::handle_git_repo_announcement_inner(
        tenant,
        &event,
        state,
        &Default::default(),
    )
    .await?;

    if head.as_ref().is_some_and(|head| head.id == event.id) {
        // Only the reservation was missing; it is restored.
        return Ok(EnsureOutcome::Unchanged);
    }
    let (stored, inserted) = state
        .db
        .replace_parameterized_event(Scope::Home(community), &event, PLUGIN_STORE_REPO_ID)
        .await?;
    if inserted {
        crate::handlers::event::dispatch_persistent_event(
            tenant,
            state,
            &stored,
            KIND_GIT_REPO_ANNOUNCEMENT,
            &relay_hex,
            None,
        )
        .await;
        info!(community = %community, owners = owners.len(), "plugin store announcement published");
    }
    Ok(EnsureOutcome::Published)
}

/// [`ensure_plugin_store`] for a caller that must not fail on it: startup,
/// or a provisioning or ownership-transfer write that already committed. A
/// failure is logged and counted under `path`. The missing or stale store is
/// itself the retry record: the next relay start finds it, through
/// [`reconcile_plugin_stores`] on a multi-community relay and the startup
/// ensure on a single-community one.
pub async fn ensure_plugin_store_logged(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    path: &'static str,
) {
    if let Err(error) = ensure_plugin_store(state, tenant).await {
        metrics::counter!("buzz_plugin_store_ensure_failures_total", "path" => path).increment(1);
        warn!(
            community = %tenant.community(),
            path,
            %error,
            "plugin store ensure failed; the next relay start retries it"
        );
    }
}

/// Ensure the plugin store of every active community whose store is missing
/// or names stale maintainers. Communities whose name a member holds are not
/// listed. The scan reads [`SWEEP_PAGE`] communities per statement and moves
/// past a community whose repair fails, so it ends after one pass.
pub async fn reconcile_plugin_stores(
    state: &Arc<AppState>,
) -> anyhow::Result<crate::handlers::side_effects::ReconcileSummary> {
    reconcile_plugin_stores_paged(state, SWEEP_PAGE).await
}

/// [`reconcile_plugin_stores`], reading `page_size` communities per statement.
pub(crate) async fn reconcile_plugin_stores_paged(
    state: &Arc<AppState>,
    page_size: i64,
) -> anyhow::Result<crate::handlers::side_effects::ReconcileSummary> {
    let relay = state.relay_keypair.public_key().to_bytes();
    let mut summary = crate::handlers::side_effects::ReconcileSummary::default();
    let mut cursor = None;
    loop {
        let page = state
            .db
            .list_communities_needing_relay_repo(
                Scope::Fleet,
                PLUGIN_STORE_REPO_ID,
                &relay,
                cursor,
                page_size,
            )
            .await?;
        for row in &page {
            let tenant = TenantContext::resolved(row.community_id, row.host.clone());
            match ensure_plugin_store(state, &tenant).await {
                Ok(EnsureOutcome::Published | EnsureOutcome::Unchanged) => summary.repaired += 1,
                Ok(EnsureOutcome::NameTaken) => {}
                Err(error) => {
                    summary.failed += 1;
                    warn!(community = %row.community_id, %error, "plugin store repair failed");
                }
            }
        }
        match page.last() {
            Some(last) if page.len() as i64 == page_size => cursor = Some(last.community_id),
            _ => break,
        }
    }
    metrics::counter!("buzz_plugin_store_repaired_total").increment(summary.repaired as u64);
    if summary.failed > 0 {
        metrics::counter!("buzz_plugin_store_repair_failures_total")
            .increment(summary.failed as u64);
    }
    Ok(summary)
}

#[cfg(test)]
#[path = "plugin_store_tests.rs"]
mod tests;
