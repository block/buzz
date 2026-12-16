//! `buzz members` and `buzz requests`: a channel with a membership authority
//! (NIP-MA, `docs/nips/NIP-MA.md`).
//!
//! In such a channel one key, the authority, signs the member list
//! (kind:39002). `members publish` signs that list, hands the channel to
//! another key or back to the relay, or, signed by an owner of a channel
//! without an authority, gives it one (`--upgrade`). Joins, adds, removals and
//! leaves are stored as requests; `requests list` shows the pending ones and
//! `requests decide` publishes the authority's answer (kind:9023).
//!
//! The CLI has no switch of its own: a relay without the feature refuses these
//! events, and `channels create --membership-authority` checks the relay's
//! NIP-11 first.

use std::collections::{BTreeMap, BTreeSet};

use buzz_core::kind::{KIND_NIP29_GROUP_MEMBERS, KIND_NIP29_GROUP_METADATA};
use buzz_core::membership_authority::decision::{
    request_shape, request_targets, REQUEST_KINDS, REQUEST_MARKER,
};
use buzz_core::membership_authority::{
    ListedAuthority, COMMUNITY_TAG, MAX_FUTURE_SKEW_SECS, MEMBERSHIP_AUTHORITY_TAG, NIP11_EXTENSION,
};
use buzz_sdk::{ChannelKind, MemberRole, NextAuthority, RequestVerdict};
use serde_json::Value;
use uuid::Uuid;

use crate::client::{normalize_write_response, BuzzClient};
use crate::error::CliError;
use crate::validate::{parse_event_id, parse_uuid, sdk_err, validate_hex64};

/// Most kind:39002 events `members publish` reads to find the channel's
/// newest list. An open channel serves every list it keeps (the current one,
/// handoff and upgrade lists), which is a handful.
const MAX_LISTS_READ: u32 = 100;

/// Default and largest `requests list --limit`: pending rows returned, and also
/// the size of one page read.
const MAX_REQUESTS_READ: u32 = 500;

/// Most pages `requests list` reads for one listing (10,000 events at 500 a
/// page). Settled requests, the authority's own included, count against a page
/// before they are filtered out, so the listing pages back past them.
const MAX_REQUEST_PAGES: usize = 20;

/// What the channel's relay-signed kind:39000 says about it. Discovery only:
/// the relay signs it, so it is what the relay will check a list against, not
/// proof of who the authority is.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ChannelFacts {
    /// The first `t` tag.
    pub(crate) channel_type: Option<String>,
    /// The `P` tag: the channel's creator.
    pub(crate) creator: Option<String>,
    /// The `community` tag. A relay that supports NIP-MA puts it on every
    /// channel's kind:39000; an older relay only on a channel with an
    /// authority.
    pub(crate) community: Option<String>,
    /// The `membership_authority` tag.
    pub(crate) authority: Option<String>,
    /// Whether the channel is private (the `["private"]` tag).
    pub(crate) private: bool,
    /// The event's signer: for a kind:39000, the relay's key.
    pub(crate) signer: Option<String>,
}

impl ChannelFacts {
    /// Read a kind:39000 (or a kind:39002, which carries the same `t`, `P`
    /// and `community`).
    pub(crate) fn from_event(event: &Value) -> Self {
        let mut facts = Self {
            signer: event
                .get("pubkey")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ..Self::default()
        };
        for tag in tags_of(event) {
            let value = tag.get(1).and_then(Value::as_str).map(str::to_owned);
            match tag.first().and_then(Value::as_str) {
                Some("t") if facts.channel_type.is_none() => facts.channel_type = value,
                Some("P") => facts.creator = value,
                Some(COMMUNITY_TAG) => facts.community = community_value(tag),
                Some(MEMBERSHIP_AUTHORITY_TAG) => facts.authority = value,
                Some("private") => facts.private = true,
                _ => {}
            }
        }
        facts
    }
}

/// The value of a `community` tag in NIP-GG's format: exactly
/// `["community", <UUID>]`, the UUID lowercase and hyphenated. Any other
/// shape counts as no tag.
pub(crate) fn community_value(tag: &[Value]) -> Option<String> {
    let [_, value] = tag else { return None };
    let value = value.as_str()?;
    let uuid = value.parse::<Uuid>().ok()?;
    (uuid.hyphenated().to_string() == value).then(|| value.to_owned())
}

fn tags_of(event: &Value) -> impl Iterator<Item = &Vec<Value>> {
    event
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
}

fn events_of(raw: &str) -> Result<Vec<Value>, CliError> {
    serde_json::from_str(raw)
        .map_err(|e| CliError::Other(format!("failed to parse query response: {e}")))
}

/// Print a write's normalized `{event_id, accepted, message}`, or fail with it
/// when the relay answered `accepted: false`. A `pending:` answer is accepted,
/// and the message says the event was stored, not applied.
fn finish_write(resp: &str) -> Result<(), CliError> {
    let refused = serde_json::from_str::<Value>(resp)
        .ok()
        .and_then(|v| v.get("accepted").and_then(Value::as_bool))
        == Some(false);
    let resp = normalize_write_response(resp);
    if refused {
        return Err(CliError::Relay {
            status: 400,
            body: resp,
        });
    }
    println!("{resp}");
    Ok(())
}

/// The channel's kind:39000, when this identity may read it. In a private
/// channel with a membership authority its authority and creator may, members
/// or not. Read from the writer, so a channel created a moment ago is there.
async fn read_metadata(
    client: &BuzzClient,
    channel: Uuid,
) -> Result<Option<ChannelFacts>, CliError> {
    let raw = client
        .query(&serde_json::json!({
            "kinds": [KIND_NIP29_GROUP_METADATA],
            "#d": [channel.to_string()],
            "limit": 1,
            "consistency": "strong"
        }))
        .await?;
    Ok(events_of(&raw)?.first().map(ChannelFacts::from_event))
}

// ── channels create --membership-authority ─────────────────────────────────

/// Refuse to create an authority channel on a relay that does not advertise
/// NIP-MA: it would ignore the tag and create an ordinary channel.
pub(crate) async fn require_support(client: &BuzzClient) -> Result<(), CliError> {
    if super::channels::relay_supports(client, NIP11_EXTENSION).await? {
        Ok(())
    } else {
        Err(CliError::Other(format!(
            "this relay does not support membership authorities (missing \"{NIP11_EXTENSION}\" in supported_extensions); it would ignore --membership-authority and create an ordinary channel"
        )))
    }
}

/// After a create was accepted: the channel's kind:39000 must name
/// `authority`, or the channel isn't protected (NIP-MA, "Support"). The
/// creator may read it, open or private, member or not.
pub(crate) async fn confirm_created(
    client: &BuzzClient,
    channel: Uuid,
    authority: &str,
) -> Result<(), CliError> {
    // The create has been accepted, so a failed read must not look like a
    // failed create: a retry makes another channel. Report it as a final
    // answer that names the accepted channel.
    let read = read_metadata(client, channel).await.map_err(|error| {
        CliError::Other(format!(
            "channel {channel} was created (the relay accepted the create), but reading its kind:39000 failed: {error}; do not repeat the create, which would make a second channel. Check that channel {channel}'s kind:39000 names membership authority {authority} before using it, and treat it as not protected until then"
        ))
    })?;
    match read {
        Some(facts) if facts.authority.as_deref() == Some(authority) => Ok(()),
        Some(facts) => Err(CliError::Other(format!(
            "channel {channel} was created, but its kind:39000 names membership authority {:?}, not {authority}; the channel is not protected",
            facts.authority
        ))),
        None => Err(CliError::Other(format!(
            "channel {channel} was created, but its kind:39000 can't be read, so nothing confirms it has membership authority {authority}; treat the channel as not protected"
        ))),
    }
}

// ── members publish ────────────────────────────────────────────────────────

/// The `members publish` flags, after clap.
pub struct PublishArgs {
    pub channel: String,
    pub owner: Vec<String>,
    pub admin: Vec<String>,
    pub member: Vec<String>,
    pub guest: Vec<String>,
    pub bot: Vec<String>,
    pub writer: Vec<String>,
    pub from_current: bool,
    pub remove: Vec<String>,
    pub valid_until: String,
    pub hand_off: Option<String>,
    pub upgrade: Option<String>,
    pub community: Option<String>,
    pub channel_type: Option<String>,
    pub creator: Option<String>,
}

/// A lowercase 64-char hex key, or a usage error naming `flag`.
fn key_arg(flag: &str, value: &str) -> Result<String, CliError> {
    validate_hex64(value).map_err(|_| {
        CliError::Usage(format!(
            "{flag} must be a 64-character hex pubkey (got: {value})"
        ))
    })?;
    Ok(value.to_ascii_lowercase())
}

/// `--hand-off`: a key or `none`.
pub(crate) fn parse_hand_off(value: &str) -> Result<NextAuthority, CliError> {
    if value == "none" {
        Ok(NextAuthority::Relay)
    } else {
        Ok(NextAuthority::Key(key_arg("--hand-off", value)?))
    }
}

fn created_at_of(event: &Value) -> u64 {
    event.get("created_at").and_then(Value::as_u64).unwrap_or(0)
}

/// The newest list in `lists` by NIP-01 ordering: later `created_at`, then
/// the lower id.
pub(crate) fn newest_list(lists: &[Value]) -> Option<&Value> {
    lists.iter().max_by(|a, b| {
        let id = |e: &Value| e.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        created_at_of(a)
            .cmp(&created_at_of(b))
            .then_with(|| id(b).cmp(&id(a)))
    })
}

/// Whether `list`, the channel's current list, leaves `me` the channel's
/// authority: the authority in force once it is, read as the relay reads it
/// ([`ListedAuthority`]) is `me`. That is the tag's key when the list has one,
/// else its signer. So a routine list `me` signed without the tag, a handoff or
/// upgrade list another key signed that names `me`, or one that names `me`
/// itself all are; `me`'s own handoff to another key (it names that key), a
/// list that names `none`, and a routine list another key signed are not.
pub(crate) fn is_current_list_of(list: &Value, me: &str) -> bool {
    let facts = ChannelFacts::from_event(list);
    facts.signer.as_deref().is_some_and(|signer| {
        ListedAuthority::from_tag(facts.authority.as_deref())
            .authority_after(signer)
            .is_some_and(|authority| authority.eq_ignore_ascii_case(me))
    })
}

/// The members a list names. Relay-signed and authority-signed lists both use
/// `["p", <key>, "", <role>]`.
pub(crate) fn list_members(list: &Value) -> BTreeMap<String, MemberRole> {
    let mut members = BTreeMap::new();
    for tag in tags_of(list) {
        if tag.first().and_then(Value::as_str) != Some("p") {
            continue;
        }
        let (Some(key), Some(role)) = (
            tag.get(1).and_then(Value::as_str),
            tag.get(3)
                .and_then(Value::as_str)
                .and_then(|role| role.parse::<MemberRole>().ok()),
        ) else {
            continue;
        };
        members.insert(key.to_ascii_lowercase(), role);
    }
    members
}

/// The one value several sources give for `what`, or none; refused when two
/// of them disagree, since the relay would refuse the list.
pub(crate) fn agree(
    what: &str,
    sources: &[(&str, Option<String>)],
) -> Result<Option<String>, CliError> {
    let mut found: Option<(&str, &String)> = None;
    for (source, value) in sources {
        let Some(value) = value else { continue };
        match found {
            Some((first, seen)) if seen != value => {
                return Err(CliError::Usage(format!(
                    "the channel's {what} is {seen} by {first} but {value} by {source}"
                )))
            }
            Some(_) => {}
            None => found = Some((source, value)),
        }
    }
    Ok(found.map(|(_, value)| value.clone()))
}

/// The list to publish: `base` (the current list, with `--from-current`),
/// minus `remove`, then every key in a role flag at that role. A key named in
/// two role flags, or both removed and given a role, is refused.
pub(crate) fn merge_members(
    base: BTreeMap<String, MemberRole>,
    remove: &[String],
    roles: &[(MemberRole, &[String])],
) -> Result<BTreeMap<String, MemberRole>, CliError> {
    let mut members = base;
    let mut removed = BTreeSet::new();
    for key in remove {
        let key = key_arg("--remove", key)?;
        members.remove(&key);
        removed.insert(key);
    }
    let mut named = BTreeSet::new();
    for (role, keys) in roles {
        let flag = format!("--{}", role.as_str());
        for key in keys.iter() {
            let key = key_arg(&flag, key)?;
            if removed.contains(&key) {
                return Err(CliError::Usage(format!(
                    "{key} is both removed and given a role"
                )));
            }
            if !named.insert(key.clone()) {
                return Err(CliError::Usage(format!(
                    "{key} is given more than one role"
                )));
            }
            members.insert(key, *role);
        }
    }
    if members.is_empty() {
        return Err(CliError::Usage(
            "a member list needs at least one member: pass --owner (and others), or --from-current"
                .into(),
        ));
    }
    if !members.values().any(|role| *role == MemberRole::Owner) {
        return Err(CliError::Usage(
            "a member list must name at least one owner (--owner)".into(),
        ));
    }
    Ok(members)
}

/// The `created_at` for a new list: now, or one second after the newest list
/// the channel has, so that two lists published in the same second still
/// order. The relay refuses a list more than ten minutes ahead of its clock.
pub(crate) fn list_created_at(now: u64, newest: Option<u64>) -> Result<u64, CliError> {
    let at = newest.map_or(now, |newest| now.max(newest.saturating_add(1)));
    if at > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return Err(CliError::Other(format!(
            "the channel's newest member list is dated {}, more than ten minutes ahead of this clock ({now}); check the clock",
            at - 1
        )));
    }
    Ok(at)
}

/// Longest an upgrade waits for the clock to reach the `created_at` it needs.
const MAX_UPGRADE_WAIT_SECS: u64 = 3;

/// How long an upgrade dated `created_at` waits so that it isn't dated ahead
/// of the clock, or `None` to send it now. Readers take requests older than
/// the most recent upgrade list as applied before it (NIP-MA, "Upgrade"), so
/// an upgrade dated ahead would hide requests sent just after it. A gap
/// longer than [`MAX_UPGRADE_WAIT_SECS`] (a newest list from a fast clock) is
/// not waited out.
pub(crate) fn upgrade_wait(created_at: u64, now: u64) -> Option<u64> {
    let gap = created_at.checked_sub(now).filter(|gap| *gap > 0)?;
    (gap <= MAX_UPGRADE_WAIT_SECS).then_some(gap)
}

/// The channel type a list's `t` tag carries.
fn channel_kind(value: Option<&str>) -> Result<ChannelKind, CliError> {
    match value {
        Some("stream") => Ok(ChannelKind::Stream),
        Some("forum") => Ok(ChannelKind::Forum),
        Some("group") => Ok(ChannelKind::Group),
        other => Err(CliError::Usage(format!(
            "only a stream, forum or group can have a membership authority (channel type: {other:?})"
        ))),
    }
}

/// The community the list carries when the kind:39000 has no `community`
/// tag, which only an older relay leaves off an ordinary channel's: the
/// community the relay's NIP-11 names.
async fn relay_community(client: &BuzzClient) -> Result<String, CliError> {
    let raw = client.get_public("/info").await?;
    let info: Value = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("invalid NIP-11 response: {e}")))?;
    info_community(&info)
        .map(|community| community.to_string())
        .ok_or_else(|| {
            CliError::Usage("the relay names no community; pass --community <uuid>".into())
        })
}

/// The community UUID a relay's NIP-11 document names, from the descriptors
/// that carry one.
pub(crate) fn info_community(info: &Value) -> Option<Uuid> {
    [
        "read_state_snapshot",
        "membership_snapshot",
        "membership_public",
    ]
    .iter()
    .find_map(|name| {
        info.get(name)?
            .get("community_id")?
            .as_str()?
            .parse::<Uuid>()
            .ok()
    })
}

pub async fn cmd_publish(client: &BuzzClient, args: PublishArgs) -> Result<(), CliError> {
    let channel = parse_uuid(&args.channel)?;
    let now = super::users::now_secs();
    let valid_until = super::users::parse_future_time("--valid-until", &args.valid_until, now)?;
    let hand_off = args.hand_off.as_deref().map(parse_hand_off).transpose()?;
    let upgrade = args
        .upgrade
        .as_deref()
        .map(|key| key_arg("--upgrade", key))
        .transpose()?;
    let me = client.public_key().to_hex();

    let creator_flag = args
        .creator
        .as_deref()
        .map(|key| key_arg("--creator", key))
        .transpose()?;
    let community_flag = args
        .community
        .as_deref()
        .map(|value| parse_uuid(value).map(|uuid| uuid.to_string()))
        .transpose()?;
    let overrides_all =
        args.channel_type.is_some() && creator_flag.is_some() && community_flag.is_some();

    // The authority always reads it, and an owner is a member. A creator
    // that is its own authority does too; the creator alone reads a private
    // channel's only until the authority's first list, and then falls back
    // to that list.
    let metadata = read_metadata(client, channel).await?;
    if metadata.is_none() && upgrade.is_some() {
        return Err(CliError::NotFound(format!("channel {channel} not found")));
    }
    if let Some(metadata) = &metadata {
        match (&upgrade, metadata.authority.as_deref()) {
            (Some(_), Some(current)) => {
                return Err(CliError::Usage(format!(
                    "channel {channel} already has membership authority {current}; only a channel without one can be upgraded"
                )))
            }
            (None, None) => {
                return Err(CliError::Usage(format!(
                    "channel {channel} has no membership authority; an owner gives it one with --upgrade <key>"
                )))
            }
            (None, Some(current)) if current != me => {
                return Err(CliError::Usage(format!(
                    "channel {channel}'s membership authority is {current}, not this identity ({me})"
                )))
            }
            _ => {}
        }
    }

    // The lists the new one is built from and dated after: read from the
    // writer, since a replica that lags a list this identity just published
    // would hand back an older roster, which the new list would then restore
    // with a newer date over the change.
    let raw = client
        .query(&serde_json::json!({
            "kinds": [KIND_NIP29_GROUP_MEMBERS],
            "#d": [channel.to_string()],
            "limit": MAX_LISTS_READ,
            "consistency": "strong"
        }))
        .await?;
    let lists = events_of(&raw)?;
    let newest = newest_list(&lists);
    if metadata.is_none() && newest.is_none() && !overrides_all {
        return Err(CliError::NotFound(format!(
            "channel {channel} not found: this identity reads neither its kind:39000 nor a member list (give --type, --creator and --community to publish without them)"
        )));
    }
    // What the relay checks the list against is its kind:39000, which the
    // channel's lists repeat. The flags override them, but one that disagrees
    // would only get the list refused.
    let metadata = metadata.unwrap_or_default();
    let from_list = newest.map(ChannelFacts::from_event).unwrap_or_default();
    let missing = |what: &str, flag: &str| {
        CliError::Other(format!(
            "channel {channel}'s kind:39000 and member list have no {what}; pass {flag}"
        ))
    };
    let channel_type = agree(
        "type",
        &[
            ("--type", args.channel_type.clone()),
            ("its kind:39000", metadata.channel_type.clone()),
            ("its newest list", from_list.channel_type.clone()),
        ],
    )?
    .ok_or_else(|| missing("type", "--type"))?;
    let channel_type = channel_kind(Some(&channel_type))?;
    let creator = agree(
        "creator",
        &[
            ("--creator", creator_flag),
            ("its kind:39000", metadata.creator.clone()),
            ("its newest list", from_list.creator.clone()),
        ],
    )?
    .ok_or_else(|| missing("P tag", "--creator"))?;
    let community = match agree(
        "community",
        &[
            ("--community", community_flag),
            ("its kind:39000", metadata.community.clone()),
            ("its newest list", from_list.community.clone()),
        ],
    )? {
        Some(community) => community,
        None => relay_community(client).await?,
    };
    let community = parse_uuid(&community)?;

    let base = match (newest, args.from_current) {
        // The channel's current list (the one list the relay serves a read
        // that names no author) is this identity's to build on when it leaves
        // this identity the authority: the tag's key, else the signer
        // ([`is_current_list_of`]). A list this identity signed, a handoff or
        // upgrade list another key signed that names it, both are. This
        // identity's own handoff to another key names that key, so it is not
        // the roster of an authority that is no longer this identity's, and
        // building on it could sign a removed person back in.
        //
        // An upgrade is no authority's own list to renew: its base is the
        // channel's current kind:39002, the one list the relay serves for a
        // channel to a read that names no author, read above from the writer,
        // whoever signed it (the relay's own, for a channel with no authority).
        // Nothing about the channel's history or its authority is guessed.
        (Some(list), true) if upgrade.is_some() => list_members(list),
        (Some(list), true) if !is_current_list_of(list, &me) => {
            let facts = ChannelFacts::from_event(list);
            let leaves = match ListedAuthority::from_tag(facts.authority.as_deref())
                .authority_after(facts.signer.as_deref().unwrap_or_default())
            {
                Some(key) => key,
                None => "no key (the relay)".to_owned(),
            };
            return Err(CliError::Usage(format!(
                "the current list of channel {channel} was signed by {} and leaves {leaves} as the authority, not this identity ({me}), so it is not a roster this identity may build on. Name the members without --from-current",
                facts.signer.as_deref().unwrap_or("another key"),
            )));
        }
        (Some(list), true) => list_members(list),
        (None, true) if upgrade.is_some() => {
            return Err(CliError::NotFound(format!(
                "channel {channel} has no current member list for the upgrade to be built from"
            )))
        }
        (None, true) => {
            return Err(CliError::Usage(format!(
                "channel {channel} has no member list to start from; name the members without --from-current"
            )))
        }
        (_, false) => BTreeMap::new(),
    };
    let members = merge_members(
        base,
        &args.remove,
        &[
            (MemberRole::Owner, &args.owner),
            (MemberRole::Admin, &args.admin),
            (MemberRole::Member, &args.member),
            (MemberRole::Guest, &args.guest),
            (MemberRole::Bot, &args.bot),
            (MemberRole::Writer, &args.writer),
        ],
    )?;
    let mut created_at = list_created_at(now, newest.map(created_at_of))?;
    if upgrade.is_some() {
        if let Some(wait) = upgrade_wait(created_at, now) {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            created_at = created_at.max(super::users::now_secs());
        }
    }

    let pairs: Vec<(&str, MemberRole)> = members
        .iter()
        .map(|(key, role)| (key.as_str(), *role))
        .collect();
    let list = buzz_sdk::MemberList {
        channel_id: channel,
        community,
        channel_type,
        creator: &creator,
        valid_until: Some(valid_until),
        members: &pairs,
    };
    let builder = match &upgrade {
        Some(authority) => buzz_sdk::build_upgrade_list(&list, authority),
        None => buzz_sdk::build_member_list(&list, &me, hand_off.as_ref()),
    }
    .map_err(sdk_err)?
    .custom_created_at(nostr::Timestamp::from(created_at));
    let event = client.sign_event(builder).await?;
    let resp = client.submit_event(event).await?;
    finish_write(&resp)
}

// ── requests ───────────────────────────────────────────────────────────────

/// One pending request as `requests list` prints it.
#[derive(Debug, serde::Serialize, PartialEq, Eq)]
pub(crate) struct PendingRequest {
    request_id: String,
    kind: u64,
    /// `add` (9000), `remove` (9001), `join` (9021) or `leave` (9022).
    action: &'static str,
    /// The requester.
    pubkey: String,
    /// The people a decision must give a verdict, in request order.
    targets: Vec<String>,
    /// The role a kind:9000 asks for as a whole (its `role` tag). The role a
    /// person gets is whatever the authority's list says.
    role: Option<String>,
    /// The role asked for each person of a kind:9000, as the relay reads it: a
    /// `p` tag's third element first, else the event's `role` tag. A person
    /// with neither is left out.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    target_roles: BTreeMap<String, String>,
    content: String,
    created_at: u64,
    /// Whether the relay itself reports this request as pending: true for a
    /// request someone else made when this identity is the channel's current
    /// authority, which the relay answers with the requests still pending, so
    /// what no decision settles is pending. False is a best effort: this
    /// identity is not the authority and reads the requests as events, or it
    /// made the request itself, which the relay serves it whether or not the
    /// request was already applied (an add made before an upgrade to itself,
    /// say) and nothing in the answer says which.
    pending_confirmed: bool,
}

fn action_of(kind: u64) -> &'static str {
    match kind {
        9000 => "add",
        9001 => "remove",
        9021 => "join",
        9022 => "leave",
        _ => "unknown",
    }
}

/// The requests among `requests` that no decision in `decisions` names, oldest
/// first. `as_authority` is whether the relay answered `me` as the channel's
/// authority: it then served the pending requests, and `me`'s own whether or
/// not they were still pending, so only a request someone else made is
/// confirmed pending; what `me` made is not, whoever decided nothing on it.
/// Events whose targets can't be read are skipped: the relay never stores such
/// a request.
pub(crate) fn pending_requests(
    requests: &[Value],
    decisions: &[Value],
    as_authority: bool,
    me: &str,
) -> Vec<PendingRequest> {
    let decided: BTreeSet<&str> = decisions
        .iter()
        .flat_map(tags_of)
        .filter(|tag| {
            tag.first().and_then(Value::as_str) == Some("e")
                && tag.get(3).and_then(Value::as_str) == Some(REQUEST_MARKER)
        })
        .filter_map(|tag| tag.get(1).and_then(Value::as_str))
        .collect();
    let mut pending: Vec<PendingRequest> = requests
        .iter()
        .filter_map(|value| {
            let event: nostr::Event = serde_json::from_value(value.clone()).ok()?;
            let id = event.id.to_hex();
            if decided.contains(id.as_str()) {
                return None;
            }
            // The people and roles as the relay stored the request by (the one
            // reading ingest, a decision's check and a retry's match all use).
            let shape = request_shape(&event).ok()?;
            let kind = u64::from(event.kind.as_u16());
            let role = event
                .tags
                .iter()
                .find(|tag| tag.as_slice().first().map(String::as_str) == Some("role"))
                .and_then(|tag| tag.as_slice().get(1).cloned());
            // The role a kind:9000 asks for each person: the first one the
            // request gives that key, a person with none left out.
            let target_roles: BTreeMap<String, String> = shape
                .iter()
                .filter_map(|(key, role)| {
                    Some((hex::encode(key), role.as_ref()?.as_str().to_owned()))
                })
                .collect();
            Some(PendingRequest {
                request_id: id,
                kind,
                action: action_of(kind),
                pubkey: event.pubkey.to_hex(),
                targets: shape.iter().map(|(key, _)| hex::encode(key)).collect(),
                role,
                target_roles,
                content: event.content.clone(),
                created_at: event.created_at.as_secs(),
                pending_confirmed: as_authority && event.pubkey.to_hex() != me,
            })
        })
        .collect();
    pending.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
    pending.dedup_by(|a, b| a.request_id == b.request_id);
    pending
}

/// Most request ids one decision lookup names (`#e` values of one filter).
const DECISION_LOOKUP_BATCH: usize = 25;

/// The decisions that settle `request_ids` in `channel`, looked up by those ids
/// in bounded batches (a decision names its request in an `e` tag), not as the
/// latest few decisions of the channel, which can be about other requests.
///
/// A key the relay admits only as the channel's named authority is not told of
/// decisions in general (it reads those it signed): the lookup then asks for
/// its own, and if even that is refused (a relay that grants no decision
/// reads) it has no decision history, which is no error: the relay's own
/// pending set is what it lists. Any other failure is returned.
async fn settling_decisions(
    client: &BuzzClient,
    channel: Uuid,
    request_ids: &[String],
) -> Result<Vec<Value>, CliError> {
    let h = channel.to_string();
    let me = client.public_key().to_hex();
    let mut found = Vec::new();
    let mut own_only = false;
    for batch in request_ids.chunks(DECISION_LOOKUP_BATCH) {
        let mut filter = serde_json::json!({
            "kinds": [buzz_core::kind::KIND_NIP29_REQUEST_DECISION],
            "#h": [h],
            "#e": batch,
            "limit": batch.len() * 2
        });
        if own_only {
            filter["authors"] = serde_json::json!([me]);
        }
        let result = match client.query(&filter).await {
            Err(error) if !own_only && is_restricted_read(&error) => {
                own_only = true;
                filter["authors"] = serde_json::json!([me]);
                client.query(&filter).await
            }
            other => other,
        };
        match result {
            Ok(raw) => found.extend(events_of(&raw)?),
            Err(error) if is_restricted_read(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

/// Whether `error` is the relay's refusal of a read to a key it admits only as
/// a channel's named authority (`not a relay member`): the grant is narrower
/// than the read asked for.
fn is_restricted_read(error: &CliError) -> bool {
    matches!(
        error,
        CliError::Relay { status: 403, body } if body.contains("not a relay member")
    )
}

pub async fn cmd_list_requests(
    client: &BuzzClient,
    channel: &str,
    limit: Option<u32>,
) -> Result<(), CliError> {
    let collected = collect_requests(client, parse_uuid(channel)?, limit).await?;
    if collected
        .pending
        .iter()
        .any(|request| !request.pending_confirmed)
    {
        eprintln!(
            "note: some entries (pending_confirmed: false) are requests no decision you can read names, which the relay has not confirmed are pending: either this identity is not the channel's current authority and reads them as events, or it made them itself, and the relay serves an authority its own requests whether or not they were already applied. A best effort: the relay refuses a decision on anything that isn't pending."
        );
    }
    // An answer that stopped short is not an answer that nothing else is
    // pending: it says so on stderr as well.
    if let Some(incomplete) = &collected.incomplete {
        eprintln!(
            "{}",
            serde_json::json!({
                "warning": "requests_incomplete",
                "reason": incomplete.reason,
                "pages_read": collected.pages_read,
                "events_read": collected.events_read,
                "message": incomplete.message(collected.pages_read, collected.events_read),
            })
        );
    }
    let out = serde_json::to_string(&collected.to_json())
        .map_err(|e| CliError::Other(format!("serializing requests: {e}")))?;
    println!("{out}");
    Ok(())
}

/// Why a listing stopped before it had read every request of the channel.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Incomplete {
    reason: &'static str,
}

impl Incomplete {
    fn message(&self, pages_read: usize, events_read: usize) -> String {
        match self.reason {
            "page_cap" => format!(
                "stopped after {pages_read} pages ({events_read} requests read) without reaching the channel's oldest: older pending requests may exist and are not listed"
            ),
            _ => format!(
                "a whole page of requests shares one created_at ({events_read} requests read), so paging cannot go past it: older pending requests may exist and are not listed"
            ),
        }
    }
}

/// What `requests list` read.
#[derive(Debug)]
pub(crate) struct Collected {
    pending: Vec<PendingRequest>,
    pages_read: usize,
    events_read: usize,
    /// Set when the read stopped short of the channel's oldest request.
    incomplete: Option<Incomplete>,
}

impl Collected {
    /// What `requests list` prints, one shape whether or not the read was
    /// complete: `{complete, reason?, pages_read, events_read, requests}`.
    fn to_json(&self) -> Value {
        let mut out = serde_json::json!({
            "complete": self.incomplete.is_none(),
            "pages_read": self.pages_read,
            "events_read": self.events_read,
            "requests": self.pending,
        });
        if let Some(incomplete) = &self.incomplete {
            out["reason"] = serde_json::json!(incomplete.reason);
            out["message"] =
                serde_json::json!(incomplete.message(self.pages_read, self.events_read));
        }
        out
    }
}

/// How a listing pages: the size of one page and the most pages it reads.
#[derive(Clone, Copy)]
struct Paging {
    page: u32,
    max_pages: usize,
}

/// The pending requests of `channel` that `requests list` prints.
async fn collect_requests(
    client: &BuzzClient,
    channel: Uuid,
    limit: Option<u32>,
) -> Result<Collected, CliError> {
    collect_requests_paged(
        client,
        channel,
        limit,
        Paging {
            page: MAX_REQUESTS_READ,
            max_pages: MAX_REQUEST_PAGES,
        },
    )
    .await
}

/// [`collect_requests`] with its paging given. `limit` is how many pending
/// rows to return: pages are read newest first, following `until` (inclusive,
/// so the events at the boundary come again and are dropped by id), until that
/// many rows are pending or the channel has no more. Settled requests (the
/// authority's own included) take page room before they are filtered out, so
/// one page is not the listing. A read that stops for any other reason (the
/// page cap, or a page that cannot be paged past) says so.
async fn collect_requests_paged(
    client: &BuzzClient,
    channel: Uuid,
    limit: Option<u32>,
    paging: Paging,
) -> Result<Collected, CliError> {
    let wanted = limit
        .unwrap_or(MAX_REQUESTS_READ)
        .clamp(1, MAX_REQUESTS_READ) as usize;
    let h = channel.to_string();
    // The channel's authority first, then the request pages, all from the
    // writer: a page read after the authority was read is at least as new, so
    // a row is never confirmed against an authority the page predates. A page
    // from a replica could still see an ordinary channel and admit a join the
    // relay already applied.
    let metadata = authority_channel(client, channel).await?;
    let me = client.public_key().to_hex();
    // The channel's current authority is answered, by the pending-only read,
    // with the requests still pending, and its own, whatever it is a member of
    // and whatever the channel's history: the relay's answer is authoritative,
    // so no inference from the lists it can see is made. A row is confirmed
    // only when that read returned it for the current authority and it is not
    // this identity's own.
    let confirmed = metadata.authority.as_deref() == Some(me.as_str());
    let mut pending: Vec<PendingRequest> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut until: Option<u64> = None;
    let mut pages_read = 0usize;
    let mut incomplete = None;
    loop {
        if pages_read == paging.max_pages {
            incomplete = Some("page_cap");
            break;
        }
        let mut filter = serde_json::json!({
            "kinds": REQUEST_KINDS,
            "#h": [h],
            "limit": paging.page,
            "consistency": "strong"
        });
        if let Some(until) = until {
            filter["until"] = serde_json::json!(until);
        }
        let page = events_of(&client.query(&filter).await?)?;
        pages_read += 1;
        if page.is_empty() {
            break;
        }
        let created: Vec<u64> = page
            .iter()
            .filter_map(|event| event.get("created_at").and_then(Value::as_u64))
            .collect();
        let (oldest, newest) = (created.iter().min().copied(), created.iter().max().copied());
        // `until` is inclusive: what the last page ended on comes again.
        let fresh: Vec<Value> = page
            .iter()
            .filter(|event| {
                event
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| seen.insert(id.to_owned()))
            })
            .cloned()
            .collect();
        let full = page.len() >= paging.page as usize;
        if fresh.is_empty() {
            // Only what the last page ended on: nothing older, the end. (A
            // page that could not be paged past was stopped on below.)
            break;
        }
        // Decisions are looked up by the ids just read, for every request
        // returned, this identity's own included: the relay serves the
        // authority its own requests whether they are decided or not, and a
        // request this identity made and an authority (itself or another)
        // declined is settled whoever signed it.
        let ids: Vec<String> = fresh
            .iter()
            .filter_map(|event| event.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let decisions = settling_decisions(client, channel, &ids).await?;
        pending.extend(pending_requests(&fresh, &decisions, confirmed, &me));
        if pending.len() >= wanted {
            break;
        }
        match (oldest, newest) {
            (Some(oldest), Some(newest)) if !(full && oldest == newest) => until = Some(oldest),
            // A full page of one second: the next `until` would be this page.
            (Some(_), Some(_)) => {
                incomplete = Some("same_second");
                break;
            }
            _ => break,
        }
    }
    pending.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
    pending.dedup_by(|a, b| a.request_id == b.request_id);
    // The newest `wanted`, oldest first.
    let extra = pending.len().saturating_sub(wanted);
    pending.drain(..extra);
    Ok(Collected {
        pending,
        pages_read,
        events_read: seen.len(),
        incomplete: incomplete.map(|reason| Incomplete { reason }),
    })
}

/// The kind:39000 of `channel`, which must name a membership authority:
/// a channel without one has no requests, only membership changes the relay
/// applied.
async fn authority_channel(client: &BuzzClient, channel: Uuid) -> Result<ChannelFacts, CliError> {
    let metadata = read_metadata(client, channel)
        .await?
        .ok_or_else(|| CliError::NotFound(format!("channel {channel} not found")))?;
    if metadata.authority.is_none() {
        return Err(CliError::Usage(format!(
            "channel {channel} has no membership authority, so it has no membership requests: the relay applies joins, adds, removals and leaves directly"
        )));
    }
    Ok(metadata)
}

/// The `requests decide` flags, after clap.
pub struct DecideArgs {
    pub request: String,
    pub approve: Vec<String>,
    pub decline: Vec<String>,
    pub approve_all: bool,
    pub decline_all: bool,
    pub list: Option<String>,
    pub reason: Option<String>,
}

/// One verdict per target of the request, from the flags. Every target gets
/// exactly one; a key the request doesn't name is refused, as the relay
/// would.
pub(crate) fn verdicts_for(
    targets: &[String],
    args: &DecideArgs,
) -> Result<Vec<(String, RequestVerdict)>, CliError> {
    let everyone = if args.approve_all {
        Some(RequestVerdict::Approved)
    } else if args.decline_all {
        Some(RequestVerdict::Declined)
    } else {
        None
    };
    if let Some(verdict) = everyone {
        return Ok(targets.iter().map(|key| (key.clone(), verdict)).collect());
    }
    let mut given = BTreeMap::new();
    for (flag, keys, verdict) in [
        ("--approve", &args.approve, RequestVerdict::Approved),
        ("--decline", &args.decline, RequestVerdict::Declined),
    ] {
        for key in keys {
            let key = key_arg(flag, key)?;
            if !targets.contains(&key) {
                return Err(CliError::Usage(format!(
                    "{key} is not named by the request (its targets: {})",
                    targets.join(", ")
                )));
            }
            if given.insert(key.clone(), verdict).is_some() {
                return Err(CliError::Usage(format!("{key} has more than one verdict")));
            }
        }
    }
    let missing: Vec<&str> = targets
        .iter()
        .filter(|key| !given.contains_key(*key))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(CliError::Usage(format!(
            "every person the request names needs a verdict; missing: {}",
            missing.join(", ")
        )));
    }
    Ok(targets
        .iter()
        .filter_map(|key| given.get(key).map(|verdict| (key.clone(), *verdict)))
        .collect())
}

/// The channel a request was sent in: its single `h` tag.
fn request_channel(event: &nostr::Event) -> Result<Uuid, CliError> {
    let mut channels = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) == Some("h"))
        .filter_map(|tag| tag.as_slice().get(1));
    match (channels.next(), channels.next()) {
        (Some(channel), None) => parse_uuid(channel),
        _ => Err(CliError::Other(format!(
            "request {} has no single h tag",
            event.id.to_hex()
        ))),
    }
}

pub async fn cmd_decide(client: &BuzzClient, args: DecideArgs) -> Result<(), CliError> {
    let request_id = parse_event_id(&args.request)?;
    let list = args.list.as_deref().map(parse_event_id).transpose()?;
    // Naming the kinds lets the authority read a pending request in a channel
    // it isn't a member of.
    // From the writer: the decision is built from this request, and a replica
    // may not have it yet, or may still show it pending after it was decided.
    let raw = client
        .query(&serde_json::json!({
            "ids": [request_id.to_hex()],
            "kinds": REQUEST_KINDS,
            "limit": 1,
            "consistency": "strong"
        }))
        .await?;
    let request: nostr::Event = events_of(&raw)?
        .into_iter()
        .next()
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or_else(|| {
            CliError::NotFound(format!(
                "request {} not found: it is not a membership request this identity can read, or it is no longer pending",
                request_id.to_hex()
            ))
        })?;
    let channel = request_channel(&request)?;
    let metadata = authority_channel(client, channel).await?;
    let me = client.public_key().to_hex();
    if metadata.authority.as_deref() != Some(me.as_str()) {
        return Err(CliError::Usage(format!(
            "channel {channel}'s membership authority is {}, not this identity ({me}); only the authority decides its requests",
            metadata.authority.as_deref().unwrap_or_default()
        )));
    }
    let targets: Vec<String> = request_targets(&request)
        .map_err(|e| CliError::Other(format!("request {}: {e}", request_id.to_hex())))?
        .iter()
        .map(hex::encode)
        .collect();
    let verdicts = verdicts_for(&targets, &args)?;
    let approves = verdicts
        .iter()
        .any(|(_, verdict)| *verdict == RequestVerdict::Approved);
    let list = match (approves, list) {
        (true, Some(list)) => Some(list),
        (true, None) => Some(own_current_list(client, channel).await?),
        (false, Some(_)) => {
            return Err(CliError::Usage(
                "--list is only for a decision that approves someone".into(),
            ))
        }
        (false, None) => None,
    };
    let pairs: Vec<(&str, RequestVerdict)> = verdicts
        .iter()
        .map(|(key, verdict)| (key.as_str(), *verdict))
        .collect();
    let builder = buzz_sdk::build_request_decision(
        channel,
        request_id,
        list,
        &pairs,
        args.reason.as_deref().unwrap_or(""),
    )
    .map_err(sdk_err)?;
    let event = client.sign_event(builder).await?;
    let resp = client.submit_event(event).await?;
    finish_write(&resp)
}

/// The id of this identity's newest member list for `channel`: the list an
/// approval cites when `--list` is not given. The relay checks that it was
/// accepted after the request and carries every approved change. Read from
/// the writer, so a publish followed by a decision sees the list just accepted.
async fn own_current_list(client: &BuzzClient, channel: Uuid) -> Result<nostr::EventId, CliError> {
    let raw = client
        .query(&serde_json::json!({
            "kinds": [KIND_NIP29_GROUP_MEMBERS],
            "authors": [client.public_key().to_hex()],
            "#d": [channel.to_string()],
            "limit": 1,
            "consistency": "strong"
        }))
        .await?;
    events_of(&raw)?
        .first()
        .and_then(|event| event.get("id").and_then(Value::as_str))
        .map(parse_event_id)
        .transpose()?
        .ok_or_else(|| {
            CliError::Usage(format!(
                "an approval cites the list that carries it, and this identity has published none for channel {channel}; run `buzz members publish` first, or pass --list"
            ))
        })
}

pub async fn dispatch_members(cmd: crate::MembersCmd, client: &BuzzClient) -> Result<(), CliError> {
    match cmd {
        crate::MembersCmd::Publish {
            channel,
            owner,
            admin,
            member,
            guest,
            bot,
            writer,
            from_current,
            remove,
            valid_until,
            hand_off,
            upgrade,
            community,
            channel_type,
            creator,
        } => {
            cmd_publish(
                client,
                PublishArgs {
                    channel,
                    owner,
                    admin,
                    member,
                    guest,
                    bot,
                    writer,
                    from_current,
                    remove,
                    valid_until,
                    hand_off,
                    upgrade,
                    community,
                    channel_type,
                    creator,
                },
            )
            .await
        }
    }
}

pub async fn dispatch_requests(
    cmd: crate::RequestsCmd,
    client: &BuzzClient,
) -> Result<(), CliError> {
    match cmd {
        crate::RequestsCmd::List { channel, limit } => {
            cmd_list_requests(client, &channel, limit).await
        }
        crate::RequestsCmd::Decide {
            request,
            approve,
            decline,
            approve_all,
            decline_all,
            list,
            reason,
        } => {
            cmd_decide(
                client,
                DecideArgs {
                    request,
                    approve,
                    decline,
                    approve_all,
                    decline_all,
                    list,
                    reason,
                },
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    #[test]
    fn merge_members_sets_roles_and_removes() {
        let base = BTreeMap::from([
            (key(1), MemberRole::Owner),
            (key(2), MemberRole::Member),
            (key(3), MemberRole::Member),
        ]);
        let admins = [key(2).to_uppercase()];
        let members = [key(4)];
        let merged = merge_members(
            base.clone(),
            &[key(3)],
            &[(MemberRole::Admin, &admins), (MemberRole::Member, &members)],
        )
        .expect("merge");
        assert_eq!(
            merged,
            BTreeMap::from([
                (key(1), MemberRole::Owner),
                (key(2), MemberRole::Admin),
                (key(4), MemberRole::Member),
            ])
        );
        // Removing the only owner leaves a list the relay would refuse.
        assert!(merge_members(base.clone(), &[key(1)], &[]).is_err());
        // One key, two roles.
        let twice = [key(5)];
        assert!(merge_members(
            base.clone(),
            &[],
            &[(MemberRole::Owner, &twice), (MemberRole::Member, &twice)]
        )
        .is_err());
        // Removed and given a role.
        let back = [key(3)];
        assert!(merge_members(base, &[key(3)], &[(MemberRole::Member, &back)]).is_err());
        assert!(merge_members(BTreeMap::new(), &[], &[]).is_err());
        let bad = ["nope".to_string()];
        assert!(merge_members(BTreeMap::new(), &[], &[(MemberRole::Owner, &bad)]).is_err());
    }

    /// Mutation: drop the `+ 1` floor → two lists in one second tie, RED.
    #[test]
    fn list_created_at_orders_after_the_newest_list() {
        assert_eq!(list_created_at(100, None).unwrap(), 100);
        assert_eq!(list_created_at(100, Some(40)).unwrap(), 100);
        assert_eq!(list_created_at(100, Some(100)).unwrap(), 101);
        assert_eq!(list_created_at(100, Some(150)).unwrap(), 151);
        assert!(list_created_at(100, Some(100 + MAX_FUTURE_SKEW_SECS)).is_err());
    }

    /// Mutation: always return None → RED.
    #[test]
    fn an_upgrade_waits_out_a_short_gap_only() {
        assert_eq!(upgrade_wait(100, 100), None);
        assert_eq!(upgrade_wait(90, 100), None);
        assert_eq!(upgrade_wait(101, 100), Some(1));
        assert_eq!(
            upgrade_wait(100 + MAX_UPGRADE_WAIT_SECS, 100),
            Some(MAX_UPGRADE_WAIT_SECS)
        );
        assert_eq!(upgrade_wait(101 + MAX_UPGRADE_WAIT_SECS, 100), None);
    }

    #[test]
    fn newest_list_follows_nip01_ordering() {
        let list = |at: u64, id: &str, member: &str, role: &str| {
            serde_json::json!({"id": id, "created_at": at, "tags": [
                ["d", "x"], ["p", member, "", role], ["p", "short"]
            ]})
        };
        let lists = [
            list(10, "bb", &key(1), "owner"),
            list(20, "cc", &key(2), "owner"),
            list(20, "aa", &key(3), "admin"),
        ];
        let newest = newest_list(&lists).expect("newest");
        assert_eq!(newest["id"], "aa");
        assert_eq!(
            list_members(newest),
            BTreeMap::from([(key(3), MemberRole::Admin)])
        );
        assert!(newest_list(&[]).is_none());
    }

    #[test]
    fn hand_off_takes_a_key_or_none() {
        assert_eq!(parse_hand_off("none").unwrap(), NextAuthority::Relay);
        assert_eq!(
            parse_hand_off(&key(10).to_uppercase()).unwrap(),
            NextAuthority::Key(key(10))
        );
        assert!(parse_hand_off("None").is_err());
        assert!(parse_hand_off("abc").is_err());
    }

    #[test]
    fn info_community_reads_the_nip11_descriptors() {
        let community = Uuid::new_v4();
        let info = serde_json::json!({"read_state_snapshot": {"community_id": community}});
        assert_eq!(info_community(&info), Some(community));
        let info = serde_json::json!({"membership_public": {"community_id": community}});
        assert_eq!(info_community(&info), Some(community));
        assert_eq!(info_community(&serde_json::json!({})), None);
    }

    fn decide(approve: &[String], decline: &[String], all: Option<bool>) -> DecideArgs {
        DecideArgs {
            request: String::new(),
            approve: approve.to_vec(),
            decline: decline.to_vec(),
            approve_all: all == Some(true),
            decline_all: all == Some(false),
            list: None,
            reason: None,
        }
    }

    /// NIP-GG's `community` tag: exactly two elements, a lowercase
    /// hyphenated UUID.
    #[test]
    fn community_tag_is_read_in_nip_gg_format() {
        let uuid = Uuid::new_v4().to_string();
        let tag =
            |parts: &[&str]| -> Vec<Value> { parts.iter().map(|p| Value::from(*p)).collect() };
        assert_eq!(
            community_value(&tag(&["community", &uuid])),
            Some(uuid.clone())
        );
        assert_eq!(community_value(&tag(&["community", &uuid, "extra"])), None);
        assert_eq!(
            community_value(&tag(&["community", &uuid.to_uppercase()])),
            None
        );
        assert_eq!(
            community_value(&tag(&["community", &uuid.replace('-', "")])),
            None
        );
        assert_eq!(community_value(&tag(&["community"])), None);
    }

    /// Every target gets exactly one verdict, in request order.
    /// Mutation: drop the missing-target check → RED.
    #[test]
    fn verdicts_cover_the_targets_exactly() {
        let targets = [key(1), key(2)];
        assert_eq!(
            verdicts_for(&targets, &decide(&[key(2)], &[key(1)], None)).unwrap(),
            vec![
                (key(1), RequestVerdict::Declined),
                (key(2), RequestVerdict::Approved)
            ]
        );
        assert_eq!(
            verdicts_for(&targets, &decide(&[], &[], Some(true))).unwrap(),
            vec![
                (key(1), RequestVerdict::Approved),
                (key(2), RequestVerdict::Approved)
            ]
        );
        assert!(verdicts_for(&targets, &decide(&[key(1)], &[], None)).is_err());
        assert!(verdicts_for(&targets, &decide(&[key(1), key(2)], &[key(1)], None)).is_err());
        assert!(verdicts_for(&targets, &decide(&[key(1), key(2), key(3)], &[], None)).is_err());
    }

    fn signed(keys: &nostr::Keys, kind: u16, tags: &[&[&str]]) -> Value {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
            .tags(
                tags.iter()
                    .map(|tag| nostr::Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(keys)
            .expect("sign");
        serde_json::to_value(event).expect("json")
    }

    /// A request a served decision names is settled; the rest are pending,
    /// oldest first, with their targets.
    #[test]
    fn pending_requests_leave_out_decided_ones() {
        let channel = Uuid::new_v4().to_string();
        let joiner = nostr::Keys::generate();
        let adder = nostr::Keys::generate();
        let join = signed(&joiner, 9021, &[&["h", &channel]]);
        let add = signed(
            &adder,
            9000,
            &[
                &["h", &channel],
                &["p", &key(7)],
                &["p", &key(8)],
                &["role", "admin"],
            ],
        );
        let join_id = join["id"].as_str().unwrap().to_owned();
        let decision = serde_json::json!({"tags": [
            ["h", channel], ["e", join_id, "", "request"], ["p", joiner.public_key().to_hex(), "", "declined"]
        ]});
        let pending = pending_requests(&[join.clone(), add.clone()], &[decision], true, "me");
        assert!(pending[0].pending_confirmed);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].action, "add");
        assert_eq!(pending[0].targets, vec![key(7), key(8)]);
        assert_eq!(pending[0].role.as_deref(), Some("admin"));
        assert_eq!(pending[0].pubkey, adder.public_key().to_hex());

        let both = pending_requests(&[add.clone(), join.clone()], &[], false, "me");
        assert!(both.iter().all(|r| !r.pending_confirmed));
        assert_eq!(both.len(), 2);
        let join_entry = both.iter().find(|r| r.action == "join").expect("join");
        assert_eq!(join_entry.targets, vec![joiner.public_key().to_hex()]);
    }
}

#[cfg(test)]
mod request_view_tests {
    use super::*;

    fn signed(keys: &nostr::Keys, kind: u16, tags: &[&[&str]]) -> Value {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
            .tags(
                tags.iter()
                    .map(|tag| nostr::Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(keys)
            .expect("sign");
        serde_json::to_value(event).expect("json")
    }

    /// A kind:9000's roles are shown per person as the relay reads them: the
    /// `p` tag's third element, else the event's `role`. When the relay
    /// answered as the channel's authority, what no decision settles and someone
    /// else made is pending, and the row says so. What the authority made itself
    /// is not confirmed: the relay serves an authority its own requests whether
    /// or not they are still pending (an add made before an upgrade to itself
    /// was applied then, and a decision on it is refused).
    /// Mutation: show only the event's role → the guest is a member (RED);
    /// confirm the authority's own rows → the own-row assertion is RED; drop
    /// `pending_confirmed` from a row → the other rows' assertion is RED.
    #[test]
    fn roles_follow_the_relays_precedence_and_only_others_rows_are_confirmed() {
        let channel = "c";
        let adder = nostr::Keys::generate();
        let me = adder.public_key().to_hex();
        let other = nostr::Keys::generate();
        let add = signed(
            &other,
            9000,
            &[
                &["h", channel],
                &["p", &"11".repeat(32), "guest"],
                &["p", &"22".repeat(32)],
                &["role", "member"],
            ],
        );
        let own = signed(&adder, 9000, &[&["h", channel], &["p", &"33".repeat(32)]]);
        let all = pending_requests(&[add.clone(), own.clone()], &[], true, &me);
        assert_eq!(all.len(), 2);
        let theirs = all.iter().find(|r| r.pubkey != me).expect("their request");
        assert!(theirs.pending_confirmed, "someone else's request");
        let mine = all
            .iter()
            .find(|r| r.pubkey == me)
            .expect("its own request");
        assert!(!mine.pending_confirmed, "its own request is unconfirmed");
        assert_eq!(
            theirs.target_roles,
            BTreeMap::from([
                ("11".repeat(32), "guest".to_owned()),
                ("22".repeat(32), "member".to_owned()),
            ])
        );
        assert_eq!(theirs.role.as_deref(), Some("member"));
        // Read as anyone else, nothing is confirmed.
        assert!(pending_requests(&[add, own], &[], false, &me)
            .iter()
            .all(|r| !r.pending_confirmed));
    }

    /// A person a kind:9000 names twice has the first `p`'s role, whatever a
    /// later one says, and none when the first gives none and no `role` tag
    /// does: the roles come from the one reading the relay stores the request
    /// by (`request_shape`), not a second reading. A role the relay can't parse
    /// is a request it never stores, so it is not listed.
    /// Mutation: take the last `p`'s role, or the first one that has a role
    /// (a local role map again) → the repeated person shows a role (RED).
    #[test]
    fn a_repeated_person_has_the_role_the_relay_stored_for_the_first_p() {
        let author = nostr::Keys::generate();
        let (twice, once) = ("11".repeat(32), "22".repeat(32));
        let repeated = signed(
            &author,
            9000,
            &[
                &["h", "c"],
                &["p", &twice],
                &["p", &twice, "admin"],
                &["p", &once, "guest"],
                &["p", &once, "admin"],
            ],
        );
        let bad_role = signed(&author, 9000, &[&["h", "c"], &["p", &once, "emperor"]]);
        let pending = pending_requests(&[repeated, bad_role], &[], true, "me");
        assert_eq!(
            pending.len(),
            1,
            "a request with a role it can't read is skipped"
        );
        assert_eq!(
            pending[0].target_roles,
            BTreeMap::from([(once.clone(), "guest".to_owned())])
        );
        assert_eq!(pending[0].targets, vec![twice, once]);
    }
}

/// The commands against a fake relay: what each one sends, from what it read.
#[cfg(test)]
mod relay_tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::routing::{get, post};
    use axum::Router;
    use nostr::Keys;
    use serde_json::{json, Value};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    use super::*;

    /// What the fake relay serves: its NIP-11, and the events a `/query`
    /// returns for the first kind its first filter names (plus, for
    /// kind:39002 with `authors`, only that author's).
    #[derive(Default)]
    struct Fake {
        info: Value,
        metadata: Vec<Value>,
        lists: Vec<Value>,
        requests: Vec<Value>,
        decisions: Vec<Value>,
        submitted: Vec<Value>,
        /// Every filter a `/query` was sent, in order.
        queries: Vec<Value>,
        /// After a create is submitted, serve a kind:39000 naming this
        /// authority (None: one that names none).
        created_authority: Option<String>,
        /// Serve no kind:39000 after a create, as for a private channel with
        /// an authority, which has no members to read it.
        hide_created: bool,
        /// Refuse a kind:9023 read that does not name its author, as the relay
        /// does a key it admits only as the channel's named authority, and
        /// serve that key the decisions it signed.
        decisions_restricted: bool,
        /// Answer a kind:39000 read with a server error.
        metadata_fails: bool,
        /// The request page a replica serves to a read that is not
        /// `consistency: strong`, from before the channel's upgrade (None:
        /// the same page as `requests`).
        stale_requests: Option<Vec<Value>>,
    }

    type Shared = Arc<Mutex<Fake>>;

    fn tag_value(event: &Value, name: &str) -> Option<String> {
        tags_of(event)
            .find(|tag| tag.first().and_then(Value::as_str) == Some(name))
            .and_then(|tag| tag.get(1).and_then(Value::as_str).map(str::to_owned))
    }

    async fn relay(fake: Fake) -> (String, Shared) {
        let shared: Shared = Arc::new(Mutex::new(fake));
        let app = Router::new()
            .route(
                "/info",
                get(|State(s): State<Shared>| async move {
                    let info = s.lock().unwrap().info.to_string();
                    ([("content-type", "application/nostr+json")], info)
                }),
            )
            .route(
                "/query",
                post(|State(s): State<Shared>, body: Bytes| async move {
                    let filters: Vec<Value> = serde_json::from_slice(&body).expect("filters");
                    let filter = &filters[0];
                    let mut s = s.lock().unwrap();
                    s.queries.push(filter.clone());
                    let kind = filter["kinds"][0].as_u64().unwrap_or(0);
                    if kind == 9023 && s.decisions_restricted && filter["authors"].is_null() {
                        return (
                            axum::http::StatusCode::FORBIDDEN,
                            json!({"error": "restricted: not a relay member"}).to_string(),
                        );
                    }
                    if kind == 39000 && s.metadata_fails {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            "unavailable".to_owned(),
                        );
                    }
                    let limit = filter["limit"].as_u64().map_or(usize::MAX, |n| n as usize);
                    let events: Vec<Value> = match kind {
                        39000 => s.metadata.clone(),
                        39002 => s
                            .lists
                            .iter()
                            .filter(|e| {
                                filter["authors"]
                                    .as_array()
                                    .is_none_or(|authors| authors.contains(&e["pubkey"]))
                            })
                            .cloned()
                            .collect(),
                        9023 => s
                            .decisions
                            .iter()
                            .filter(|e| {
                                filter["#e"].as_array().is_none_or(|ids| {
                                    tags_of(e).any(|tag| {
                                        tag.first().and_then(Value::as_str) == Some("e")
                                            && ids.contains(&tag[1])
                                    })
                                }) && filter["authors"]
                                    .as_array()
                                    .is_none_or(|authors| authors.contains(&e["pubkey"]))
                            })
                            .take(limit)
                            .cloned()
                            .collect(),
                        9000 | 9001 | 9021 | 9022 => {
                            let page = match (&s.stale_requests, filter["consistency"].as_str()) {
                                (Some(stale), None) => stale,
                                _ => &s.requests,
                            };
                            // As the relay pages: `until` is inclusive, newest
                            // first.
                            let until = filter["until"].as_u64().unwrap_or(u64::MAX);
                            let mut page: Vec<Value> = page
                                .iter()
                                .filter(|e| e["created_at"].as_u64().unwrap_or(0) <= until)
                                .cloned()
                                .collect();
                            page.sort_by_key(|e| {
                                std::cmp::Reverse(e["created_at"].as_u64().unwrap_or(0))
                            });
                            page.into_iter().take(limit).collect()
                        }
                        _ => Vec::new(),
                    };
                    (axum::http::StatusCode::OK, Value::Array(events).to_string())
                }),
            )
            .route(
                "/events",
                post(|State(s): State<Shared>, body: Bytes| async move {
                    let event: Value = serde_json::from_slice(&body).expect("event json");
                    let mut s = s.lock().unwrap();
                    if event["kind"] == 9007 && !s.hide_created {
                        let mut tags =
                            vec![json!(["d", tag_value(&event, "h")]), json!(["t", "stream"])];
                        if let Some(authority) = s.created_authority.clone() {
                            tags.push(json!(["membership_authority", authority]));
                        }
                        s.metadata = vec![json!({"kind": 39000, "tags": tags})];
                    }
                    let id = event["id"].as_str().unwrap_or_default().to_owned();
                    s.submitted.push(event);
                    json!({"event_id": id, "accepted": true, "message": ""}).to_string()
                }),
            )
            .with_state(shared.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), shared)
    }

    fn client(url: &str, keys: &Keys) -> BuzzClient {
        BuzzClient::new(
            url.to_owned(),
            crate::credentials::Credentials::from_keys(keys.clone()),
        )
        .unwrap()
    }

    fn tags(event: &Value) -> Vec<Vec<String>> {
        tags_of(event)
            .map(|tag| {
                tag.iter()
                    .map(|v| v.as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .collect()
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    /// Refused before anything is sent on a relay without NIP-MA; with it, the
    /// create names the authority and the kind:39000 is checked. A relay that
    /// ignored the tag fails the command.
    /// Mutation: skip `confirm_created` → the last assertion goes RED.
    #[tokio::test]
    async fn create_names_the_authority_and_checks_the_relay_took_it() {
        let me = Keys::generate();
        let authority = Keys::generate().public_key().to_hex();
        let create = |url: String| {
            let me = me.clone();
            let authority = authority.clone();
            async move {
                super::super::channels::cmd_create_channel(
                    &client(&url, &me),
                    "ops",
                    "stream",
                    "private",
                    None,
                    None,
                    false,
                    false,
                    Some(&authority),
                )
                .await
            }
        };

        let (url, fake) = relay(Fake {
            info: json!({"supported_extensions": ["buzz-admin-adds"]}),
            ..Fake::default()
        })
        .await;
        let err = create(url).await.unwrap_err();
        assert!(err.to_string().contains(NIP11_EXTENSION), "{err}");
        assert!(fake.lock().unwrap().submitted.is_empty(), "nothing is sent");

        let (url, fake) = relay(Fake {
            info: json!({"supported_extensions": [NIP11_EXTENSION]}),
            created_authority: Some(authority.clone()),
            ..Fake::default()
        })
        .await;
        create(url).await.expect("create");
        let sent = fake.lock().unwrap().submitted.clone();
        assert_eq!(sent.len(), 1);
        let sent_tags = tags(&sent[0]);
        assert!(sent_tags.contains(&strings(&["membership_authority", &authority])));
        assert!(!sent_tags.iter().any(|t| t[0] == "p"));

        let (url, _) = relay(Fake {
            info: json!({"supported_extensions": [NIP11_EXTENSION]}),
            created_authority: None,
            ..Fake::default()
        })
        .await;
        let err = create(url).await.unwrap_err();
        assert!(err.to_string().contains("not protected"), "{err}");
    }

    /// The creator reads a private authority channel's kind:39000 too, so a
    /// create whose kind:39000 can't be read is not confirmed: it fails.
    /// Mutation: map an unreadable kind:39000 to Ok → RED.
    #[tokio::test]
    async fn create_fails_when_the_kind_39000_cant_be_read() {
        let me = Keys::generate();
        let authority = Keys::generate().public_key().to_hex();
        let (url, fake) = relay(Fake {
            info: json!({"supported_extensions": [NIP11_EXTENSION]}),
            hide_created: true,
            ..Fake::default()
        })
        .await;
        let err = super::super::channels::cmd_create_channel(
            &client(&url, &me),
            "ops",
            "stream",
            "private",
            None,
            None,
            false,
            false,
            Some(&authority),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not protected"), "{err}");
        assert_eq!(fake.lock().unwrap().submitted.len(), 1);
    }

    /// A private channel's authority reads its kind:39000 and takes t, P and
    /// community from it before any list exists. The flags override it: one
    /// that disagrees is refused, and all three publish without a readable
    /// kind:39000; fewer don't.
    /// Mutation: drop the kind:39000 as a source for the creator → RED.
    #[tokio::test]
    async fn a_private_channels_authority_reads_the_channel_or_takes_overrides() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let creator = Keys::generate().public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let mut private = metadata(&channel, &creator, Some(&my_key), Some(&community));
        private["tags"]
            .as_array_mut()
            .unwrap()
            .push(json!(["private"]));
        let (url, fake) = relay(Fake {
            metadata: vec![private],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.owner = vec![creator.clone()];
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("first list");
        let all = tags(&fake.lock().unwrap().submitted[0]);
        assert!(all.contains(&strings(&["t", "stream"])));
        assert!(all.contains(&strings(&["P", &creator])));
        assert!(all.contains(&strings(&["community", &community])));

        let mut args = publish_args(&channel);
        args.owner = vec![creator.clone()];
        args.channel_type = Some("forum".into());
        let err = cmd_publish(&client(&url, &me), args).await.unwrap_err();
        assert!(err.to_string().contains("type"), "{err}");

        let (url, fake) = relay(Fake::default()).await;
        let mut args = publish_args(&channel);
        args.owner = vec![creator.clone()];
        args.channel_type = Some("forum".into());
        args.creator = Some(creator.clone());
        let err = cmd_publish(&client(&url, &me), args).await.unwrap_err();
        assert!(err.to_string().contains("--community"), "{err}");
        let mut args = publish_args(&channel);
        args.owner = vec![creator.clone()];
        args.channel_type = Some("forum".into());
        args.creator = Some(creator.clone());
        args.community = Some(community.clone());
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("overrides");
        let all = tags(&fake.lock().unwrap().submitted[0]);
        assert!(all.contains(&strings(&["t", "forum"])));
        assert!(all.contains(&strings(&["community", &community])));
    }

    fn metadata(
        channel: &str,
        creator: &str,
        authority: Option<&str>,
        community: Option<&str>,
    ) -> Value {
        let mut tags = vec![
            json!(["d", channel]),
            json!(["t", "stream"]),
            json!(["t", "some-label"]),
            json!(["P", creator]),
        ];
        if let Some(authority) = authority {
            tags.push(json!(["membership_authority", authority]));
        }
        if let Some(community) = community {
            tags.push(json!(["community", community]));
        }
        json!({"kind": 39000, "tags": tags})
    }

    fn publish_args(channel: &str) -> PublishArgs {
        PublishArgs {
            channel: channel.to_owned(),
            owner: Vec::new(),
            admin: Vec::new(),
            member: Vec::new(),
            guest: Vec::new(),
            bot: Vec::new(),
            writer: Vec::new(),
            from_current: false,
            remove: Vec::new(),
            valid_until: "1d".into(),
            hand_off: None,
            upgrade: None,
            community: None,
            channel_type: None,
            creator: None,
        }
    }

    /// A creator-authority's list from the current one: the channel's t, P and
    /// community, the creator's own key named as authority, the members merged,
    /// and dated after the newest list.
    /// Mutation: take `t` from the last t tag (a label) → RED.
    #[tokio::test]
    async fn publish_builds_the_list_from_the_channel_and_the_current_list() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let (kept, dropped, added) = (
            Keys::generate().public_key().to_hex(),
            Keys::generate().public_key().to_hex(),
            Keys::generate().public_key().to_hex(),
        );
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let future = super::super::users::now_secs() + 60;
        let current = json!({"id": "00", "pubkey": my_key, "kind": 39002, "created_at": future, "tags": [
            ["d", channel], ["membership_authority", my_key], ["p", my_key, "", "owner"], ["p", kept, "", "member"], ["p", dropped, "", "member"]
        ]});
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), Some(&community))],
            lists: vec![current],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.from_current = true;
        args.remove = vec![dropped.clone()];
        args.admin = vec![added.clone()];
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("publish");

        let sent = fake.lock().unwrap().submitted.clone();
        assert_eq!(sent.len(), 1);
        let list = &sent[0];
        assert_eq!(list["kind"], 39002);
        assert_eq!(list["created_at"].as_u64(), Some(future + 1));
        let all = tags(list);
        assert_eq!(all[0], strings(&["d", &channel]));
        assert_eq!(all[1], strings(&["t", "stream"]));
        assert_eq!(all[2], strings(&["P", &my_key]));
        assert_eq!(all[3], strings(&["community", &community]));
        assert_eq!(all[4][0], "valid_until");
        assert_eq!(all[5], strings(&["membership_authority", &my_key]));
        let members: BTreeSet<Vec<String>> = all.into_iter().filter(|t| t[0] == "p").collect();
        assert_eq!(
            members,
            BTreeSet::from([
                strings(&["p", &my_key, "", "owner"]),
                strings(&["p", &kept, "", "member"]),
                strings(&["p", &added, "", "admin"]),
            ])
        );
    }

    /// `--upgrade --from-current` is built from the channel's current kind:39002:
    /// the read names no `authors` and goes to the writer, and the roster is
    /// that one list's, members added and removed since included, not an
    /// earlier list's; with no current list it fails clearly.
    /// Mutation: take the oldest list the read returns, or read through the
    /// replica (no `consistency: strong`) → the roster is stale or the query
    /// shape assertion is RED.
    #[tokio::test]
    async fn an_upgrade_is_built_from_the_current_list() {
        let (me, relay_keys) = (Keys::generate(), Keys::generate());
        let my_key = me.public_key().to_hex();
        let service = Keys::generate().public_key().to_hex();
        let (kept, dropped, added) = (
            Keys::generate().public_key().to_hex(),
            Keys::generate().public_key().to_hex(),
            Keys::generate().public_key().to_hex(),
        );
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let t = super::super::users::now_secs();
        let roster = |at: u64, members: &[&str]| {
            let mut tags = vec![
                json!(["P", my_key]),
                json!(["community", community]),
                json!(["p", my_key, "", "owner"]),
            ];
            tags.extend(members.iter().map(|key| json!(["p", key, "", "member"])));
            list_of(&relay_keys, &channel, at, &tags)
        };
        // The roster as it was, and as it is after a person was removed.
        let lists = vec![
            roster(t - 100, &[&kept, &dropped]),
            roster(t - 10, &[&kept]),
        ];
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, None, Some(&community))],
            lists,
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.upgrade = Some(service.clone());
        args.from_current = true;
        args.admin = vec![added.clone()];
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("an upgrade from the current list");
        let sent = fake.lock().unwrap().submitted.clone();
        let members: BTreeSet<Vec<String>> =
            tags(&sent[0]).into_iter().filter(|t| t[0] == "p").collect();
        assert_eq!(
            members,
            BTreeSet::from([
                strings(&["p", &kept, "", "member"]),
                strings(&["p", &added, "", "admin"]),
                strings(&["p", &my_key, "", "owner"]),
            ]),
            "the removed person is not signed back in"
        );
        // The roster was read from the writer, naming no author.
        let queries = fake.lock().unwrap().queries.clone();
        let read = queries
            .iter()
            .find(|f| f["kinds"] == json!([39002]))
            .expect("the list read");
        assert_eq!(read["consistency"], "strong");
        assert!(read.get("authors").is_none(), "{read}");

        // A channel with no current list: a clear error, nothing signed.
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, None, Some(&community))],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.upgrade = Some(service);
        args.from_current = true;
        args.owner = vec![my_key];
        let refused = cmd_publish(&client(&url, &me), args).await;
        assert!(
            matches!(&refused, Err(CliError::NotFound(message)) if message.contains("no current member list")),
            "{refused:?}"
        );
        assert!(fake.lock().unwrap().submitted.is_empty());
    }

    /// An owner's upgrade copies the community from the ordinary channel's
    /// kind:39000 and names the new authority; from an older relay, whose
    /// kind:39000 has no community tag, it takes NIP-11's. A plain publish to a
    /// channel whose authority is someone else is refused.
    #[tokio::test]
    async fn upgrade_names_the_authority_and_others_lists_are_refused() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let service = Keys::generate().public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4();
        let tagged = Uuid::new_v4().to_string();
        let (url, fake) = relay(Fake {
            info: json!({"read_state_snapshot": {"community_id": community}}),
            metadata: vec![metadata(&channel, &my_key, None, Some(&tagged))],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.owner = vec![my_key.clone()];
        args.upgrade = Some(service.clone());
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("upgrade");
        let all = tags(&fake.lock().unwrap().submitted[0]);
        assert!(all.contains(&strings(&["community", &tagged])));
        assert!(all.contains(&strings(&["membership_authority", &service])));

        let (url, fake) = relay(Fake {
            info: json!({"read_state_snapshot": {"community_id": community}}),
            metadata: vec![metadata(&channel, &my_key, None, None)],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.owner = vec![my_key.clone()];
        args.upgrade = Some(service.clone());
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("upgrade on an older relay");
        let all = tags(&fake.lock().unwrap().submitted[0]);
        assert!(all.contains(&strings(&["community", &community.to_string()])));

        // No authority and no --upgrade: refused before signing.
        let mut args = publish_args(&channel);
        args.owner = vec![my_key.clone()];
        assert!(cmd_publish(&client(&url, &me), args).await.is_err());

        let (url, fake) = relay(Fake {
            metadata: vec![metadata(
                &channel,
                &my_key,
                Some(&service),
                Some(&community.to_string()),
            )],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.owner = vec![my_key];
        let err = cmd_publish(&client(&url, &me), args).await.unwrap_err();
        assert!(err.to_string().contains("not this identity"), "{err}");
        assert!(fake.lock().unwrap().submitted.is_empty());
    }

    /// An approval cites this identity's newest list for the request's
    /// channel; a decline cites none.
    #[tokio::test]
    async fn decide_cites_the_authoritys_own_list() {
        let me = Keys::generate();
        let joiner = Keys::generate();
        let channel = Uuid::new_v4().to_string();
        let request = tests_signed(&joiner, 9021, &[&["h", &channel]]);
        let request_id = request["id"].as_str().unwrap().to_owned();
        let mine = json!({"id": "ab".repeat(32), "pubkey": me.public_key().to_hex(), "kind": 39002, "created_at": 1, "tags": []});
        let other = json!({"id": "cd".repeat(32), "pubkey": joiner.public_key().to_hex(), "kind": 39002, "created_at": 2, "tags": []});
        let my_key = me.public_key().to_hex();
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests: vec![request],
            lists: vec![other, mine],
            ..Fake::default()
        })
        .await;
        let args = |all| DecideArgs {
            request: request_id.clone(),
            approve: Vec::new(),
            decline: Vec::new(),
            approve_all: all,
            decline_all: !all,
            list: None,
            reason: Some("ok".into()),
        };
        cmd_decide(&client(&url, &me), args(true))
            .await
            .expect("approve");
        cmd_decide(&client(&url, &me), args(false))
            .await
            .expect("decline");
        let sent = fake.lock().unwrap().submitted.clone();
        let joiner_key = joiner.public_key().to_hex();
        assert_eq!(
            tags(&sent[0]),
            vec![
                strings(&["h", &channel]),
                strings(&["e", &request_id, "", "request"]),
                strings(&["e", &"ab".repeat(32), "", "list"]),
                strings(&["p", &joiner_key, "", "approved"]),
            ]
        );
        assert_eq!(sent[0]["content"], "ok");
        assert_eq!(
            tags(&sent[1]),
            vec![
                strings(&["h", &channel]),
                strings(&["e", &request_id, "", "request"]),
                strings(&["p", &joiner_key, "", "declined"]),
            ]
        );
    }

    /// Every read that a write is built from asks the writer (`consistency:
    /// strong`), so a replica that lags a just-accepted list can't hand back a
    /// stale roster to re-sign with a newer date, or a request already decided:
    /// the metadata and the lists of a publish (`--from-current`), and the
    /// request, the channel's metadata and the authority's own list of a
    /// decision. The listing a person reads (`requests list`) is a display read
    /// and stays eligible for a replica.
    /// Mutation: drop `consistency` from the lists read in `cmd_publish`, the
    /// request read in `cmd_decide` or the list read in `own_current_list` →
    /// the matching assertion goes RED.
    #[tokio::test]
    async fn the_reads_a_write_is_built_from_ask_the_writer() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let joiner = Keys::generate();
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let request = tests_signed(&joiner, 9021, &[&["h", &channel]]);
        let request_id = request["id"].as_str().unwrap().to_owned();
        let current = json!({"id": "ab".repeat(32), "pubkey": my_key, "kind": 39002,
            "created_at": super::super::users::now_secs() + 60,
            "tags": [["d", channel], ["membership_authority", my_key], ["p", my_key, "", "owner"]]});
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), Some(&community))],
            lists: vec![current],
            requests: vec![request],
            ..Fake::default()
        })
        .await;
        let strong = |fake: &Shared| {
            let queries = std::mem::take(&mut fake.lock().unwrap().queries);
            assert!(!queries.is_empty());
            queries
                .iter()
                .map(|f| f.get("consistency").and_then(Value::as_str) == Some("strong"))
                .collect::<Vec<_>>()
        };

        let mut args = publish_args(&channel);
        args.from_current = true;
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("publish");
        assert!(
            strong(&fake).iter().all(|strong| *strong),
            "publish reads the writer"
        );

        let approve = DecideArgs {
            request: request_id.clone(),
            approve: Vec::new(),
            decline: Vec::new(),
            approve_all: true,
            decline_all: false,
            list: None,
            reason: None,
        };
        cmd_decide(&client(&url, &me), approve)
            .await
            .expect("decide");
        assert!(
            strong(&fake).iter().all(|strong| *strong),
            "a decision reads the writer"
        );

        // The display listing is not write-influencing.
        cmd_list_requests(&client(&url, &me), &channel, None)
            .await
            .expect("list");
        let listing = strong(&fake);
        assert!(
            listing.iter().any(|strong| !strong),
            "the listing stays eligible for a replica"
        );
    }

    /// Requests exist only in a channel with an authority, and only the
    /// authority decides them: both refused before anything is sent.
    #[tokio::test]
    async fn requests_need_an_authority_channel() {
        let me = Keys::generate();
        let joiner = Keys::generate();
        let channel = Uuid::new_v4().to_string();
        let creator = Keys::generate().public_key().to_hex();
        let request = tests_signed(&joiner, 9021, &[&["h", &channel]]);
        let request_id = request["id"].as_str().unwrap().to_owned();
        let decide = || DecideArgs {
            request: request_id.clone(),
            approve: Vec::new(),
            decline: Vec::new(),
            approve_all: false,
            decline_all: true,
            list: None,
            reason: None,
        };
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(&channel, &creator, None, None)],
            requests: vec![request.clone()],
            ..Fake::default()
        })
        .await;
        let err = cmd_list_requests(&client(&url, &me), &channel, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no membership authority"), "{err}");
        let err = cmd_decide(&client(&url, &me), decide()).await.unwrap_err();
        assert!(err.to_string().contains("no membership authority"), "{err}");

        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &creator, Some(&creator), None)],
            requests: vec![request],
            ..Fake::default()
        })
        .await;
        let err = cmd_decide(&client(&url, &me), decide()).await.unwrap_err();
        assert!(err.to_string().contains("not this identity"), "{err}");
        assert!(fake.lock().unwrap().submitted.is_empty());
    }

    /// The creator of a private channel reads its kind:39000 only until the
    /// authority's first list; a creator-authority then takes t, P and
    /// community from its newest list.
    /// Mutation: drop the newest list as a source → RED.
    #[tokio::test]
    async fn publish_falls_back_to_the_newest_list() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let current = json!({"id": "00", "pubkey": my_key, "kind": 39002, "created_at": 1, "tags": [
            ["d", channel], ["t", "group"], ["P", my_key], ["community", community],
            ["membership_authority", my_key], ["p", my_key, "", "owner"]
        ]});
        let (url, fake) = relay(Fake {
            lists: vec![current],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.from_current = true;
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("publish");
        let all = tags(&fake.lock().unwrap().submitted[0]);
        assert_eq!(all[1], strings(&["t", "group"]));
        assert_eq!(all[2], strings(&["P", &my_key]));
        assert_eq!(all[3], strings(&["community", &community]));
        assert!(all.contains(&strings(&["membership_authority", &my_key])));
    }

    fn list_of(signer: &Keys, channel: &str, at: u64, tags: &[Value]) -> Value {
        let mut all = vec![json!(["d", channel]), json!(["t", "stream"])];
        all.extend_from_slice(tags);
        let mut event = tests_signed(
            signer,
            39002,
            &all.iter()
                .map(|tag| {
                    tag.as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
                .iter()
                .map(Vec::as_slice)
                .collect::<Vec<_>>(),
        );
        event["created_at"] = json!(at);
        event
    }

    /// `--from-current` starts from the current list only if it leaves this
    /// identity the authority. A routine list another key signed (no tag)
    /// leaves that key the authority: renewing it would sign this identity's
    /// roster over another authority's. The command refuses and says to name
    /// the members; an upgrade, built from the relay's current list, is not
    /// held to this.
    /// Mutation: drop the effective-authority check → another key's roster is
    /// the base (RED).
    #[tokio::test]
    async fn from_current_does_not_renew_another_keys_routine_list() {
        let (me, previous) = (Keys::generate(), Keys::generate());
        let (my_key, previous_key) = (me.public_key().to_hex(), previous.public_key().to_hex());
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let routine = list_of(
            &previous,
            &channel,
            100,
            &[
                json!(["P", previous_key]),
                json!(["community", community]),
                json!(["p", previous_key, "", "owner"]),
                json!(["p", "ab".repeat(32), "", "member"]),
            ],
        );
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(
                &channel,
                &previous_key,
                Some(&my_key),
                Some(&community),
            )],
            lists: vec![routine],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.from_current = true;
        let refused = cmd_publish(&client(&url, &me), args).await;
        assert!(
            matches!(&refused, Err(CliError::Usage(message)) if message.contains("without --from-current")),
            "{refused:?}"
        );
        assert!(
            fake.lock().unwrap().submitted.is_empty(),
            "nothing was signed"
        );
        // Naming the roster is allowed.
        let mut args = publish_args(&channel);
        args.owner = vec![my_key.clone()];
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("an explicit roster");
        assert_eq!(fake.lock().unwrap().submitted.len(), 1);
    }

    /// The base for `--from-current` is a current list that leaves this
    /// identity the authority, read as the relay reads it: the tag's key, else
    /// the signer. A routine list this identity signed (no tag, or naming
    /// itself) and a handoff or upgrade list another key signed that names this
    /// identity are bases; this identity's own handoff naming another key, a
    /// list naming `none`, and another key's routine list are not.
    /// Mutation: take the signer alone, or the tag alone → one of the rows is
    /// RED.
    #[test]
    fn a_base_is_a_current_list_that_leaves_this_identity_the_authority() {
        let (me, other) = ("11".repeat(32), "22".repeat(32));
        let list = |signer: &str, tag: Option<&str>| {
            let mut tags = vec![json!(["d", "c"])];
            if let Some(tag) = tag {
                tags.push(json!(["membership_authority", tag]));
            }
            json!({"id": "00", "pubkey": signer, "kind": 39002, "created_at": 1, "tags": tags})
        };
        assert!(is_current_list_of(&list(&me, None), &me), "a routine list");
        assert!(
            is_current_list_of(&list(&me, Some(&me)), &me),
            "naming itself"
        );
        assert!(
            is_current_list_of(&list(&other, Some(&me)), &me),
            "a handoff or upgrade to this identity"
        );
        assert!(
            !is_current_list_of(&list(&me, Some(&other)), &me),
            "its own handoff"
        );
        assert!(!is_current_list_of(&list(&me, Some("none")), &me), "none");
        assert!(
            !is_current_list_of(&list(&other, None), &me),
            "another signer's routine list"
        );
    }

    /// An authority that is not the channel's creator publishes a routine list
    /// (the SDK leaves the tag off), and `--from-current` builds on it.
    /// Mutation: require the tag → the publish is refused (RED).
    #[tokio::test]
    async fn from_current_builds_on_a_routine_list_without_the_authority_tag() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let (kept, added) = (
            Keys::generate().public_key().to_hex(),
            Keys::generate().public_key().to_hex(),
        );
        let creator = Keys::generate().public_key().to_hex();
        let owner = Keys::generate().public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let routine = list_of(
            &me,
            &channel,
            super::super::users::now_secs() + 60,
            &[
                json!(["P", creator]),
                json!(["community", community]),
                json!(["p", owner, "", "owner"]),
                json!(["p", kept, "", "member"]),
            ],
        );
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(
                &channel,
                &creator,
                Some(&my_key),
                Some(&community),
            )],
            lists: vec![routine],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.from_current = true;
        args.admin = vec![added.clone()];
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("a routine list is a base");
        let sent = fake.lock().unwrap().submitted.clone();
        let members: BTreeSet<Vec<String>> =
            tags(&sent[0]).into_iter().filter(|t| t[0] == "p").collect();
        assert!(members.contains(&strings(&["p", &kept, "", "member"])));
        assert!(members.contains(&strings(&["p", &added, "", "admin"])));
    }

    /// A list that gave the channel back to the relay (`none`) is no base for
    /// `--from-current` either.
    /// Mutation: read `none` as no tag → the publish builds on it (RED).
    #[tokio::test]
    async fn from_current_refuses_a_list_that_handed_the_channel_to_none() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let to_none = list_of(
            &me,
            &channel,
            100,
            &[
                json!(["P", my_key]),
                json!(["community", community]),
                json!(["membership_authority", "none"]),
                json!(["p", my_key, "", "owner"]),
            ],
        );
        let (url, fake) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), Some(&community))],
            lists: vec![to_none],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.from_current = true;
        let refused = cmd_publish(&client(&url, &me), args).await;
        assert!(
            matches!(&refused, Err(CliError::Usage(message)) if message.contains("without --from-current")),
            "{refused:?}"
        );
        assert!(fake.lock().unwrap().submitted.is_empty());
    }

    /// The channel went A to B to C and back to B. B reads the lists of A and its
    /// own but none of C's, and the requests still waiting were stored in each
    /// era. The relay answers B, the authority now, with what is pending; the
    /// CLI lists it all, whatever the lists it can see suggest: no request is
    /// hidden by a guess at an upgrade from the history.
    /// Mutation: bring back a cutoff taken from the visible lists → the
    /// requests older than a visible list naming another key vanish (RED).
    #[tokio::test]
    async fn requests_pending_across_a_gap_in_the_history_are_all_listed() {
        let (a, b, c, requester) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        let (b_key, c_key) = (b.public_key().to_hex(), c.public_key().to_hex());
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let t = super::super::users::now_secs();
        // Requests from each era, oldest first.
        let mut requests = Vec::new();
        for (n, label) in ["a", "b", "c"].into_iter().enumerate() {
            let mut event = tests_signed(
                &requester,
                9000,
                &[
                    &["h", &channel],
                    &["p", &format!("{:02x}", 10 + n).repeat(32)],
                    &["content-marker", label],
                ],
            );
            event["created_at"] = json!(t - 300 + 100 * n as u64);
            requests.push(event);
        }
        // What B can read: A's handoff to B, and B's own handoff to C (a list
        // of its own, which names another key). C's lists are hidden from it.
        let lists = vec![
            list_of(
                &a,
                &channel,
                t - 400,
                &[json!(["membership_authority", b_key])],
            ),
            list_of(
                &b,
                &channel,
                t - 250,
                &[json!(["membership_authority", c_key])],
            ),
        ];
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &b_key, Some(&b_key), Some(&community))],
            lists,
            requests: requests.iter().rev().cloned().collect(),
            ..Fake::default()
        })
        .await;
        let out = list_requests_output(&client(&url, &b), &channel, None).await;
        assert_eq!(out.as_array().map(Vec::len), Some(3), "{out}");
        for row in out.as_array().unwrap() {
            assert_eq!(row["pending_confirmed"], json!(true), "{row}");
        }
    }

    /// A returning authority does not start from its own outgoing handoff. A
    /// hands the channel to B, B removes X and hands it back to A; A reads none
    /// of B's lists, so the newest it can read is its own handoff list, signed
    /// by A and naming B. That list is not A's current roster (X is still on
    /// it): `--from-current` refuses and asks for the members, and an explicit
    /// roster is signed. A's list that names A is the base it builds on.
    /// Mutation: check only the signer (accept a list this identity signed
    /// whatever authority it names) → the handoff list is the base (RED).
    #[tokio::test]
    async fn from_current_does_not_renew_its_own_outgoing_handoff() {
        let (me, next) = (Keys::generate(), Keys::generate());
        let (my_key, next_key) = (me.public_key().to_hex(), next.public_key().to_hex());
        let removed = "ab".repeat(32);
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let outgoing = list_of(
            &me,
            &channel,
            100,
            &[
                json!(["P", my_key]),
                json!(["community", community]),
                json!(["membership_authority", next_key]),
                json!(["p", my_key, "", "owner"]),
                json!(["p", removed, "", "member"]),
            ],
        );
        let (url, fake) = relay(Fake {
            // B handed it back: the channel's authority is A again.
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), Some(&community))],
            lists: vec![outgoing],
            ..Fake::default()
        })
        .await;
        let mut args = publish_args(&channel);
        args.from_current = true;
        let refused = cmd_publish(&client(&url, &me), args).await;
        assert!(
            matches!(&refused, Err(CliError::Usage(message)) if message.contains("without --from-current")),
            "{refused:?}"
        );
        assert!(
            fake.lock().unwrap().submitted.is_empty(),
            "nothing was signed"
        );
        let mut args = publish_args(&channel);
        args.owner = vec![my_key.clone()];
        cmd_publish(&client(&url, &me), args)
            .await
            .expect("an explicit roster");
        let sent = fake.lock().unwrap().submitted.clone();
        assert_eq!(sent.len(), 1);
        assert!(
            !tags(&sent[0])
                .iter()
                .any(|tag| tag.get(1) == Some(&removed)),
            "the removed member is not signed back in"
        );
    }

    /// After A hands the channel to B, and after the creator upgrades it to B,
    /// the current list is the one A (or the creator) signed naming B, and the
    /// relay serves exactly it until B publishes. B's `--from-current` builds on
    /// it: the list leaves B the authority, whoever signed it, whether B then
    /// keeps the channel, hands it on or gives it back to the relay.
    /// Mutation: require the signer to be this identity (as before) → B's
    /// publish is refused (RED).
    #[tokio::test]
    async fn from_current_builds_on_the_list_that_handed_the_channel_to_this_identity() {
        let b = Keys::generate();
        let b_key = b.public_key().to_hex();
        let kept = "cd".repeat(32);
        let owner = "ef".repeat(32);
        let channel = Uuid::new_v4().to_string();
        let community = Uuid::new_v4().to_string();
        let next = Keys::generate().public_key().to_hex();
        // The previous authority A (a handoff) or the creator (an upgrade)
        // signs the list that names B.
        for previous in ["handoff", "upgrade"] {
            for hand_off in [None, Some("none".to_owned()), Some(next.clone())] {
                let signer = Keys::generate();
                let signer_key = signer.public_key().to_hex();
                let list = list_of(
                    &signer,
                    &channel,
                    100,
                    &[
                        json!(["P", signer_key]),
                        json!(["community", community]),
                        json!(["membership_authority", b_key]),
                        json!(["p", owner, "", "owner"]),
                        json!(["p", kept, "", "member"]),
                    ],
                );
                let (url, fake) = relay(Fake {
                    metadata: vec![metadata(
                        &channel,
                        &signer_key,
                        Some(&b_key),
                        Some(&community),
                    )],
                    lists: vec![list],
                    ..Fake::default()
                })
                .await;
                let mut args = publish_args(&channel);
                args.from_current = true;
                args.hand_off = hand_off.clone();
                cmd_publish(&client(&url, &b), args)
                    .await
                    .unwrap_or_else(|e| panic!("{previous}, hand_off {hand_off:?}: {e:?}"));
                let sent = fake.lock().unwrap().submitted.clone();
                assert_eq!(sent.len(), 1);
                let members: BTreeSet<Vec<String>> =
                    tags(&sent[0]).into_iter().filter(|t| t[0] == "p").collect();
                assert!(members.contains(&strings(&["p", &kept, "", "member"])));
            }
        }
    }

    /// Requests are settled by the decisions that name them, looked up by the
    /// ids just read, not by the latest decisions of the channel: with X then
    /// Y requested, and Y declined before X, a one-request page reads Y and
    /// finds Y's decision, though X's is the newest decision.
    /// Mutation: read the latest `limit` decisions again (no `#e` ids) → Y is
    /// reported pending (RED).
    #[tokio::test]
    async fn decisions_are_looked_up_by_the_request_ids_read() {
        let (me, requester) = (Keys::generate(), Keys::generate());
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let x = tests_signed(&requester, 9021, &[&["h", &channel]]);
        let mut y = tests_signed(
            &requester,
            9021,
            &[&["h", &channel], &["content-marker", "y"]],
        );
        y["created_at"] = json!(x["created_at"].as_u64().unwrap() + 5);
        let decision = |request: &Value, at: u64| {
            let mut event = tests_signed(
                &me,
                9023,
                &[
                    &["h", &channel],
                    &["e", request["id"].as_str().unwrap(), "", "request"],
                    &["p", &requester.public_key().to_hex(), "", "declined"],
                ],
            );
            event["created_at"] = json!(at);
            event
        };
        // Newest first, as the relay serves: Y's decision came first, X's last.
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests: vec![y.clone(), x.clone()],
            decisions: vec![decision(&x, 20), decision(&y, 10)],
            ..Fake::default()
        })
        .await;
        let out = list_requests_output(&client(&url, &me), &channel, Some(1)).await;
        assert_eq!(out, json!([]), "Y is settled: {out}");
    }

    /// A request of this identity's own is settled like anyone's: the decisions
    /// are looked up by id for every request returned, so an add this authority
    /// made and then declined is not listed, also where it reads the channel's
    /// requests only through the relay's pending-only scope. Another key's
    /// pending request is still listed.
    /// Mutation: skip the decision lookup in that scope (as before) → the
    /// declined add is listed (RED).
    #[tokio::test]
    async fn a_request_of_its_own_that_was_declined_is_not_listed() {
        let (me, other) = (Keys::generate(), Keys::generate());
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let target = Keys::generate().public_key().to_hex();
        let own = tests_signed(
            &me,
            9000,
            &[&["h", &channel], &["p", &target, "", "member"]],
        );
        let theirs = tests_signed(&other, 9021, &[&["h", &channel]]);
        let declined = tests_signed(
            &me,
            9023,
            &[
                &["h", &channel],
                &["e", own["id"].as_str().unwrap(), "", "request"],
                &["p", &target, "", "declined"],
            ],
        );
        let mut private = metadata(&channel, &my_key, Some(&my_key), None);
        private["tags"]
            .as_array_mut()
            .unwrap()
            .push(json!(["private"]));
        let (url, _) = relay(Fake {
            metadata: vec![private],
            requests: vec![own.clone(), theirs.clone()],
            decisions: vec![declined],
            ..Fake::default()
        })
        .await;
        let out = list_requests_output(&client(&url, &me), &channel, None).await;
        assert_eq!(out.as_array().map(Vec::len), Some(1), "{out}");
        assert_eq!(out[0]["request_id"], theirs["id"]);
        assert_eq!(out[0]["pending_confirmed"], json!(true));
    }

    /// An owner adds someone to an ordinary channel, then upgrades the channel
    /// to itself. The add was applied directly, so it has no pending row, yet
    /// the relay serves an authority its own requests, decided or not. The
    /// listing does not call it pending (`pending_confirmed: false`: a decision
    /// on it is refused), while a request someone else made, which the relay
    /// serves the authority only while pending, is confirmed.
    /// Mutation: confirm every row when the relay answered as the authority →
    /// the add made before the upgrade is `true` (RED).
    #[tokio::test]
    async fn an_add_made_before_an_upgrade_to_self_is_not_confirmed_pending() {
        let (me, requester) = (Keys::generate(), Keys::generate());
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let target = Keys::generate().public_key().to_hex();
        let before_upgrade = tests_signed(
            &me,
            9000,
            &[&["h", &channel], &["p", &target, "", "member"]],
        );
        let join = tests_signed(&requester, 9021, &[&["h", &channel]]);
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests: vec![before_upgrade.clone(), join.clone()],
            ..Fake::default()
        })
        .await;
        let out = list_requests_output(&client(&url, &me), &channel, None).await;
        let row = |id: &Value| {
            out.as_array()
                .unwrap()
                .iter()
                .find(|row| row["request_id"] == *id)
                .unwrap_or_else(|| panic!("{id} not listed: {out}"))
                .clone()
        };
        assert_eq!(
            row(&before_upgrade["id"])["pending_confirmed"],
            json!(false)
        );
        assert_eq!(row(&join["id"])["pending_confirmed"], json!(true));
    }

    /// A join was applied before the owner upgraded the channel to itself. A
    /// replica still serves the page from before the upgrade, which holds that
    /// join, while the writer's metadata already names the owner as authority;
    /// paired, they would confirm a request that was never pending and cannot
    /// be decided. The listing reads the authority and then the request page,
    /// both from the writer, so the page is the pending-only one and the join is
    /// not listed. Its own pre-upgrade add stays unconfirmed.
    /// Mutation: read the request page without `consistency: strong` → the
    /// replica's page confirms the applied join (RED); read the page before the
    /// authority → the order assertion is RED.
    #[tokio::test]
    async fn a_page_from_before_an_upgrade_never_confirms_a_join_the_relay_applied() {
        let (me, applied) = (Keys::generate(), Keys::generate());
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let target = Keys::generate().public_key().to_hex();
        let own_add = tests_signed(
            &me,
            9000,
            &[&["h", &channel], &["p", &target, "", "member"]],
        );
        let applied_join = tests_signed(&applied, 9021, &[&["h", &channel]]);
        let pending_join = tests_signed(&Keys::generate(), 9021, &[&["h", &channel]]);
        let (url, shared) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            // The replica's page: an ordinary channel's, with the applied join.
            stale_requests: Some(vec![
                own_add.clone(),
                applied_join.clone(),
                pending_join.clone(),
            ]),
            // The writer's: the owner's own requests and what is pending.
            requests: vec![own_add.clone(), pending_join.clone()],
            ..Fake::default()
        })
        .await;
        let out = list_requests_output(&client(&url, &me), &channel, None).await;
        let ids: Vec<&Value> = out
            .as_array()
            .unwrap()
            .iter()
            .map(|row| &row["request_id"])
            .collect();
        assert!(!ids.contains(&&applied_join["id"]), "{out}");
        for row in out.as_array().unwrap() {
            let own = row["request_id"] == own_add["id"];
            assert_eq!(row["pending_confirmed"], json!(!own), "{row}");
        }
        let queries = shared.lock().unwrap().queries.clone();
        let position = |kind: u64| {
            queries
                .iter()
                .position(|q| q["kinds"][0].as_u64() == Some(kind))
                .unwrap_or_else(|| panic!("no kind {kind} read: {queries:?}"))
        };
        assert!(position(39000) < position(9000), "{queries:?}");
        assert_eq!(queries[position(39000)]["consistency"], json!("strong"));
        assert_eq!(queries[position(9000)]["consistency"], json!("strong"));
    }

    /// An authority the relay admits only as the channel's named authority is
    /// refused decisions it did not sign (403 `not a relay member`), in an
    /// open channel too: the pending requests it just read are still listed,
    /// and its own decisions still settle. A different failure is not hidden.
    /// Mutation: let the 403 propagate → the listing fails (RED).
    #[tokio::test]
    async fn a_restricted_decision_read_does_not_discard_the_pending_requests() {
        let (me, requester) = (Keys::generate(), Keys::generate());
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let open = tests_signed(&requester, 9021, &[&["h", &channel]]);
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests: vec![open.clone()],
            decisions_restricted: true,
            ..Fake::default()
        })
        .await;
        let out = list_requests_output(&client(&url, &me), &channel, None).await;
        assert_eq!(out.as_array().map(Vec::len), Some(1), "{out}");
        assert_eq!(out[0]["request_id"], open["id"]);
        // The relay answered as the channel's authority, whether or not it
        // would show decisions: what it serves is its pending set.
        assert_eq!(out[0]["pending_confirmed"], json!(true));
    }

    async fn list_requests_output(client: &BuzzClient, channel: &str, limit: Option<u32>) -> Value {
        serde_json::to_value(
            collect_requests(client, parse_uuid(channel).unwrap(), limit)
                .await
                .expect("requests")
                .pending,
        )
        .unwrap()
    }

    /// `tests_signed` at `created_at`.
    fn tests_signed_at(keys: &Keys, kind: u16, tags: &[&[&str]], created_at: u64) -> Value {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
            .tags(
                tags.iter()
                    .map(|tag| nostr::Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign");
        serde_json::to_value(event).unwrap()
    }

    /// The ids `collected` lists, oldest first.
    fn listed(collected: &Collected) -> Vec<String> {
        collected
            .pending
            .iter()
            .map(|row| row.request_id.clone())
            .collect()
    }

    /// The authority's own requests, settled by its own decisions, are newer
    /// than the 500 a page holds and older pending request from someone else
    /// sits behind them. The listing pages back past what it filters out, so
    /// the older request is listed (confirmed: the relay served it to the
    /// authority).
    /// Mutation: read one page only → the older request is hidden (RED).
    #[tokio::test]
    async fn an_older_pending_request_behind_a_page_of_settled_ones_is_listed() {
        let (me, requester) = (Keys::generate(), Keys::generate());
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let base = 1_700_000_000u64;
        let older = tests_signed_at(&requester, 9021, &[&["h", &channel]], base);
        let mut requests = Vec::new();
        let mut decisions = Vec::new();
        for i in 0..(MAX_REQUESTS_READ as u64 + 20) {
            let own = tests_signed_at(&me, 9021, &[&["h", &channel]], base + 1000 + i);
            decisions.push(tests_signed_at(
                &me,
                9023,
                &[
                    &["h", &channel],
                    &["e", own["id"].as_str().unwrap(), "", "request"],
                ],
                base + 2000 + i,
            ));
            requests.push(own);
        }
        requests.push(older.clone());
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests,
            decisions,
            ..Fake::default()
        })
        .await;
        let collected = collect_requests(&client(&url, &me), parse_uuid(&channel).unwrap(), None)
            .await
            .expect("requests");
        assert_eq!(listed(&collected), vec![older["id"].as_str().unwrap()]);
        assert!(collected.pending[0].pending_confirmed);
        assert_eq!(collected.incomplete, None);
    }

    /// `until` is inclusive, so the events a page ended on come again with the
    /// next one: each is listed once, and one that shares the boundary second
    /// but did not fit the first page is not lost.
    /// Mutation: keep the repeated events → the boundary event is listed twice
    /// (RED); page with `until` one second earlier → the event that shares the
    /// boundary second and missed the first page is lost (RED).
    #[tokio::test]
    async fn a_boundary_second_shared_by_two_pages_lists_each_request_once() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let joins: Vec<Value> = [110u64, 109, 108, 107, 106, 106, 105]
            .iter()
            .map(|at| tests_signed_at(&Keys::generate(), 9021, &[&["h", &channel]], *at))
            .collect();
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests: joins.clone(),
            ..Fake::default()
        })
        .await;
        let collected = collect_requests_paged(
            &client(&url, &me),
            parse_uuid(&channel).unwrap(),
            None,
            Paging {
                page: 5,
                max_pages: 20,
            },
        )
        .await
        .expect("requests");
        let mut expected: Vec<String> = joins
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_owned())
            .collect();
        expected.sort();
        let mut got = listed(&collected);
        got.sort();
        assert_eq!(got, expected, "each once, none lost");
        assert_eq!(collected.incomplete, None);
    }

    /// A read that hits the page cap, or a page that cannot be paged past, says
    /// so, instead of implying nothing else is pending; one that reaches the
    /// channel's oldest does not.
    /// Mutation: drop the cap's `incomplete` → the capped read looks complete
    /// (RED); print a bare list when complete → the shape assertions are RED; drop the same-second flag → a page that cannot be paged past ends as
    /// if complete (RED).
    #[tokio::test]
    async fn a_listing_that_stops_short_says_so() {
        let me = Keys::generate();
        let my_key = me.public_key().to_hex();
        let channel = Uuid::new_v4().to_string();
        let ten: Vec<Value> = (0..10u64)
            .map(|i| tests_signed_at(&Keys::generate(), 9021, &[&["h", &channel]], 100 + i))
            .collect();
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests: ten.clone(),
            ..Fake::default()
        })
        .await;
        let read = |paging: Paging| {
            let client = client(&url, &me);
            let channel = parse_uuid(&channel).unwrap();
            async move {
                collect_requests_paged(&client, channel, None, paging)
                    .await
                    .expect("requests")
            }
        };
        // Cut by the cap: three pages of two, each repeating the event the one
        // before ended on, read four of the ten.
        let capped = read(Paging {
            page: 2,
            max_pages: 3,
        })
        .await;
        assert_eq!(capped.pending.len(), 4);
        assert_eq!(capped.incomplete, Some(Incomplete { reason: "page_cap" }));
        assert_eq!((capped.pages_read, capped.events_read), (3, 4));
        // One shape either way: the same keys, `reason` only on a partial read.
        let shown = capped.to_json();
        assert_eq!(shown["complete"], json!(false));
        assert_eq!(shown["reason"], json!("page_cap"));
        assert_eq!(shown["pages_read"], json!(3));
        assert_eq!(shown["events_read"], json!(4));
        assert_eq!(shown["requests"].as_array().map(Vec::len), Some(4));
        // Room enough: the whole channel, no flag.
        let whole = read(Paging {
            page: 2,
            max_pages: 20,
        })
        .await;
        assert_eq!(whole.pending.len(), 10);
        assert_eq!(whole.incomplete, None);
        let shown = whole.to_json();
        assert_eq!(shown["complete"], json!(true));
        assert!(shown.get("reason").is_none(), "{shown}");
        assert_eq!(shown["events_read"], json!(10));
        assert_eq!(shown["requests"].as_array().map(Vec::len), Some(10));

        // A whole page of one second cannot be paged past.
        let (url, _) = relay(Fake {
            metadata: vec![metadata(&channel, &my_key, Some(&my_key), None)],
            requests: (0..4)
                .map(|_| tests_signed_at(&Keys::generate(), 9021, &[&["h", &channel]], 100))
                .collect(),
            ..Fake::default()
        })
        .await;
        let stuck = collect_requests_paged(
            &client(&url, &me),
            parse_uuid(&channel).unwrap(),
            None,
            Paging {
                page: 3,
                max_pages: 20,
            },
        )
        .await
        .expect("requests");
        assert_eq!(stuck.pending.len(), 3);
        assert_eq!(
            stuck.incomplete.as_ref().map(|i| i.reason),
            Some("same_second")
        );
    }

    /// A create that was accepted but whose confirmation read fails is not a
    /// failed create: the answer is final (not retryable), names the accepted
    /// channel and says what to check, so a retry doesn't make a second
    /// private channel.
    /// Mutation: propagate the read error as it is → it is the retryable
    /// relay error, with no channel id (RED).
    #[tokio::test]
    async fn a_failed_confirmation_read_names_the_accepted_channel_and_is_final() {
        let me = Keys::generate();
        let (url, _) = relay(Fake {
            metadata_fails: true,
            ..Fake::default()
        })
        .await;
        let channel = Uuid::new_v4();
        let authority = Keys::generate().public_key().to_hex();
        let error = confirm_created(&client(&url, &me), channel, &authority)
            .await
            .expect_err("the read fails");
        assert!(
            matches!(&error, CliError::Other(message)
                if message.contains(&channel.to_string()) && message.contains("do not repeat the create")),
            "{error:?}"
        );
        assert!(!crate::error::is_retryable_error(&error));
    }

    fn tests_signed(keys: &Keys, kind: u16, tags: &[&[&str]]) -> Value {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
            .tags(
                tags.iter()
                    .map(|tag| nostr::Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(keys)
            .expect("sign");
        serde_json::to_value(event).expect("json")
    }
}
