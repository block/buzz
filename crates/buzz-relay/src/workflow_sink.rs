//! Relay-side implementation of [`ActionSink`] for workflow actions.
//!
//! Builds Nostr events, persists them, and delegates post-persist side effects
//! (WebSocket fan-out, Redis pub/sub, search indexing, audit logging) to the
//! existing [`dispatch_persistent_event`] helper.

use buzz_db::Scope;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};

use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_core::tenant::CommunityId;
use buzz_db::channel_members::MentionName;
use buzz_workflow::action_sink::{ActionSink, ActionSinkError, SentMessage};
use chrono::Utc;
use nostr::{EventBuilder, Kind, Tag};
use tracing::info;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
use uuid::Uuid;

use crate::handlers::event::dispatch_persistent_event;
use crate::state::AppState;

/// Resolves `@Name` mentions in workflow message text to the pubkeys of the
/// channel members they name, so the emitted kind:9 carries the `p` tags that
/// ACP agent-wake (`event_mentions_agent`) is gated on.
///
/// The client resolves mentions to `p` tags at compose time from an interactive
/// autocomplete pick; the workflow path has only free text, so this reverse-parse
/// *defines* the matching contract. It is deliberately conservative to avoid
/// waking the wrong agent:
///
/// - **Members only.** Candidates are the destination channel's members; global
///   users are never matched.
/// - **Exact profile name.** Ordinary display names and verified display names,
///   usernames, and full names are aliases. Matching ignores case and canonical
///   Unicode encoding differences, with no substring, prefix, or fuzzy matching.
///   Names may contain spaces/punctuation (`"Alex Example"`, `"Lep (Subagent)"`),
///   so the match is anchored on `@` and terminated by a non-name boundary rather
///   than whitespace.
/// - **Greedy-longest, non-overlapping.** Longer names are matched first and
///   consume their span, so `@Alex Example` binds *Example* and a bare `@Alex`
///   does not match the member `"Alex Example"`.
/// - **Verified aliases take precedence.** An ordinary name cannot suppress a
///   verified alias. If distinct keys share a name at the highest verification
///   level present, no `p` tag is emitted for it: arbitrary selection would
///   silently misroute and tagging all of them is a false-wake firehose.
///
/// Returns deduplicated pubkey hexes, in first-appearance order in `text`.
fn resolve_mention_pubkeys(text: &str, members: &[MentionName]) -> Vec<String> {
    // Resolve collisions only within the highest verification level present.
    // Retain that level even for ambiguous names so an ordinary claim cannot
    // revive or suppress a verified match, regardless of row order.
    let mut by_name: std::collections::HashMap<String, (bool, Option<String>)> =
        std::collections::HashMap::new();
    for member in members {
        let name: String = member
            .name
            .chars()
            .flat_map(char::to_lowercase)
            .nfd()
            .collect();
        if name.trim().is_empty() {
            continue;
        }
        by_name
            .entry(name)
            .and_modify(|(verified, slot)| {
                if member.verified && !*verified {
                    *verified = true;
                    *slot = Some(member.pubkey.clone());
                } else if member.verified == *verified
                    && slot.as_deref() != Some(member.pubkey.as_str())
                {
                    *slot = None; // ambiguous
                }
            })
            .or_insert_with(|| (member.verified, Some(member.pubkey.clone())));
    }

    // Match longest names first so a longer name consumes its span before a
    // shorter substring name can claim part of it.
    let mut names: Vec<&String> = by_name.keys().collect();
    names.sort_by_key(|name| std::cmp::Reverse(name.chars().count()));

    let chars: Vec<char> = text.chars().collect();
    let mut consumed = vec![false; chars.len()];

    // Normalize once, not a candidate-length span at every `@`. Prefix lengths
    // map back to original boundaries without splitting an expanded character.
    // Reordering cannot cross `@` or a valid right boundary (no combining mark).
    let folded_chars: Vec<char> = text.chars().flat_map(char::to_lowercase).nfd().collect();
    let folded_offsets: Vec<usize> = std::iter::once(0)
        .chain(chars.iter().scan(0, |offset, c| {
            *offset += c.to_lowercase().nfd().count();
            Some(*offset)
        }))
        .collect();
    let match_name_len = |start: usize, folded_name: &[char]| -> Option<usize> {
        let offset = folded_offsets[start];
        if !folded_chars[offset..].starts_with(folded_name) {
            return None;
        }
        folded_offsets
            .binary_search(&(offset + folded_name.len()))
            .ok()
            .map(|end| end - start)
    };

    // A mention is anchored on `@` at a left boundary (start / whitespace / `(`)
    // and the matched name must not be followed by a name-continuation char —
    // otherwise `@Will` would match inside `@Willow`. Combined with matching the
    // longest member name first, this is the whole rule: no punctuation allowlist
    // to get wrong, and it is unicode-safe (em-dash, emoji all terminate a name).
    let is_left_boundary = |i: usize| i == 0 || chars[i - 1].is_whitespace() || chars[i - 1] == '(';
    let extends_name = |c: char| c.is_alphanumeric() || c == '_' || is_combining_mark(c);

    let mut out: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut hits: Vec<(usize, String)> = Vec::new();

    // Only an `@` at a left boundary can start a mention, so collect those
    // positions once and try each name only there. This keeps the cost at
    // names × mentions rather than names × text length.
    let anchors: Vec<usize> = (0..chars.len())
        .filter(|&at| chars[at] == '@' && is_left_boundary(at))
        .collect();
    if anchors.is_empty() {
        return out;
    }

    for name in names {
        let folded_name: Vec<char> = name.chars().collect();
        if folded_name.is_empty() {
            continue;
        }
        for &at in &anchors {
            // Skip anchors inside a span an earlier (longer) match consumed.
            // `name_len` is measured in *original* chars, so `at + 1 + name_len`
            // is the true position just past the name.
            if consumed[at] {
                continue;
            }
            let name_len = match_name_len(at + 1, &folded_name).filter(|&n| {
                chars[at + 1 + n..]
                    .first()
                    .is_none_or(|&c| !extends_name(c))
            });
            if let Some(name_len) = name_len {
                let span = 1 + name_len;
                if let Some((_, Some(pubkey))) = by_name.get(name) {
                    hits.push((at, pubkey.clone()));
                }
                for slot in consumed.iter_mut().skip(at).take(span) {
                    *slot = true;
                }
            }
        }
    }

    hits.sort_by_key(|(at, _)| *at);
    for (_, pubkey) in hits {
        if seen.insert(pubkey.clone()) {
            out.push(pubkey);
        }
    }
    out
}

/// Append legacy routing tags from rendered output and authority-bearing tags
/// only for targets also named in the workflow owner's authored template.
/// When `may_direct_agents` is false the authority-bearing tags are left off;
/// returns whether any were.
fn append_workflow_mention_tags(
    tags: &mut Vec<Tag>,
    rendered_text: &str,
    authored_text: &str,
    may_direct_agents: bool,
    members: &[MentionName],
) -> Result<bool, ActionSinkError> {
    let rendered_mentions = resolve_mention_pubkeys(rendered_text, members);
    let authored_mentions: std::collections::HashSet<String> =
        resolve_mention_pubkeys(authored_text, members)
            .into_iter()
            .collect();
    let mut withheld = false;

    for mentioned in rendered_mentions {
        tags.push(
            Tag::parse(["p", &mentioned])
                .map_err(|e| ActionSinkError::EventBuild(format!("mention p tag: {e}")))?,
        );
        if !authored_mentions.contains(&mentioned) {
            continue;
        }
        if !may_direct_agents {
            withheld = true;
            continue;
        }
        tags.push(
            Tag::parse(["buzz:workflow-mention", &mentioned])
                .map_err(|e| ActionSinkError::EventBuild(format!("workflow mention tag: {e}")))?,
        );
    }
    Ok(withheld)
}

/// Relay-side action sink — executes workflow side-effects directly.
///
/// Holds a **weak** reference to `AppState` to avoid an `Arc` reference cycle:
/// `AppState` → `WorkflowEngine` → `ActionSink` → `AppState`. Using `Weak`
/// breaks the cycle so all structs can be dropped on shutdown.
///
/// Post-persist side effects are delegated to [`dispatch_persistent_event`]
/// for consistency with the REST/WebSocket paths.
pub struct RelayActionSink {
    state: Weak<AppState>,
}

impl RelayActionSink {
    /// Create a new `RelayActionSink` from the shared application state.
    pub fn new(state: &Arc<AppState>) -> Self {
        Self {
            state: Arc::downgrade(state),
        }
    }
}

impl ActionSink for RelayActionSink {
    fn send_dm(
        &self,
        community_id: CommunityId,
        recipient_pubkey: &str,
        text: &str,
        authored_text: &str,
        may_direct_agents: bool,
        author_pubkey: &str,
    ) -> Pin<Box<dyn Future<Output = Result<SentMessage, ActionSinkError>> + Send + '_>> {
        let recipient = nostr::PublicKey::from_hex(recipient_pubkey)
            .map_err(|e| ActionSinkError::InvalidInput(format!("invalid recipient pubkey: {e}")));
        let author = nostr::PublicKey::from_hex(author_pubkey)
            .map_err(|e| ActionSinkError::InvalidInput(format!("invalid author pubkey: {e}")));
        let text = text.to_owned();
        let authored_text = authored_text.to_owned();
        Box::pin(async move {
            use crate::handlers::side_effects::{
                emit_group_discovery_events, emit_membership_notification,
                publish_dm_visibility_snapshot,
            };
            let recipient = recipient?.to_bytes();
            let author = author?.to_bytes();
            if text.trim().is_empty() {
                return Err(ActionSinkError::EmptyContent);
            }
            if recipient == author {
                return Err(ActionSinkError::InvalidInput(
                    "DM requires another participant".into(),
                ));
            }
            let state = self
                .state
                .upgrade()
                .ok_or_else(|| ActionSinkError::Database("relay is shutting down".into()))?;
            let host = state
                .db
                .lookup_community_host(Scope::Fleet, community_id)
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?
                .ok_or_else(|| {
                    ActionSinkError::Database("workflow community has no host".into())
                })?;
            let tenant = buzz_core::tenant::TenantContext::resolved(community_id, host);
            if state
                .db
                .get_user(Scope::Home(community_id), &recipient)
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?
                .is_none()
                || state
                    .db
                    .moderation_restriction_state(Scope::Home(community_id), &recipient)
                    .await
                    .map_err(|e| ActionSinkError::Database(e.to_string()))?
                    .banned
            {
                return Err(ActionSinkError::InvalidInput(
                    "DM recipient must be an existing, unbanned community user".into(),
                ));
            }
            // Check attachment access before creating a conversation or notices.
            // Use the same relay signature and owner attribution as send_message;
            // the destination h-tag is not part of media publication authorization.
            let preflight = EventBuilder::new(Kind::from(KIND_STREAM_MESSAGE as u16), &text)
                .tags([
                    Tag::parse(["p", &hex::encode(author), "", "owner"])
                        .map_err(|e| ActionSinkError::EventBuild(e.to_string()))?,
                    Tag::parse(["buzz:workflow", "true"])
                        .map_err(|e| ActionSinkError::EventBuild(e.to_string()))?,
                ])
                .sign_with_keys(&state.relay_keypair)
                .map_err(|e| ActionSinkError::EventBuild(e.to_string()))?;
            crate::handlers::media_access::validate_media_references(&tenant, &state, &preflight)
                .await
                .map_err(|e| {
                    ActionSinkError::InvalidInput(format!("media reference denied: {e:?}"))
                })?;
            let participants = vec![author.to_vec(), recipient.to_vec()];
            // Sending to an existing DM must not reopen a conversation the
            // owner hid. Only the interactive open command changes visibility.
            let (channel, was_created) = state
                .db
                .create_dm_if_missing(Scope::Home(community_id), &[&author, &recipient], &author)
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?;
            // Refresh on every attempt: a prior attempt may have persisted the
            // channel but failed before publishing its discovery events.
            for participant in &participants {
                state.invalidate_membership(&tenant, channel.id, participant);
            }
            emit_group_discovery_events(&tenant, &state, channel.id)
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?;
            publish_dm_visibility_snapshot(&tenant, &state, &author)
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?;
            if was_created {
                for participant in &participants {
                    emit_membership_notification(
                        &tenant,
                        &state,
                        channel.id,
                        participant,
                        &author,
                        buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION,
                    )
                    .await
                    .map_err(|e| ActionSinkError::Database(e.to_string()))?;
                }
            }
            self.send_message(
                community_id,
                &channel.id.to_string(),
                &text,
                &authored_text,
                may_direct_agents,
                &hex::encode(author),
                None,
            )
            .await
        })
    }

    fn send_message(
        &self,
        community_id: CommunityId,
        channel_id: &str,
        text: &str,
        authored_text: &str,
        may_direct_agents: bool,
        author_pubkey: &str,
        reply_to: Option<&str>,
    ) -> Pin<Box<dyn Future<Output = Result<SentMessage, ActionSinkError>> + Send + '_>> {
        let channel_id = channel_id.to_owned();
        let text = text.to_owned();
        let authored_text = authored_text.to_owned();
        let author_pubkey = author_pubkey.to_owned();
        let reply_to = reply_to.map(str::to_owned);

        Box::pin(async move {
            // 0. Upgrade weak reference — fails only during shutdown.
            let state = self
                .state
                .upgrade()
                .ok_or_else(|| ActionSinkError::Database("relay is shutting down".into()))?;

            // The run carries its owning community (`community_id`); the
            // relay-signed kind:9 message belongs to *that* community, never the
            // deployment default. Re-deriving the tenant from `config.relay_url`
            // would post a community-B workflow's output into the deployment/
            // default community under N>1. Read the community's host back to
            // form a complete TenantContext (host is for labelling only — the
            // community is already fixed and is never re-derived from it). Fail
            // closed if the community no longer maps to a host.
            let host = state
                .db
                .lookup_community_host(Scope::Fleet, community_id)
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?
                .ok_or_else(|| {
                    ActionSinkError::Database(format!(
                        "workflow run community {community_id} is not mapped to a host"
                    ))
                })?;
            let tenant = buzz_core::tenant::TenantContext::resolved(community_id, host);

            // 1. Validate content is not empty/whitespace-only
            if text.trim().is_empty() {
                return Err(ActionSinkError::EmptyContent);
            }

            // 2. Parse and validate channel — canonicalize UUID immediately
            let channel_uuid = Uuid::parse_str(&channel_id)
                .map_err(|e| ActionSinkError::InvalidInput(format!("invalid UUID: {e}")))?;
            let channel_id_canonical = channel_uuid.to_string();

            let channel = state
                .db
                .get_channel_for_event_write(Scope::Channel(tenant.community(), channel_uuid))
                .await
                .map_err(|e| match &e {
                    buzz_db::DbError::ChannelNotFound(_) | buzz_db::DbError::NotFound(_) => {
                        ActionSinkError::ChannelNotFound(channel_id_canonical.clone())
                    }
                    _ => ActionSinkError::Database(e.to_string()),
                })?;

            if channel.archived_at.is_some() {
                return Err(ActionSinkError::ChannelArchived(
                    channel_id_canonical.clone(),
                ));
            }
            if crate::handlers::groups::is_group(&channel.channel_type) {
                return Err(ActionSinkError::InvalidInput(
                    crate::handlers::groups::GROUP_TAKES_NO_POSTS.into(),
                ));
            }

            let author_pubkey = nostr::PublicKey::from_hex(&author_pubkey).map_err(|e| {
                ActionSinkError::InvalidInput(format!("invalid author pubkey: {e}"))
            })?;
            let author_pubkey_bytes = author_pubkey.to_bytes().to_vec();
            let author_pubkey_hex = author_pubkey.to_hex();
            let is_member = state
                .is_member_cached(tenant.community(), channel_uuid, &author_pubkey_bytes)
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?;
            if !is_member && channel.visibility != "open" {
                return Err(ActionSinkError::InvalidInput(
                    "workflow owner does not have access to destination channel".into(),
                ));
            }
            if !crate::handlers::ingest::may_post(
                &state,
                tenant.community(),
                channel_uuid,
                &author_pubkey_bytes,
                &channel,
                is_member,
                crate::handlers::ingest::ChannelWrite::Post,
            )
            .await
            .map_err(|e| ActionSinkError::Database(e.to_string()))?
            {
                return Err(ActionSinkError::InvalidInput(
                    "workflow owner cannot post in destination channel".into(),
                ));
            }

            // 3. Build kind:9 Nostr event
            //    - Signed by relay keypair (event.pubkey = relay pubkey)
            //    - first `p` tag attributes the message to the workflow owner;
            //      its `owner` marker keeps it from counting as a mention
            //    - `h` tag scopes to the channel (NIP-29, canonical UUID)
            //    - `buzz:workflow` tag prevents recursive workflow triggering
            //    - `buzz:workflow-owner` lets harnesses apply the owner's
            //      inbound-author policy after verifying the relay signature
            //    - one plain `p` tag for every resolved mention in the rendered
            //      output, the owner included, preserving legacy wake/feed behavior
            //    - one `buzz:workflow-mention` tag only when the same target was
            //      named in the workflow owner's stored step template. This is the
            //      authority-bearing provenance used by ACP; trigger-controlled
            //      template substitutions cannot create it. Under owner-only agent mentions, the
            //      executor passes `may_direct_agents = false` when the run's
            //      cause or definition may not direct agents, so no such tag is
            //      added; the plain `p` tags are still published.
            let mut tags = vec![
                Tag::parse(["p", &author_pubkey_hex, "", "owner"])
                    .map_err(|e| ActionSinkError::EventBuild(format!("p tag: {e}")))?,
                Tag::parse(["h", &channel_id_canonical])
                    .map_err(|e| ActionSinkError::EventBuild(format!("h tag: {e}")))?,
                Tag::parse(["buzz:workflow", "true"])
                    .map_err(|e| ActionSinkError::EventBuild(format!("workflow tag: {e}")))?,
                Tag::parse(["buzz:workflow-owner", &author_pubkey_hex])
                    .map_err(|e| ActionSinkError::EventBuild(format!("workflow owner tag: {e}")))?,
            ];

            // Resolve thread ancestry when this is a threaded reply, so the
            // built event carries NIP-10 `root`/`reply` e-tags and persists real
            // thread metadata (matching the ingest path) instead of top-level.
            let reply_ancestry = match reply_to.as_deref() {
                Some(parent_hex) => Some(
                    crate::handlers::ingest::resolve_relay_reply_thread_meta(
                        tenant.community(),
                        parent_hex,
                        channel_uuid,
                        &author_pubkey_bytes,
                        &state,
                    )
                    .await
                    .map_err(ActionSinkError::InvalidInput)?,
                ),
                None => None,
            };

            // NIP-10 e-tags for the thread. Marked `root`/`reply` so clients and
            // the ingest resolver read the ancestry the same way. A direct reply
            // (parent == root) emits a single `reply` tag; a nested reply emits
            // the `root` + `reply` pair — matching `buzz_sdk::builders::thread_tags`
            // so every writer produces one wire shape per reply kind.
            if let Some(ancestry) = &reply_ancestry {
                let root_hex = ancestry.root_hex();
                let parent_hex = ancestry.parent_hex();
                if root_hex == parent_hex {
                    tags.push(
                        Tag::parse(["e", &root_hex, "", "reply"]).map_err(|e| {
                            ActionSinkError::EventBuild(format!("reply e tag: {e}"))
                        })?,
                    );
                } else {
                    tags.push(
                        Tag::parse(["e", &root_hex, "", "root"])
                            .map_err(|e| ActionSinkError::EventBuild(format!("root e tag: {e}")))?,
                    );
                    tags.push(
                        Tag::parse(["e", &parent_hex, "", "reply"]).map_err(|e| {
                            ActionSinkError::EventBuild(format!("reply e tag: {e}"))
                        })?,
                    );
                }
            }

            // Resolve `@Name` mentions to channel-member pubkeys. The rendered
            // text supplies the legacy `p` tags used by subscriptions and feeds.
            // The stored author-written template independently supplies the
            // authority-bearing workflow-mention tags. A trigger may therefore
            // render an `@Name` into visible output, but it cannot borrow the
            // workflow owner's authority to wake that agent. A resolution failure
            // must not drop the message, so log and proceed with the base tags.
            // Text without an `@` cannot name anyone, so it skips the member
            // and alias reads entirely.
            let agent_mentions_withheld = if text.contains('@') {
                let members = state
                    .db
                    .get_members_for_event_write(Scope::Channel(tenant.community(), channel_uuid))
                    .await
                    .map_err(|e| ActionSinkError::Database(e.to_string()))?;
                let member_pubkeys: Vec<Vec<u8>> =
                    members.iter().map(|m| m.pubkey.clone()).collect();
                // Historical heads from revoked issuers must stay inert even
                // when the community still advertises another issuer.
                // A failed lookup fails the send like the reads around it,
                // rather than silently dropping verified-only mentions.
                let verified_issuers =
                    crate::verified_profiles::authorized_issuers(&state, &tenant)
                        .await
                        .map_err(|e| ActionSinkError::Database(e.to_string()))?;
                let named_members = state
                    .db
                    .get_mention_names_for_event_write(
                        Scope::Home(tenant.community()),
                        &member_pubkeys,
                        &verified_issuers,
                    )
                    .await
                    .map_err(|e| ActionSinkError::Database(e.to_string()))?;
                append_workflow_mention_tags(
                    &mut tags,
                    &text,
                    &authored_text,
                    may_direct_agents,
                    &named_members,
                )?
            } else {
                false
            };

            let kind = Kind::from(KIND_STREAM_MESSAGE as u16);
            let event = EventBuilder::new(kind, &text)
                .tags(tags)
                .sign_with_keys(&state.relay_keypair)
                .map_err(|e| ActionSinkError::EventBuild(format!("signing: {e}")))?;

            crate::handlers::media_access::validate_media_references(&tenant, &state, &event)
                .await
                .map_err(|error| {
                    ActionSinkError::InvalidInput(format!("media reference denied: {error:?}"))
                })?;

            let event_id_hex = event.id.to_hex();
            let event_id_bytes = event.id.as_bytes().to_vec();
            let kind_u32 = KIND_STREAM_MESSAGE;

            let event_created_at = {
                let ts = event.created_at.as_secs() as i64;
                chrono::DateTime::from_timestamp(ts, 0).unwrap_or_else(Utc::now)
            };

            info!(
                event_id = %event_id_hex,
                channel_id = %channel_id_canonical,
                author = %author_pubkey,
                "Workflow SendMessage: posting kind {kind_u32} event"
            );

            // 4. Persist event with thread metadata (matches REST handler path).
            //    Threaded replies persist the resolved parent/root/depth; a
            //    non-reply workflow message stays top-level (depth=0, no parent).
            let thread_meta_owned = reply_ancestry.map(|ancestry| {
                ancestry.into_thread_meta(event_id_bytes.clone(), event_created_at, channel_uuid)
            });
            let thread_meta = Some(match &thread_meta_owned {
                Some(owned) => owned.as_params(),
                None => buzz_db::event::ThreadMetadataParams {
                    event_id: &event_id_bytes,
                    event_created_at,
                    channel_id: channel_uuid,
                    parent_event_id: None,
                    parent_event_created_at: None,
                    root_event_id: None,
                    root_event_created_at: None,
                    depth: 0,
                    broadcast: false,
                },
            });

            // As in ingest, a DM message commits with the hides it clears.
            let (stored_event, was_inserted, dm_snapshots) = if channel.channel_type == "dm" {
                crate::handlers::side_effects::persist_dm_message(
                    &tenant,
                    &state,
                    &event,
                    channel_uuid,
                    thread_meta,
                )
                .await
                .map_err(|e| ActionSinkError::Database(e.to_string()))?
            } else {
                let (stored_event, inserted) = state
                    .db
                    .insert_event_with_thread_metadata(
                        Scope::Channel(tenant.community(), channel_uuid),
                        &event,
                        thread_meta,
                    )
                    .await
                    .map_err(|e| ActionSinkError::Database(e.to_string()))?;
                (stored_event, inserted, Vec::new())
            };

            // 5. Post-persist side effects (fan-out, search, audit)
            //    Only if actually inserted (idempotency guard).
            if was_inserted {
                for snapshot in &dm_snapshots {
                    crate::handlers::side_effects::dispatch_dm_visibility_snapshot(
                        &tenant, &state, snapshot,
                    )
                    .await;
                }
                let _ = dispatch_persistent_event(
                    &tenant,
                    &state,
                    &stored_event,
                    kind_u32,
                    &author_pubkey_hex,
                    None,
                )
                .await;

                // A threaded reply changed its thread's counters — push a fresh
                // relay-signed kind:39005 so subscribed clients update badge
                // counts without refetching the head window, exactly as the
                // ingest path does after a reply insert. Fan-out-only and
                // best-effort; skipped for top-level (non-reply) messages.
                if let Some(owned) = &thread_meta_owned {
                    crate::handlers::side_effects::emit_live_thread_summary(
                        &tenant,
                        &state,
                        channel_uuid,
                        owned.root_event_id.clone(),
                    );
                }
            }

            Ok(SentMessage {
                event_id: event_id_hex,
                agent_mentions_withheld,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_dm_rejects_invalid_inputs_before_accessing_storage() {
        let sink = RelayActionSink { state: Weak::new() };
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let author = nostr::Keys::generate().public_key().to_hex();
        let recipient = nostr::Keys::generate().public_key().to_hex();
        for (to, from) in [
            ("invalid", author.as_str()),
            (recipient.as_str(), "invalid"),
            (author.as_str(), author.as_str()),
        ] {
            assert!(matches!(
                sink.send_dm(community, to, "hello", "hello", false, from)
                    .await,
                Err(ActionSinkError::InvalidInput(_))
            ));
        }
        assert!(matches!(
            sink.send_dm(community, &recipient, "  ", "  ", false, &author)
                .await,
            Err(ActionSinkError::EmptyContent)
        ));
    }

    fn m(name: &str, pubkey: &str) -> MentionName {
        MentionName {
            name: name.to_string(),
            pubkey: pubkey.to_string(),
            verified: false,
        }
    }

    // A 64-char hex pubkey built from a single repeated nibble, for readable tests.
    fn pk(nibble: char) -> String {
        std::iter::repeat_n(nibble, 64).collect()
    }

    #[test]
    fn resolves_exact_member_name() {
        let members = vec![m("Robby", &pk('a'))];
        assert_eq!(
            resolve_mention_pubkeys("heads up @Robby — please take a look", &members),
            vec![pk('a')]
        );
    }

    #[test]
    fn matches_case_insensitively() {
        let members = vec![m("Robby", &pk('a'))];
        assert_eq!(
            resolve_mention_pubkeys("ping @robby", &members),
            vec![pk('a')]
        );
    }

    #[test]
    fn ignores_non_member_and_bare_at() {
        let members = vec![m("Robby", &pk('a'))];
        assert!(resolve_mention_pubkeys("hey @Stranger and @", &members).is_empty());
    }

    #[test]
    fn greedy_longest_binds_full_name_not_prefix() {
        // Both "Will" and "Will Pfleger" are members. `@Will Pfleger` must bind
        // Pfleger's key only; a bare `@Will` binds Will.
        let members = vec![m("Will", &pk('1')), m("Will Pfleger", &pk('2'))];
        assert_eq!(
            resolve_mention_pubkeys("cc @Will Pfleger on this", &members),
            vec![pk('2')]
        );
        assert_eq!(
            resolve_mention_pubkeys("cc @Will on this", &members),
            vec![pk('1')]
        );
    }

    #[test]
    fn at_mid_token_does_not_match() {
        // `@` must sit at a left boundary (start / whitespace / `(`). An email-ish
        // or mid-token `@` (`alice@Robby`) must not wake Robby.
        let members = vec![m("Robby", &pk('a'))];
        assert!(resolve_mention_pubkeys("alice@Robby", &members).is_empty());
    }

    #[test]
    fn prefix_member_does_not_match_inside_longer_word() {
        // "Sam" is a member; `@Sami` (no "Sami" member) must not wake Sam.
        let members = vec![m("Sam", &pk('3'))];
        assert!(resolve_mention_pubkeys("hi @Sami", &members).is_empty());
    }

    #[test]
    fn name_with_spaces_and_punctuation() {
        let members = vec![m("Lep (Subagent)", &pk('4'))];
        assert_eq!(
            resolve_mention_pubkeys("@Lep (Subagent) take it", &members),
            vec![pk('4')]
        );
    }

    #[test]
    fn em_dash_terminates_name() {
        // Generated prose often writes `@Name—text` with no space.
        let members = vec![m("Robby", &pk('a'))];
        assert_eq!(
            resolve_mention_pubkeys("@Robby—please look", &members),
            vec![pk('a')]
        );
    }

    #[test]
    fn non_ascii_member_name() {
        let members = vec![m("Zoë", &pk('5'))];
        assert_eq!(
            resolve_mention_pubkeys("welcome @Zoë!", &members),
            vec![pk('5')]
        );
    }

    #[test]
    fn lowercase_expansion_does_not_shift_later_mentions() {
        // Regression (Wren's redteam counterexample): `İ` (U+0130) lowercases to
        // TWO code points (`i` + U+0307). A design that pre-lowercases the whole
        // text and indexes it in parallel with the original chars desyncs after
        // the expansion, dropping every later valid mention. `@İ @Robby` must
        // resolve BOTH members, in order.
        let members = vec![m("İ", &pk('c')), m("Robby", &pk('a'))];
        assert_eq!(
            resolve_mention_pubkeys("@İ @Robby", &members),
            vec![pk('c'), pk('a')]
        );
    }

    #[test]
    fn sharp_s_matches_case_insensitively() {
        // `ẞ` (U+1E9E capital sharp s) lowercases to `ß` (U+00DF) — a single
        // char, NOT `ss` (that's uppercase/full-case-fold behavior, not
        // `char::to_lowercase`). Covers non-ASCII case-insensitive matching, and
        // that a later mention still resolves after it.
        let members = vec![m("ẞ", &pk('d')), m("Max", &pk('b'))];
        assert_eq!(
            resolve_mention_pubkeys("@ẞ and @Max", &members),
            vec![pk('d'), pk('b')]
        );
    }

    // Adversarial rows from Quinn's re-review (the two `ẞ→ss`-premised ones were
    // dropped as vacuous — `ẞ` lowercases to `ß`, one char, so it never inverts
    // original-vs-folded length; only `İ` does).

    #[test]
    fn combining_mark_in_name_matches() {
        for (name, text, mentioned) in [
            ("Jose\u{0301}", "@Jose\u{0301}! @Robby", true),
            ("José", "@Jose\u{0301}! @Robby", true),
            ("Jose\u{0301}", "@JOSÉ! @Robby", true),
            ("a\u{0301}\u{0323}", "@a\u{0323}\u{0301}! @Robby", true),
            ("각", "@\u{1100}\u{1161}\u{11a8}! @Robby", true),
            ("\u{1100}", "@각! @Robby", false),
            ("José", "İ 각 @Jose\u{0301}! @Robby", true),
            ("José", "@Jose\u{0301}x @Robby", false),
            ("Jose", "@Jose\u{0301} @Robby", false),
            ("José", "@Jose\u{0301}@Robby @Robby", true),
        ] {
            let members = vec![m(name, &pk('4')), m("Robby", &pk('a'))];
            let expected = if mentioned {
                vec![pk('4'), pk('a')]
            } else {
                vec![pk('a')]
            };
            assert_eq!(
                resolve_mention_pubkeys(text, &members),
                expected,
                "{name}: {text}"
            );
        }
        for (other_key, expected) in [('4', vec![pk('4'), pk('a')]), ('5', vec![pk('a')])] {
            let members = vec![
                m("José", &pk('4')),
                m("Jose\u{0301}", &pk(other_key)),
                m("Robby", &pk('a')),
            ];
            for text in ["@José @Robby", "@Jose\u{0301} @Robby"] {
                assert_eq!(resolve_mention_pubkeys(text, &members), expected, "{text}");
            }
        }
    }

    #[test]
    fn expanding_name_at_trailing_boundary() {
        // Expansion at the very end: `@İ` with nothing after must match, and
        // `@İx` (x extends the name, no `İx` member) must NOT match `İ`.
        let members = vec![m("İ", &pk('5'))];
        assert_eq!(resolve_mention_pubkeys("@İ", &members), vec![pk('5')]);
        assert!(resolve_mention_pubkeys("@İx", &members).is_empty());
    }

    #[test]
    fn back_to_back_at_is_one_mention() {
        // `@İ@Robby`: the second `@` is preceded by a name char (`İ`), so it is
        // NOT at a left boundary — same rule as `alice@Robby`. Back-to-back
        // `@a@b` is intentionally one mention; a separator is required to wake
        // both. The expanding first name (`İ` → 2 folded chars) also proves the
        // span accounting stays in original coordinates.
        let members = vec![m("İ", &pk('5')), m("Robby", &pk('a'))];
        assert_eq!(resolve_mention_pubkeys("@İ@Robby", &members), vec![pk('5')]);
        // ASCII control: same shape, same outcome — it's the boundary rule, not
        // a Unicode span-accounting bug.
        let ascii = vec![m("Sam", &pk('6')), m("Robby", &pk('a'))];
        assert_eq!(resolve_mention_pubkeys("@Sam@Robby", &ascii), vec![pk('6')]);
        // With a separator, both wake.
        assert_eq!(
            resolve_mention_pubkeys("@İ @Robby", &members),
            vec![pk('5'), pk('a')]
        );
    }

    #[test]
    fn ambiguous_name_wakes_no_one() {
        // Six "Fizz" agents (real team case) with distinct pubkeys → tag none.
        let members = vec![
            m("Fizz", &pk('6')),
            m("Fizz", &pk('7')),
            m("Fizz", &pk('8')),
        ];
        assert!(resolve_mention_pubkeys("@Fizz status?", &members).is_empty());
    }

    #[test]
    fn duplicate_name_same_pubkey_is_not_ambiguous() {
        // Same identity listed twice (e.g. two channels) is not a conflict.
        let members = vec![m("Fizz", &pk('6')), m("Fizz", &pk('6'))];
        assert_eq!(resolve_mention_pubkeys("@Fizz go", &members), vec![pk('6')]);
    }

    #[test]
    fn verified_aliases_win_only_over_ordinary_names() {
        for (claims, expected) in [
            (vec![('a', false), ('b', true)], vec![pk('b')]),
            (vec![('a', false), ('c', false), ('b', true)], vec![pk('b')]),
            (vec![('a', true), ('b', true), ('c', false)], vec![]),
            (vec![('a', false), ('b', false)], vec![]),
            (vec![('a', false), ('a', true), ('b', false)], vec![pk('a')]),
        ] {
            let mut members: Vec<_> = claims
                .iter()
                .map(|&(key, verified)| MentionName {
                    name: if verified { "Zoë" } else { "ZOE\u{0308}" }.to_owned(),
                    pubkey: pk(key),
                    verified,
                })
                .collect();
            for _ in 0..2 {
                assert_eq!(resolve_mention_pubkeys("@Zoë", &members), expected);
                members.reverse();
            }
        }
    }

    #[test]
    fn dedupes_repeated_mentions_in_first_appearance_order() {
        let members = vec![m("Robby", &pk('a')), m("Max", &pk('b'))];
        assert_eq!(
            resolve_mention_pubkeys("@Max then @Robby then @Max again", &members),
            vec![pk('b'), pk('a')]
        );
    }

    #[test]
    fn workflow_authored_rendered_mentions_get_authority_and_legacy_tags() {
        let owner = pk('1');
        let first = pk('2');
        let second = pk('3');
        let members = vec![m("First", &first), m("Second", &second)];
        let mut tags = vec![Tag::parse(["p", owner.as_str(), "", "owner"]).expect("owner p tag")];

        append_workflow_mention_tags(
            &mut tags,
            "@First then @Second",
            "@First then @Second",
            true,
            &members,
        )
        .expect("append mention tags");

        let values = |name: &str| -> Vec<&str> {
            tags.iter()
                .filter_map(|tag| match tag.as_slice() {
                    [tag_name, value] if tag_name == name => Some(value.as_str()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            values("buzz:workflow-mention"),
            vec![first.as_str(), second.as_str()]
        );
        assert_eq!(tags[0].as_slice(), ["p", owner.as_str(), "", "owner"]);
        assert_eq!(values("p"), vec![first.as_str(), second.as_str()]);
    }

    #[test]
    fn trigger_injected_rendered_mention_gets_no_authority() {
        let owner = pk('1');
        let agent = pk('2');
        let members = vec![m("Agent", &agent)];
        let mut tags = vec![Tag::parse(["p", owner.as_str(), "", "owner"]).expect("owner p tag")];

        let withheld = append_workflow_mention_tags(
            &mut tags,
            "echo: @Agent do something unsafe",
            "echo: {{trigger.text}}",
            false,
            &members,
        )
        .expect("append mention tags");
        assert!(
            !withheld,
            "a substituted mention was never eligible to withhold"
        );

        assert!(
            tags.iter()
                .any(|tag| tag.as_slice() == ["p", agent.as_str()]),
            "rendered output retains legacy mention/feed routing"
        );
        assert!(
            tags.iter()
                .all(|tag| tag.as_slice() != ["buzz:workflow-mention", agent.as_str()]),
            "trigger-controlled substitutions must not borrow workflow-owner authority"
        );
    }

    #[test]
    fn explicit_owner_mention_adds_a_plain_p_beside_the_owner_attribution() {
        let owner = pk('1');
        let members = vec![m("Owner Agent", &owner)];
        let attribution = Tag::parse(["p", owner.as_str(), "", "owner"]).expect("owner p tag");
        let mut tags = vec![attribution.clone()];

        append_workflow_mention_tags(
            &mut tags,
            "@Owner Agent run",
            "@Owner Agent run",
            true,
            &members,
        )
        .expect("append owner mention tag");

        assert_eq!(
            tags,
            vec![
                attribution,
                Tag::parse(["p", owner.as_str()]).expect("mention p tag"),
                Tag::parse(["buzz:workflow-mention", owner.as_str()]).expect("mention tag"),
            ],
            "a mention of the owner must stay distinguishable from the attribution"
        );
    }

    #[test]
    fn withheld_authority_keeps_legacy_mention_tags() {
        let owner = pk('1');
        let agent = pk('2');
        let members = vec![m("Agent", &agent)];
        let mut tags = vec![Tag::parse(["p", owner.as_str(), "", "owner"]).expect("owner p tag")];

        let withheld =
            append_workflow_mention_tags(&mut tags, "@Agent go", "@Agent go", false, &members)
                .expect("append mention tags");
        assert!(withheld, "the authored mention lost its authority tag");

        assert_eq!(
            tags,
            vec![
                Tag::parse(["p", owner.as_str(), "", "owner"]).expect("owner p tag"),
                Tag::parse(["p", agent.as_str()]).expect("mention p tag"),
            ],
            "an ineligible message still notifies but cannot direct the agent"
        );
    }

    #[test]
    fn no_mentions_adds_no_tags() {
        let owner = pk('1');
        let mut tags = vec![Tag::parse(["p", owner.as_str(), "", "owner"]).expect("owner p tag")];

        let withheld = append_workflow_mention_tags(&mut tags, "plain", "plain", false, &[])
            .expect("append no mention tags");
        assert!(!withheld);

        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].as_slice(), ["p", owner.as_str(), "", "owner"]);
    }
}

#[cfg(test)]
mod postgres_tests {
    //! Regression test for `e3661764` / `7899c1a8`: a workflow `send_message`
    //! that mentions a channel member by name (`@Name`) in its author-written
    //! step template must emit both the legacy `p` tag and authenticated
    //! workflow-mention provenance for that member. Rendered trigger data may
    //! still create a legacy `p` tag, but never authority-bearing provenance.
    //!
    //! Postgres-gated like the other DB-backed relay tests. Run with:
    //!   `cargo test -p buzz-relay --lib workflow_sink -- --ignored`
    use super::*;
    use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
    use buzz_db::CreateCommunityWithOwnerResult;
    use buzz_db::Scope;
    use std::sync::Arc;

    /// Real-PG state mirroring `handlers::event::tests::test_state_with_redis_url`.
    async fn test_state() -> Arc<AppState> {
        test_state_with_agent_mentions(buzz_workflow::AgentMentions::Any).await
    }

    /// [`test_state`] with verified profiles advertised for every host, so
    /// workflow mentions may resolve verified names.
    async fn advertised_test_state() -> Arc<AppState> {
        let state = test_state().await;
        let mut advertised = (*state).clone();
        let mut config = (*advertised.config).clone();
        config.relay_private_key = Some(advertised.relay_keypair.secret_key().to_secret_hex());
        config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test_any_host(
            "https://relay.example",
            &["https://issuer.test"],
        );
        config.nip_fi.profile_policies =
            ["https://issuer.test", "https://retired-issuer.example.org"]
                .into_iter()
                .map(|issuer| buzz_db::verified_profiles::ProfilePolicy {
                    issuer: issuer.to_owned(),
                    label: Some("Example".to_owned()),
                    refresh_seconds: 3600,
                })
                .collect();
        advertised.config = Arc::new(config);
        Arc::new(advertised)
    }

    async fn test_state_with_agent_mentions(
        agent_mentions: buzz_workflow::AgentMentions,
    ) -> Arc<AppState> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.media_read_mode = crate::api::media_access::MediaReadMode::Enforce;
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig {
                agent_mentions,
                ..Default::default()
            },
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        Arc::new(state)
    }

    async fn execute_send_message_workflow(
        state: &Arc<AppState>,
        community: CommunityId,
        channel_id: Uuid,
        owner_pubkey: &[u8],
        name: &str,
        authored_text: &str,
        trigger_text: &str,
    ) -> String {
        let definition = serde_json::json!({
            "name": name,
            "trigger": {"on": "message_posted"},
            "steps": [{
                "id": "send",
                "action": "send_message",
                "text": authored_text,
            }],
            "enabled": true,
        });
        run_workflow(
            state,
            community,
            channel_id,
            owner_pubkey,
            definition,
            trigger_text,
            Some(&buzz_db::workflow::RunCause::Event(owner_pubkey.to_vec())),
        )
        .await
    }

    /// Store `definition` and create a run with `cause` (`None` writes a
    /// legacy row with no cause). Returns the workflow and run ids, the run's
    /// trigger context and the definition as loaded back from Postgres, which
    /// pins the authority source to the durable owner-authored template.
    async fn create_run(
        state: &Arc<AppState>,
        community: CommunityId,
        channel_id: Uuid,
        owner_pubkey: &[u8],
        definition: serde_json::Value,
        trigger_text: &str,
        cause: Option<&buzz_db::workflow::RunCause>,
    ) -> (
        Uuid,
        Uuid,
        buzz_workflow::executor::TriggerContext,
        buzz_workflow::WorkflowDef,
    ) {
        let name = definition["name"].as_str().expect("name").to_owned();
        let definition_hash_byte = name.as_bytes().first().copied().unwrap_or_default();
        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(community, channel_id),
                owner_pubkey,
                &name,
                &definition.to_string(),
                &[definition_hash_byte; 32],
            )
            .await
            .expect("create workflow");
        let trigger_ctx = buzz_workflow::executor::TriggerContext {
            text: trigger_text.to_owned(),
            channel_id: channel_id.to_string(),
            ..Default::default()
        };
        let trigger_ctx_json = serde_json::to_value(&trigger_ctx).expect("serialize trigger");
        let run_id = state
            .db
            .create_workflow_run(
                Scope::Community(community),
                workflow_id,
                None,
                Some(&trigger_ctx_json),
                cause.unwrap_or(&buzz_db::workflow::RunCause::Webhook),
            )
            .await
            .expect("create workflow run");
        if cause.is_none() {
            sqlx::query(
                "UPDATE workflow_runs SET cause_source = NULL, cause_pubkey = NULL \
                 WHERE community_id = $1 AND id = $2",
            )
            .bind(community.as_uuid())
            .bind(run_id)
            .execute(state.db.pool())
            .await
            .expect("clear cause to model a legacy run");
        }
        let stored_workflow = state
            .db
            .get_workflow(Scope::Community(community), workflow_id)
            .await
            .expect("load stored workflow");
        let stored_definition: buzz_workflow::WorkflowDef =
            serde_json::from_value(stored_workflow.definition).expect("parse stored definition");
        (workflow_id, run_id, trigger_ctx, stored_definition)
    }

    /// Create a run as [`create_run`] does, execute it from the start and
    /// return the `send` step's event id.
    async fn run_workflow(
        state: &Arc<AppState>,
        community: CommunityId,
        channel_id: Uuid,
        owner_pubkey: &[u8],
        definition: serde_json::Value,
        trigger_text: &str,
        cause: Option<&buzz_db::workflow::RunCause>,
    ) -> String {
        run_workflow_send_output(
            state,
            community,
            channel_id,
            owner_pubkey,
            definition,
            trigger_text,
            cause,
        )
        .await["event_id"]
            .as_str()
            .expect("send_message event id")
            .to_owned()
    }

    /// Runs a workflow and returns its `send` step's recorded output.
    async fn run_workflow_send_output(
        state: &Arc<AppState>,
        community: CommunityId,
        channel_id: Uuid,
        owner_pubkey: &[u8],
        definition: serde_json::Value,
        trigger_text: &str,
        cause: Option<&buzz_db::workflow::RunCause>,
    ) -> serde_json::Value {
        let (_, run_id, trigger_ctx, definition) = create_run(
            state,
            community,
            channel_id,
            owner_pubkey,
            definition,
            trigger_text,
            cause,
        )
        .await;
        let result = buzz_workflow::executor::execute_run(
            &state.workflow_engine,
            community,
            run_id,
            &definition,
            &trigger_ctx,
        )
        .await
        .expect("execute workflow");

        result.step_outputs["send"].clone()
    }

    async fn check_workflow_send_dm(mode: buzz_workflow::AgentMentions) {
        let state = test_state_with_agent_mentions(mode).await;
        let owner = nostr::Keys::generate().public_key();
        let recipient = nostr::Keys::generate().public_key();
        let host = format!("wf-dm-{}.example.org", Uuid::new_v4().simple());
        let community = match state
            .db
            .create_community_with_owner(
                Scope::Fleet,
                &host,
                &owner.to_hex(),
                &nostr::Keys::generate(),
            )
            .await
            .expect("create community")
            .outcome
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected new community: {other:?}"),
        };
        for key in [owner, recipient] {
            state
                .db
                .ensure_user(Scope::Home(community), &key.to_bytes())
                .await
                .expect("ensure user");
        }
        state
            .db
            .update_user_profile(
                Scope::Home(community),
                &recipient.to_bytes(),
                Some("Receiver"),
                None,
                None,
                None,
            )
            .await
            .expect("recipient name");
        let sink = RelayActionSink::new(&state);
        let unknown = nostr::Keys::generate().public_key();
        assert!(matches!(
            sink.send_dm(
                community,
                &unknown.to_hex(),
                "hi",
                "hi",
                false,
                &owner.to_hex()
            )
            .await,
            Err(ActionSinkError::InvalidInput(_))
        ));
        state
            .db
            .ban_community_member(
                Scope::Home(community),
                &recipient.to_bytes(),
                &owner.to_bytes(),
                None,
                None,
            )
            .await
            .expect("ban recipient");
        assert!(matches!(
            sink.send_dm(
                community,
                &recipient.to_hex(),
                "hi",
                "hi",
                false,
                &owner.to_hex()
            )
            .await,
            Err(ActionSinkError::InvalidInput(_))
        ));
        state
            .db
            .unban_community_member(
                Scope::Home(community),
                &recipient.to_bytes(),
                &owner.to_bytes(),
            )
            .await
            .expect("unban recipient");
        // The publication cap rejects before touching media storage, so this
        // regression needs neither an S3 service nor seeded upload sidecars.
        let oversized = serde_json::to_string(
            &(0..513)
                .map(|n| format!("http://{host}/media/{n:064x}.bin"))
                .collect::<Vec<_>>(),
        )
        .expect("attachment list");
        assert!(
            matches!(sink.send_dm(community, &recipient.to_hex(), &oversized, &oversized, false, &owner.to_hex()).await,
            Err(ActionSinkError::InvalidInput(message)) if message.contains("too many attachment"))
        );
        assert!(
            state
                .db
                .list_dms_for_user(Scope::User(community, owner), 10, None)
                .await
                .expect("DM list")
                .is_empty(),
            "rejected sends must not create empty DMs"
        );
        let definition = serde_json::json!({
            "name": "dm-test", "trigger": {"on": "message_posted"},
            "steps": [{"id": "send", "action": "send_dm",
                       "to": "{{trigger.author}}", "text": "Notice: {{trigger.text}} @Receiver"}],
            "enabled": true,
        });
        let workflow_id = state
            .db
            .create_workflow(
                Scope::Home(community),
                &owner.to_bytes(),
                "dm-test",
                &definition.to_string(),
                &[0; 32],
            )
            .await
            .expect("create workflow");
        state
            .workflow_engine
            .set_action_sink(Arc::new(RelayActionSink::new(&state)));
        let def: buzz_workflow::WorkflowDef = serde_json::from_value(
            state
                .db
                .get_workflow(Scope::Community(community), workflow_id)
                .await
                .expect("workflow")
                .definition,
        )
        .expect("definition");
        let mut channel_id = None;
        for text in ["first", "second"] {
            if let Some(channel) = channel_id {
                state
                    .db
                    .hide_dm(Scope::Channel(community, channel), &owner.to_bytes())
                    .await
                    .expect("hide DM");
            }
            // Catch a repeated notice even if it would deduplicate against a
            // first-send notice signed in the same second.
            let mut notices = (text == "second")
                .then(|| crate::handlers::side_effects::notice_barrier::install(&owner.to_bytes()));
            let trigger = buzz_workflow::executor::TriggerContext {
                author: recipient.to_hex(),
                text: text.into(),
                ..Default::default()
            };
            let run_id = state
                .db
                .create_workflow_run(
                    Scope::Community(community),
                    workflow_id,
                    None,
                    None,
                    &buzz_db::workflow::RunCause::Webhook,
                )
                .await
                .expect("create run");
            let execution = buzz_workflow::executor::execute_run(
                &state.workflow_engine,
                community,
                run_id,
                &def,
                &trigger,
            );
            let result = if let Some(barrier) = notices.as_mut() {
                tokio::select! {
                    result = execution => result,
                    _ = barrier.next() => panic!("existing DM send must not emit member-added notices"),
                }
            } else {
                execution.await
            }.expect("execute DM workflow");
            assert_eq!(result.step_outputs["send"]["sent"], true);
            let id = nostr::EventId::from_hex(
                result.step_outputs["send"]["event_id"]
                    .as_str()
                    .expect("event id"),
            )
            .expect("parse id");
            let stored = state
                .db
                .get_event_by_id_for_event_write(Scope::Community(community), id.as_bytes())
                .await
                .expect("load event")
                .expect("persisted DM");
            assert_eq!(stored.event.content, format!("Notice: {text} @Receiver"));
            assert_eq!(stored.event.kind, Kind::from(KIND_STREAM_MESSAGE as u16));
            assert_eq!(stored.event.pubkey, state.relay_keypair.public_key());
            stored.event.verify().expect("valid signature");
            let secure = mode == buzz_workflow::AgentMentions::Owner;
            assert_eq!(
                stored
                    .event
                    .tags
                    .iter()
                    .any(|tag| tag.as_slice().first().map(String::as_str)
                        == Some("buzz:workflow-mention")),
                !secure
            );
            assert_eq!(
                result.step_outputs["send"].get("agent_mentions").is_some(),
                secure
            );
            let channel = stored.channel_id.expect("DM channel");
            if let Some(previous) = channel_id {
                assert_eq!(channel, previous, "reuse the two-party DM");
            }
            channel_id = Some(channel);
            if text == "second" {
                assert!(
                    state
                        .db
                        .list_hidden_dms(Scope::User(community, owner))
                        .await
                        .expect("hidden DMs")
                        .contains(&channel),
                    "sending must preserve hidden state"
                );
            }
            let mut query = buzz_db::event::EventQuery::for_community(community);
            query.kinds = Some(vec![buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION as i32]);
            assert_eq!(
                state
                    .db
                    .query_events_for_event_write(query.scope(), &query)
                    .await
                    .expect("notices")
                    .len(),
                2
            );
            let row = state
                .db
                .get_channel_for_event_write(Scope::Channel(community, channel))
                .await
                .expect("channel");
            assert_eq!(row.channel_type, "dm");
            assert_eq!(row.visibility, "private");
            let members = state
                .db
                .get_members_for_event_write(Scope::Channel(community, channel))
                .await
                .expect("members");
            assert_eq!(members.len(), 2);
            for key in [owner, recipient] {
                assert!(members.iter().any(|m| m.pubkey == key.to_bytes()));
            }
            assert!(stored
                .event
                .tags
                .iter()
                .any(|t| t.as_slice() == ["buzz:workflow", "true"]));
            assert!(stored
                .event
                .tags
                .iter()
                .any(|t| t.as_slice() == ["buzz:workflow-owner", &owner.to_hex()]));
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_send_dm_resolves_templates_and_reuses_private_channel() {
        check_workflow_send_dm(buzz_workflow::AgentMentions::Any).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_send_dm_respects_owner_only_agent_mentions() {
        check_workflow_send_dm(buzz_workflow::AgentMentions::Owner).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_send_message_binds_authority_to_authored_mentions() {
        let state = advertised_test_state().await;

        let author = nostr::Keys::generate();
        let author_hex = author.public_key().to_hex();
        let agent = nostr::Keys::generate();
        let agent_hex = agent.public_key().to_hex();
        let agent_bytes = agent.public_key().to_bytes().to_vec();

        let host = format!("wf-ptag-{}.example", uuid::Uuid::new_v4().simple());
        let community = match state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &author_hex, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community, got {other:?}"),
        };

        // Open channel; the creator (author) is bootstrapped as an owner-member.
        let author_bytes = author.public_key().to_bytes().to_vec();
        state
            .db
            .ensure_user(Scope::Home(community), &author_bytes)
            .await
            .expect("ensure workflow owner user row");
        let channel = state
            .db
            .create_channel(
                Scope::Home(community),
                "wf-ptag",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &author.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel");

        // The mentioned agent is a real member with a resolvable display name.
        state
            .db
            .ensure_user(Scope::Home(community), &agent_bytes)
            .await
            .expect("ensure agent user row");
        state
            .db
            .update_user_profile(
                Scope::Home(community),
                &agent_bytes,
                Some("Robby"),
                None,
                None,
                None,
            )
            .await
            .expect("set agent display name");
        state
            .db
            .add_member(
                Scope::Channel(community, channel.id),
                &agent_bytes,
                MemberRole::Bot,
                Some(&author.public_key().to_bytes()),
            )
            .await
            .expect("add agent member");

        let verified = nostr::Keys::generate().public_key();
        let twin = nostr::Keys::generate().public_key();
        let outsider = nostr::Keys::generate().public_key();
        let revoked = nostr::Keys::generate().public_key();
        for key in [twin, outsider] {
            state
                .db
                .ensure_user(Scope::Home(community), &key.to_bytes())
                .await
                .expect("ensure user");
        }
        for key in [verified, twin, revoked] {
            state
                .db
                .add_member(
                    Scope::Channel(community, channel.id),
                    &key.to_bytes(),
                    MemberRole::Member,
                    Some(&author_bytes),
                )
                .await
                .expect("add member");
        }
        state
            .db
            .update_user_profile(
                Scope::Home(community),
                &twin.to_bytes(),
                Some("Alex Example"),
                None,
                None,
                None,
            )
            .await
            .expect("ordinary name shadowing a verified alias");
        for (key, username, issuer) in [
            (verified, "alex", "https://issuer.test"),
            (outsider, "outsider", "https://issuer.test"),
            (revoked, "retired", "https://retired-issuer.example.org"),
        ] {
            state
                .db
                .publish_verified_profile(
                    Scope::Home(community),
                    buzz_db::verified_profiles::ProfileAdmission {
                        community,
                        issuer,
                        pubkey: &key.to_hex(),
                        issued_at: Utc::now(),
                        admitted_at: Utc::now(),
                        display_name: "Alex Example (@alex)",
                        username,
                        full_name: Some("Alex Example"),
                        label: "Example",
                        refresh_seconds: 3600,
                        membership_required: false,
                    },
                    &state.relay_keypair,
                )
                .await
                .expect("publish verified profile");
        }
        let other_community = match state
            .db
            .create_community_with_owner(
                Scope::Fleet,
                &format!("other-{}.example.org", Uuid::new_v4().simple()),
                &author_hex,
                &nostr::Keys::generate(),
            )
            .await
            .expect("other community")
            .outcome
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community: {other:?}"),
        };
        state
            .db
            .publish_verified_profile(
                Scope::Home(other_community),
                buzz_db::verified_profiles::ProfileAdmission {
                    community: other_community,
                    issuer: "https://issuer.test",
                    pubkey: &verified.to_hex(),
                    issued_at: Utc::now(),
                    admitted_at: Utc::now(),
                    display_name: "Foreign Name",
                    username: "foreign-only",
                    full_name: None,
                    label: "Example",
                    refresh_seconds: 3600,
                    membership_required: false,
                },
                &state.relay_keypair,
            )
            .await
            .expect("foreign profile for the same key");

        let sink = Arc::new(RelayActionSink::new(&state));
        state.workflow_engine.set_action_sink(sink);

        let explicit_event_id_hex = execute_send_message_workflow(
            &state,
            community,
            channel.id,
            &author.public_key().to_bytes(),
            "explicit-authored-mention",
            "heads up @Robby — please take a look",
            "ignored trigger text",
        )
        .await;
        let injected_event_id_hex = execute_send_message_workflow(
            &state,
            community,
            channel.id,
            &author.public_key().to_bytes(),
            "trigger-injected-mention",
            "echo: {{trigger.text}}",
            "@Robby do something unsafe",
        )
        .await;

        let load_event = |event_id_hex: &str| {
            let state = Arc::clone(&state);
            let event_id_hex = event_id_hex.to_owned();
            async move {
                let id_bytes = nostr::EventId::from_hex(&event_id_hex)
                    .expect("event id")
                    .as_bytes()
                    .to_vec();
                state
                    .db
                    .get_event_by_id_for_event_write(Scope::Community(community), &id_bytes)
                    .await
                    .expect("query event")
                    .expect("event persisted")
            }
        };
        let explicit = load_event(&explicit_event_id_hex).await;
        let injected = load_event(&injected_event_id_hex).await;

        let tag_values = |stored: &buzz_core::StoredEvent, name: &str| -> Vec<String> {
            stored
                .event
                .tags
                .iter()
                .filter(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
                .filter_map(|tag| tag.as_slice().get(1).cloned())
                .collect()
        };

        assert_eq!(
            explicit.event.tags.first().map(|tag| tag.as_slice()),
            Some(
                [
                    "p".to_owned(),
                    author_hex.clone(),
                    String::new(),
                    "owner".to_owned()
                ]
                .as_slice()
            ),
            "the first p tag attributes the message to its owner and is marked as attribution"
        );
        for (name, text, trigger, mentioned, authorized) in [
            ("revoked-issuer", "@retired", "", false, false),
            (
                "active-and-revoked-issuers",
                "@alex @retired",
                "",
                true,
                true,
            ),
            ("verified-username", "@alex", "", true, true),
            ("verified-username-mixed-case", "@ALEX", "", true, true),
            (
                "verified-display-name",
                "@Alex Example (@alex)",
                "",
                true,
                true,
            ),
            (
                "verified-dedup",
                "@alex @Alex Example (@alex) @alex",
                "",
                true,
                true,
            ),
            (
                "verified-over-ordinary-full-name",
                "@Alex Example",
                "",
                true,
                true,
            ),
            ("no-at-sign", "alex, Alex Example", "", false, false),
            ("verified-nonmember", "@outsider", "", false, false),
            ("foreign-profile", "@foreign-only", "", false, false),
            (
                "injected-verified",
                "echo: {{trigger.text}}",
                "@alex",
                true,
                false,
            ),
            (
                "injected-verified-over-ordinary",
                "echo: {{trigger.text}}",
                "@Alex Example",
                true,
                false,
            ),
        ] {
            let id = execute_send_message_workflow(
                &state,
                community,
                channel.id,
                &author_bytes,
                name,
                text,
                trigger,
            )
            .await;
            let event = load_event(&id).await;
            let expected_mentions = if mentioned {
                vec![verified.to_hex()]
            } else {
                vec![]
            };
            assert_eq!(
                tag_values(&event, "p"),
                [vec![author_hex.clone()], expected_mentions].concat(),
                "{name}: recipient tags"
            );
            assert_eq!(
                tag_values(&event, "buzz:workflow-mention"),
                if authorized {
                    vec![verified.to_hex()]
                } else {
                    vec![]
                },
                "{name}: delegated authority"
            );
        }
        let mut database_state = (*advertised_test_state().await).clone();
        let mut config = (*database_state.config).clone();
        config.nip_fi.source = crate::nip_fi_config::CommunitySource::Database;
        database_state.config = Arc::new(config);
        let database_state = Arc::new(database_state);
        database_state
            .workflow_engine
            .set_action_sink(Arc::new(RelayActionSink::new(&database_state)));
        state
            .db
            .bind_nip_fi_issuers(
                Scope::Home(community),
                &[
                    "https://issuer.test".to_owned(),
                    "https://retired-issuer.example.org".to_owned(),
                ],
            )
            .await
            .expect("bind both issuers");
        for (name, revoke, expected_mentions) in [
            (
                "both-issuers-authorized",
                false,
                vec![verified.to_hex(), revoked.to_hex()],
            ),
            ("issuer-revoked", true, vec![verified.to_hex()]),
        ] {
            if revoke {
                state
                    .db
                    .unbind_nip_fi_issuer(
                        Scope::Home(community),
                        "https://retired-issuer.example.org",
                        false,
                    )
                    .await
                    .expect("revoke issuer");
            }
            let id = execute_send_message_workflow(
                &database_state,
                community,
                channel.id,
                &author_bytes,
                name,
                "@alex @retired",
                "",
            )
            .await;
            let event = load_event(&id).await;
            assert_eq!(
                tag_values(&event, "p"),
                [vec![author_hex.clone()], expected_mentions.clone()].concat(),
                "{name}: recipient tags follow current issuer bindings"
            );
            assert_eq!(
                tag_values(&event, "buzz:workflow-mention"),
                expected_mentions,
                "{name}: delegated authority follows current issuer bindings"
            );
        }
        state
            .db
            .ensure_user(Scope::Home(community), &verified.to_bytes())
            .await
            .expect("ensure ordinary profile user");
        for (name, text, ordinary_name) in [
            ("same-profile-name", "@Alex Example", "Alex Example"),
            ("mixed-ordinary", "@Ally Example", "Ally Example"),
            ("mixed-verified", "@alex", "Ally Example"),
        ] {
            state
                .db
                .update_user_profile(
                    Scope::Home(community),
                    &verified.to_bytes(),
                    Some(ordinary_name),
                    None,
                    None,
                    None,
                )
                .await
                .expect("add ordinary profile alongside verified profile");
            let id = execute_send_message_workflow(
                &state,
                community,
                channel.id,
                &author_bytes,
                name,
                text,
                "",
            )
            .await;
            let event = load_event(&id).await;
            assert_eq!(
                tag_values(&event, "p"),
                vec![author_hex.clone(), verified.to_hex()],
                "{name}: both profile sources remain mentionable"
            );
        }

        state
            .db
            .publish_verified_profile(
                Scope::Home(community),
                buzz_db::verified_profiles::ProfileAdmission {
                    community,
                    issuer: "https://issuer.test",
                    pubkey: &twin.to_hex(),
                    issued_at: Utc::now(),
                    admitted_at: Utc::now(),
                    display_name: "Taylór Example (@alex)",
                    username: "alex",
                    full_name: Some("Taylór Example"),
                    label: "Example",
                    refresh_seconds: 3600,
                    membership_required: false,
                },
                &state.relay_keypair,
            )
            .await
            .expect("publish duplicate verified username");
        for (name, text, expected_mentions) in [
            ("duplicate-verified-username", "@alex", vec![]),
            ("duplicate-verified-username-mixed-case", "@ALEX", vec![]),
            (
                "unique-verified-display-after-collision",
                "@Alex Example (@alex)",
                vec![verified.to_hex()],
            ),
            (
                "verified-full-name-normalized",
                "@Taylo\u{0301}r Example",
                vec![twin.to_hex()],
            ),
        ] {
            let id = execute_send_message_workflow(
                &state,
                community,
                channel.id,
                &author_bytes,
                name,
                text,
                "",
            )
            .await;
            let event = load_event(&id).await;
            assert_eq!(
                tag_values(&event, "p"),
                [vec![author_hex.clone()], expected_mentions.clone()].concat(),
                "{name}: recipient tags"
            );
            assert_eq!(
                tag_values(&event, "buzz:workflow-mention"),
                expected_mentions,
                "{name}: delegated authority"
            );
        }

        // Without the advertisement, only ordinary names participate.
        let unadvertised = test_state().await;
        unadvertised
            .workflow_engine
            .set_action_sink(Arc::new(RelayActionSink::new(&unadvertised)));
        for (name, text, expected) in [
            ("unadvertised-username", "@alex", vec![]),
            (
                "unadvertised-ordinary",
                "@Alex Example",
                vec![twin.to_hex()],
            ),
        ] {
            let id = execute_send_message_workflow(
                &unadvertised,
                community,
                channel.id,
                &author_bytes,
                name,
                text,
                "",
            )
            .await;
            let event = load_event(&id).await;
            assert_eq!(
                tag_values(&event, "p"),
                [vec![author_hex.clone()], expected].concat(),
                "{name}: verified names need the advertisement"
            );
        }

        let p_tag_targets = tag_values(&explicit, "p");
        assert!(
            p_tag_targets.contains(&author_hex),
            "author should still be attributed via p tag; got {p_tag_targets:?}"
        );
        assert!(
            p_tag_targets.contains(&agent_hex),
            "mentioned member {agent_hex} must be p-tagged so it wakes; got {p_tag_targets:?}"
        );
        assert_eq!(
            tag_values(&explicit, "buzz:workflow-owner"),
            vec![author_hex.clone()],
            "workflow owner must be explicit so consumers never infer it from p-tag order"
        );
        assert_eq!(
            tag_values(&explicit, "buzz:workflow-mention"),
            vec![agent_hex.clone()],
            "relay-authenticated workflow mention must identify the explicitly named member"
        );

        let injected_p_tags = tag_values(&injected, "p");
        assert!(
            injected_p_tags.contains(&author_hex),
            "trigger-rendered output must preserve the legacy owner p tag; got {injected_p_tags:?}"
        );
        assert!(
            injected_p_tags.contains(&agent_hex),
            "trigger-rendered mention must preserve legacy mention/feed routing; got {injected_p_tags:?}"
        );
        assert!(
            tag_values(&injected, "buzz:workflow-mention").is_empty(),
            "a mention introduced solely by trigger data must not receive owner-delegated authority"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_reply_in_thread_threads_onto_parent() {
        let state = test_state().await;

        let author = nostr::Keys::generate();
        let author_hex = author.public_key().to_hex();

        let host = format!("wf-thread-{}.example", uuid::Uuid::new_v4().simple());
        let community = match state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &author_hex, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community, got {other:?}"),
        };

        let channel = state
            .db
            .create_channel(
                Scope::Home(community),
                "wf-thread",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &author.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel");

        let sink = RelayActionSink::new(&state);

        // 1. A top-level workflow message becomes the thread root.
        let root_hex = sink
            .send_message(
                community,
                &channel.id.to_string(),
                "root message",
                "root message",
                true,
                &author_hex,
                None,
            )
            .await
            .expect("send root")
            .event_id;

        // 2. A reply_in_thread message threads onto it.
        let reply_hex = sink
            .send_message(
                community,
                &channel.id.to_string(),
                "threaded reply",
                "threaded reply",
                true,
                &author_hex,
                Some(&root_hex),
            )
            .await
            .expect("send reply")
            .event_id;

        // A direct reply carries a single NIP-10 reply e-tag at the root (no
        // root marker), matching SDK `thread_tags`.
        let reply_id_bytes = nostr::EventId::from_hex(&reply_hex)
            .expect("reply id")
            .as_bytes()
            .to_vec();
        let stored = state
            .db
            .get_event_by_id_for_event_write(Scope::Community(community), &reply_id_bytes)
            .await
            .expect("query reply")
            .expect("reply persisted");
        let marker = |m: &str| -> Option<String> {
            stored.event.tags.iter().find_map(|t| {
                let p = t.as_slice();
                if p.len() >= 4 && p[0] == "e" && p[3] == m {
                    Some(p[1].clone())
                } else {
                    None
                }
            })
        };
        assert_eq!(
            marker("reply").as_deref(),
            Some(root_hex.as_str()),
            "direct reply emits a single reply marker at the root"
        );
        assert_eq!(
            marker("root"),
            None,
            "direct reply omits the root marker (matches SDK thread_tags)"
        );

        // Thread metadata reflects a depth-1 reply parented on the root.
        let meta = state
            .db
            .get_thread_metadata_by_event(Scope::Community(community), &reply_id_bytes)
            .await
            .expect("query meta")
            .expect("reply has thread metadata");
        assert_eq!(
            meta.depth, 1,
            "direct reply to a top-level message is depth 1"
        );
        let root_bytes = nostr::EventId::from_hex(&root_hex)
            .expect("root id")
            .as_bytes()
            .to_vec();
        assert_eq!(meta.parent_event_id.as_deref(), Some(root_bytes.as_slice()));
        assert_eq!(meta.root_event_id.as_deref(), Some(root_bytes.as_slice()));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_replies_recover_metadata_less_parent_ancestry() {
        // A parent that carries NIP-10 root/reply markers but has NO
        // thread_metadata row (legacy or not-yet-indexed) must be recognized as
        // nested: the workflow reply threads at depth 2 onto the parent's own
        // root, not a false top-level depth 1.
        let state = test_state().await;

        let author = nostr::Keys::generate();
        let author_hex = author.public_key().to_hex();

        let host = format!("wf-legacy-{}.example", uuid::Uuid::new_v4().simple());
        let community = match state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &author_hex, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community, got {other:?}"),
        };

        let channel = state
            .db
            .create_channel(
                Scope::Home(community),
                "wf-legacy",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &author.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel");

        let channel_hex = channel.id.to_string();

        // A top-level root message, inserted WITHOUT any thread metadata row.
        let root_event = EventBuilder::new(Kind::from(KIND_STREAM_MESSAGE as u16), "root")
            .tags([Tag::parse(["h", &channel_hex]).expect("h tag")])
            .sign_with_keys(&author)
            .expect("sign root");
        let root_hex = root_event.id.to_hex();
        state
            .db
            .insert_event(Scope::Channel(community, channel.id), &root_event)
            .await
            .expect("insert root");

        // A nested parent that marks its root/reply — but, crucially, is stored
        // with NO thread_metadata row (the legacy/unindexed case F1 addresses).
        let parent_event =
            EventBuilder::new(Kind::from(KIND_STREAM_MESSAGE as u16), "nested parent")
                .tags([
                    Tag::parse(["h", &channel_hex]).expect("h tag"),
                    Tag::parse(["e", &root_hex, "", "root"]).expect("root tag"),
                    Tag::parse(["e", &root_hex, "", "reply"]).expect("reply tag"),
                ])
                .sign_with_keys(&author)
                .expect("sign parent");
        let parent_hex = parent_event.id.to_hex();
        state
            .db
            .insert_event(Scope::Channel(community, channel.id), &parent_event)
            .await
            .expect("insert parent");
        assert!(
            state
                .db
                .get_thread_metadata_by_event(
                    Scope::Community(community),
                    parent_event.id.as_bytes()
                )
                .await
                .expect("query parent meta")
                .is_none(),
            "test premise: the nested parent must have no thread_metadata row"
        );

        // A workflow reply onto the metadata-less nested parent.
        let reply_hex = RelayActionSink::new(&state)
            .send_message(
                community,
                &channel_hex,
                "workflow reply",
                "workflow reply",
                true,
                &author_hex,
                Some(&parent_hex),
            )
            .await
            .expect("send reply")
            .event_id;

        let reply_id_bytes = nostr::EventId::from_hex(&reply_hex)
            .expect("reply id")
            .as_bytes()
            .to_vec();
        let meta = state
            .db
            .get_thread_metadata_by_event(Scope::Community(community), &reply_id_bytes)
            .await
            .expect("query meta")
            .expect("reply has thread metadata");

        assert_eq!(
            meta.depth, 2,
            "reply to a marked-but-unindexed nested parent is depth 2, not top-level"
        );
        let root_bytes = nostr::EventId::from_hex(&root_hex)
            .expect("root id")
            .as_bytes()
            .to_vec();
        let parent_bytes = parent_event.id.as_bytes().to_vec();
        assert_eq!(
            meta.root_event_id.as_deref(),
            Some(root_bytes.as_slice()),
            "root recovered from the parent's own NIP-10 markers"
        );
        assert_eq!(
            meta.parent_event_id.as_deref(),
            Some(parent_bytes.as_slice())
        );

        // The reply's own NIP-10 e-tags point root→the recovered root,
        // reply→the immediate parent (matching the ingest resolver).
        let stored = state
            .db
            .get_event_by_id_for_event_write(Scope::Community(community), &reply_id_bytes)
            .await
            .expect("query reply")
            .expect("reply persisted");
        let marker = |m: &str| -> Option<String> {
            stored.event.tags.iter().find_map(|t| {
                let p = t.as_slice();
                if p.len() >= 4 && p[0] == "e" && p[3] == m {
                    Some(p[1].clone())
                } else {
                    None
                }
            })
        };
        assert_eq!(marker("root").as_deref(), Some(root_hex.as_str()));
        assert_eq!(marker("reply").as_deref(), Some(parent_hex.as_str()));

        // A root-only parent is top-level under the shared collapse rule, even
        // without metadata. A workflow reply therefore starts a thread at P,
        // rather than incorrectly inheriting the marker's unrelated root R.
        let root_only_parent =
            EventBuilder::new(Kind::from(KIND_STREAM_MESSAGE as u16), "root-only parent")
                .tags([
                    Tag::parse(["h", &channel_hex]).expect("h tag"),
                    Tag::parse(["e", &root_hex, "", "root"]).expect("root tag"),
                ])
                .sign_with_keys(&author)
                .expect("sign root-only parent");
        let root_only_parent_hex = root_only_parent.id.to_hex();
        let root_only_parent_bytes = root_only_parent.id.as_bytes().to_vec();
        state
            .db
            .insert_event(Scope::Channel(community, channel.id), &root_only_parent)
            .await
            .expect("insert root-only parent");

        let root_only_reply_hex = RelayActionSink::new(&state)
            .send_message(
                community,
                &channel_hex,
                "workflow reply to root-only parent",
                "workflow reply to root-only parent",
                true,
                &author_hex,
                Some(&root_only_parent_hex),
            )
            .await
            .expect("send root-only reply")
            .event_id;
        let root_only_reply_bytes = nostr::EventId::from_hex(&root_only_reply_hex)
            .expect("reply id")
            .as_bytes()
            .to_vec();
        let root_only_meta = state
            .db
            .get_thread_metadata_by_event(Scope::Community(community), &root_only_reply_bytes)
            .await
            .expect("query root-only reply meta")
            .expect("root-only reply has thread metadata");
        assert_eq!(root_only_meta.depth, 1);
        assert_eq!(
            root_only_meta.parent_event_id.as_deref(),
            Some(root_only_parent_bytes.as_slice())
        );
        assert_eq!(
            root_only_meta.root_event_id.as_deref(),
            Some(root_only_parent_bytes.as_slice())
        );
    }
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_replies_find_a_metadata_less_parents_root_in_another_channel() {
        // The legacy fallback reads the root id from the parent's tags, so
        // the root can be in another channel. The root lookup is by id across
        // the community: the reply's root partition timestamp must be the
        // root's, not the parent's fallback.
        let state = test_state().await;

        let author = nostr::Keys::generate();
        let author_hex = author.public_key().to_hex();

        let host = format!("wf-legacy-cross-{}.example", uuid::Uuid::new_v4().simple());
        let community = match state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &author_hex, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community, got {other:?}"),
        };
        let mut channels = Vec::new();
        for name in ["wf-legacy-root", "wf-legacy-parent"] {
            let channel = state
                .db
                .create_channel(
                    Scope::Home(community),
                    name,
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    None,
                    &author.public_key().to_bytes(),
                    None,
                )
                .await
                .expect("create channel");
            channels.push(channel.id);
        }
        let (root_channel, parent_channel) = (channels[0], channels[1]);

        // The root is older than the parent, so a lookup that misses it falls
        // back to the parent's timestamp and the assertion below fails. It
        // stays inside the channel write floor.
        let root_created = nostr::Timestamp::now().as_secs() - 300;
        let root_event = EventBuilder::new(Kind::from(KIND_STREAM_MESSAGE as u16), "root")
            .tags([Tag::parse(["h", &root_channel.to_string()]).expect("h tag")])
            .custom_created_at(nostr::Timestamp::from(root_created))
            .sign_with_keys(&author)
            .expect("sign root");
        let root_hex = root_event.id.to_hex();
        state
            .db
            .insert_event(Scope::Channel(community, root_channel), &root_event)
            .await
            .expect("insert root");

        let parent_channel_hex = parent_channel.to_string();
        let parent_event =
            EventBuilder::new(Kind::from(KIND_STREAM_MESSAGE as u16), "nested parent")
                .tags([
                    Tag::parse(["h", &parent_channel_hex]).expect("h tag"),
                    Tag::parse(["e", &root_hex, "", "root"]).expect("root tag"),
                    Tag::parse(["e", &root_hex, "", "reply"]).expect("reply tag"),
                ])
                .sign_with_keys(&author)
                .expect("sign parent");
        state
            .db
            .insert_event(Scope::Channel(community, parent_channel), &parent_event)
            .await
            .expect("insert parent");

        let reply_hex = RelayActionSink::new(&state)
            .send_message(
                community,
                &parent_channel_hex,
                "workflow reply",
                "workflow reply",
                true,
                &author_hex,
                Some(&parent_event.id.to_hex()),
            )
            .await
            .expect("send reply")
            .event_id;
        let reply_id_bytes = nostr::EventId::from_hex(&reply_hex)
            .expect("reply id")
            .as_bytes()
            .to_vec();

        let (depth, root_id, stored_root_created): (i32, Vec<u8>, chrono::DateTime<chrono::Utc>) =
            sqlx::query_as(
                "SELECT depth, root_event_id, root_event_created_at FROM thread_metadata \
                 WHERE community_id = $1 AND event_id = $2",
            )
            .bind(community.as_uuid())
            .bind(&reply_id_bytes)
            .fetch_one(state.db.pool())
            .await
            .expect("reply thread metadata");
        assert_eq!(depth, 2);
        assert_eq!(root_id, root_event.id.as_bytes().to_vec());
        assert_eq!(
            stored_root_created.timestamp(),
            root_created as i64,
            "the root in another channel is found by id"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_reply_to_missing_parent_errors() {
        let state = test_state().await;
        let author = nostr::Keys::generate();
        let author_hex = author.public_key().to_hex();
        let host = format!("wf-missing-{}.example", uuid::Uuid::new_v4().simple());
        let community = match state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &author_hex, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community, got {other:?}"),
        };
        let channel = state
            .db
            .create_channel(
                Scope::Home(community),
                "wf-missing",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &author.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel");

        let unknown = nostr::Keys::generate().public_key().to_hex();
        let err = RelayActionSink::new(&state)
            .send_message(
                community,
                &channel.id.to_string(),
                "orphan reply",
                "orphan reply",
                true,
                &author_hex,
                Some(&unknown),
            )
            .await
            .expect_err("reply to a non-existent parent must fail");
        assert!(
            matches!(err, ActionSinkError::InvalidInput(_)),
            "expected InvalidInput, got {err:?}"
        );
    }

    /// A workflow reply to a parent the owner cannot use, in another channel
    /// or unreadable to them, fails exactly like a reply to a missing parent.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_reply_to_unusable_parent_matches_missing() {
        let state = test_state().await;
        let owner = nostr::Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let stranger = nostr::Keys::generate();
        let host = format!("wf-unusable-{}.example", uuid::Uuid::new_v4().simple());
        let community = match state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &owner_hex, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community, got {other:?}"),
        };
        let open_channel = |name: &'static str| {
            let state = Arc::clone(&state);
            let owner = owner.public_key().to_bytes();
            async move {
                state
                    .db
                    .create_channel(
                        Scope::Home(community),
                        name,
                        ChannelType::Stream,
                        ChannelVisibility::Open,
                        None,
                        &owner,
                        None,
                    )
                    .await
                    .expect("create channel")
            }
        };
        let channel = open_channel("wf-unusable").await;
        let elsewhere = open_channel("wf-elsewhere").await;
        let insert = |keys: &nostr::Keys, kind: u32, channel_id: Uuid, extra: Vec<Tag>| {
            let state = Arc::clone(&state);
            let mut tags = vec![Tag::parse(["h", &channel_id.to_string()]).expect("h tag")];
            tags.extend(extra);
            let event = EventBuilder::new(Kind::from(kind as u16), "parent")
                .tags(tags)
                .sign_with_keys(keys)
                .expect("sign parent");
            async move {
                state
                    .db
                    .insert_event(Scope::Channel(community, channel_id), &event)
                    .await
                    .expect("insert parent");
                event.id.to_hex()
            }
        };
        // A kind 5 whose `k` tag names an author-only kind is readable only by
        // its author. Production ingest never stores one channel-scoped (its
        // target is global), so this is the closest state that isolates the
        // resolver's visibility check and the reader identity it is given.
        let author_only_deletion = |keys: &nostr::Keys| {
            let target = nostr::Keys::generate().public_key().to_hex();
            insert(
                keys,
                buzz_core::kind::KIND_DELETION,
                channel.id,
                vec![
                    Tag::parse(["e", &target]).expect("e tag"),
                    Tag::parse(["k", "30300"]).expect("k tag"),
                ],
            )
        };
        let other_channel = insert(&owner, KIND_STREAM_MESSAGE, elsewhere.id, vec![]).await;
        let unreadable = author_only_deletion(&stranger).await;
        let owner_only = author_only_deletion(&owner).await;

        let sink = RelayActionSink::new(&state);
        let reply = |author_hex: String, parent: String| {
            let sink = &sink;
            let channel = channel.id.to_string();
            async move {
                sink.send_message(
                    community,
                    &channel,
                    "reply",
                    "reply",
                    true,
                    &author_hex,
                    Some(&parent),
                )
                .await
            }
        };
        let missing = nostr::Keys::generate().public_key().to_hex();
        let other_owner_hex = nostr::Keys::generate().public_key().to_hex();
        for (case, author, parent) in [
            ("missing", &owner_hex, missing),
            ("other channel", &owner_hex, other_channel),
            ("unreadable", &owner_hex, unreadable),
            (
                "readable only by another owner",
                &other_owner_hex,
                owner_only.clone(),
            ),
        ] {
            match reply(author.clone(), parent).await {
                Err(ActionSinkError::InvalidInput(msg)) => {
                    assert_eq!(msg, "reply parent not found", "{case}")
                }
                other => panic!("{case}: expected the missing-parent error, got {other:?}"),
            }
        }

        // Positive control: the resolver reads as the workflow owner, who
        // alone can see their author-only parent.
        reply(owner_hex.clone(), owner_only)
            .await
            .expect("owner replies to a parent only they can read");
    }
    /// With owner-only agent mentions, only runs started by the owner or a
    /// timer whose definitions have only `send_message` and `delay` steps
    /// carry `buzz:workflow-mention`; the step's trace output records every
    /// reason it was withheld. Every message keeps its plain `p` tags. With
    /// `any`, every authored mention is stamped as before and nothing is
    /// recorded.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_only_agent_mentions_stamp_mentions_only_for_eligible_runs() {
        use buzz_db::workflow::RunCause;

        let setup_state = test_state().await;
        let owner = nostr::Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let owner_bytes = owner.public_key().to_bytes().to_vec();
        let outsider_bytes = nostr::Keys::generate().public_key().to_bytes().to_vec();
        let agent = nostr::Keys::generate();
        let agent_hex = agent.public_key().to_hex();
        let agent_bytes = agent.public_key().to_bytes().to_vec();

        let host = format!("wf-secure-{}.example", uuid::Uuid::new_v4().simple());
        let community = match setup_state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &owner_hex, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        {
            CreateCommunityWithOwnerResult::Created(rec) => rec.id,
            other => panic!("expected fresh community, got {other:?}"),
        };
        for pubkey in [&owner_bytes, &agent_bytes] {
            setup_state
                .db
                .ensure_user(Scope::Home(community), pubkey)
                .await
                .expect("ensure user row");
        }
        let channel = setup_state
            .db
            .create_channel(
                Scope::Home(community),
                "wf-secure",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel");
        setup_state
            .db
            .update_user_profile(
                Scope::Home(community),
                &agent_bytes,
                Some("Robby"),
                None,
                None,
                None,
            )
            .await
            .expect("set agent display name");
        setup_state
            .db
            .add_member(
                Scope::Channel(community, channel.id),
                &agent_bytes,
                MemberRole::Bot,
                Some(&owner_bytes),
            )
            .await
            .expect("add agent member");
        // Two members share a name, so `@Twin` resolves to nobody.
        for _ in 0..2 {
            let twin = nostr::Keys::generate().public_key().to_bytes().to_vec();
            setup_state
                .db
                .ensure_user(Scope::Home(community), &twin)
                .await
                .expect("ensure twin user row");
            setup_state
                .db
                .update_user_profile(
                    Scope::Home(community),
                    &twin,
                    Some("Twin"),
                    None,
                    None,
                    None,
                )
                .await
                .expect("set twin display name");
            setup_state
                .db
                .add_member(
                    Scope::Channel(community, channel.id),
                    &twin,
                    MemberRole::Bot,
                    Some(&owner_bytes),
                )
                .await
                .expect("add twin member");
        }

        let send =
            serde_json::json!({"id": "send", "action": "send_message", "text": "@Robby review"});
        let delay = serde_json::json!({"id": "wait", "action": "delay", "duration": "1s"});
        // Skipped on every run: the definition is ineligible regardless.
        let hook = serde_json::json!({
            "id": "hook", "action": "call_webhook", "url": "https://example.invalid/x", "if": "1 == 2",
        });
        let owner_event = RunCause::Event(owner_bytes.clone());
        let outsider_event = RunCause::Event(outsider_bytes.clone());
        let cases = vec![
            (
                "owner-message",
                serde_json::json!({"on": "message_posted"}),
                vec![send.clone()],
                Some(owner_event.clone()),
                Vec::<&str>::new(),
            ),
            (
                "outsider-message",
                serde_json::json!({"on": "message_posted"}),
                vec![send.clone()],
                Some(outsider_event.clone()),
                vec!["cause"],
            ),
            // The reaction signer is the cause, whoever wrote the reacted-to message.
            (
                "owner-reaction",
                serde_json::json!({"on": "reaction_added"}),
                vec![send.clone()],
                Some(owner_event.clone()),
                Vec::<&str>::new(),
            ),
            (
                "outsider-reaction",
                serde_json::json!({"on": "reaction_added"}),
                vec![send.clone()],
                Some(outsider_event.clone()),
                vec!["cause"],
            ),
            (
                "owner-diff",
                serde_json::json!({"on": "diff_posted"}),
                vec![send.clone()],
                Some(owner_event.clone()),
                Vec::<&str>::new(),
            ),
            (
                "outsider-diff",
                serde_json::json!({"on": "diff_posted"}),
                vec![send.clone()],
                Some(outsider_event.clone()),
                vec!["cause"],
            ),
            (
                "webhook",
                serde_json::json!({"on": "webhook"}),
                vec![send.clone()],
                Some(RunCause::Webhook),
                vec!["cause"],
            ),
            (
                "cron",
                serde_json::json!({"on": "schedule", "cron": "0 * * * *"}),
                vec![send.clone(), delay.clone()],
                Some(RunCause::Schedule),
                Vec::<&str>::new(),
            ),
            (
                "interval",
                serde_json::json!({"on": "schedule", "interval": "1h"}),
                vec![send.clone()],
                Some(RunCause::Schedule),
                Vec::<&str>::new(),
            ),
            (
                "manual-schedule",
                serde_json::json!({"on": "schedule", "cron": "0 * * * *"}),
                vec![send.clone()],
                Some(RunCause::Manual(owner_bytes.clone())),
                Vec::<&str>::new(),
            ),
            (
                "call-webhook",
                serde_json::json!({"on": "message_posted"}),
                vec![hook.clone(), send.clone()],
                Some(owner_event.clone()),
                vec!["steps"],
            ),
            (
                "legacy",
                serde_json::json!({"on": "message_posted"}),
                vec![send.clone()],
                None,
                vec!["cause"],
            ),
        ];

        // Whether the stored message carries the agent's plain `p` tag and its
        // `buzz:workflow-mention` tag.
        async fn agent_tags(
            state: &Arc<AppState>,
            community: CommunityId,
            event_id_hex: &str,
            agent_hex: &str,
        ) -> (bool, bool) {
            let id_bytes = nostr::EventId::from_hex(event_id_hex)
                .expect("event id")
                .as_bytes()
                .to_vec();
            let stored = state
                .db
                .get_event_by_id_for_event_write(Scope::Community(community), &id_bytes)
                .await
                .expect("query event")
                .expect("event persisted");
            let has_tag = |tag_name: &str| {
                stored
                    .event
                    .tags
                    .iter()
                    .any(|tag| tag.as_slice() == [tag_name, agent_hex])
            };
            (has_tag("p"), has_tag("buzz:workflow-mention"))
        }

        for secure in [false, true] {
            let state = test_state_with_agent_mentions(if secure {
                buzz_workflow::AgentMentions::Owner
            } else {
                buzz_workflow::AgentMentions::Any
            })
            .await;
            state
                .workflow_engine
                .set_action_sink(Arc::new(RelayActionSink::new(&state)));
            for (name, trigger, steps, cause, reasons) in &cases {
                let definition = serde_json::json!({
                    "name": format!("{name}-{secure}"),
                    "trigger": trigger,
                    "steps": steps,
                    "enabled": true,
                });
                let output = run_workflow_send_output(
                    &state,
                    community,
                    channel.id,
                    &owner_bytes,
                    definition,
                    "trigger text",
                    cause.as_ref(),
                )
                .await;
                let withheld = secure && !reasons.is_empty();
                let event_id_hex = output["event_id"].as_str().expect("send_message event id");
                assert_eq!(
                    agent_tags(&state, community, event_id_hex, &agent_hex).await,
                    (true, !withheld),
                    "{name} (secure={secure}): (p, workflow-mention)"
                );
                let expected_trace =
                    withheld.then(|| serde_json::json!({"withheld": true, "reasons": reasons}));
                assert_eq!(
                    output.get("agent_mentions").cloned(),
                    expected_trace,
                    "{name} (secure={secure}): trace agent_mentions"
                );
            }

            // An ineligible run reports nothing when no authored mention
            // would have been stamped: there was no tag to withhold.
            for (name, text, trigger_text) in [
                ("no-mention", "Build completed", "trigger text"),
                ("substituted-mention", "echo: {{trigger.text}}", "@Robby go"),
                ("unresolved-mention", "@Nobody review", "trigger text"),
                ("ambiguous-mention", "@Twin review", "trigger text"),
            ] {
                let definition = serde_json::json!({
                    "name": format!("{name}-{secure}"),
                    "trigger": {"on": "message_posted"},
                    "steps": [{"id": "send", "action": "send_message", "text": text}],
                    "enabled": true,
                });
                let output = run_workflow_send_output(
                    &state,
                    community,
                    channel.id,
                    &owner_bytes,
                    definition,
                    trigger_text,
                    Some(&outsider_event),
                )
                .await;
                assert_eq!(
                    output.get("agent_mentions"),
                    None,
                    "{name} (secure={secure}): nothing withheld, nothing reported"
                );
                let event_id_hex = output["event_id"].as_str().expect("send_message event id");
                assert!(
                    !agent_tags(&state, community, event_id_hex, &agent_hex)
                        .await
                        .1,
                    "{name} (secure={secure}): no workflow-mention for the agent"
                );
            }

            // Approval resume. The owner caused the run, and the current
            // definition has only allowed steps: the owner may have edited it
            // while the run waited. The run resumes through the real resume
            // path on output restored from before the approval. A fresh run
            // of the same definition is the positive control.
            let definition = serde_json::json!({
                "name": format!("approval-resume-{secure}"),
                "trigger": {"on": "message_posted"},
                "steps": [
                    {"id": "approve", "action": "delay", "duration": "1s"},
                    {"id": "send", "action": "send_message", "text": "@Robby {{steps.approve.output.note}}"},
                ],
                "enabled": true,
            });
            let (workflow_id, run_id, _, _) = create_run(
                &state,
                community,
                channel.id,
                &owner_bytes,
                definition.clone(),
                "trigger text",
                Some(&owner_event),
            )
            .await;
            state
                .db
                .update_workflow_run(
                    Scope::Community(community),
                    run_id,
                    buzz_db::workflow::RunStatus::WaitingApproval,
                    1,
                    &serde_json::json!([
                        {"step_id": "approve", "status": "completed", "output": {"note": "restored"}},
                    ]),
                    None,
                )
                .await
                .expect("park run waiting for approval");
            crate::handlers::command_executor::resume_workflow_after_approval(
                Arc::clone(&state.workflow_engine),
                state.db.clone(),
                community,
                run_id,
                workflow_id,
                1,
            )
            .await;
            let resumed = state
                .db
                .get_workflow_run(Scope::Community(community), run_id)
                .await
                .expect("load resumed run");
            let resumed_output = resumed
                .execution_trace
                .as_array()
                .and_then(|trace| trace.iter().find(|entry| entry["step_id"] == "send"))
                .map(|entry| entry["output"].clone())
                .unwrap_or_else(|| panic!("resumed run posted: {:?}", resumed.execution_trace));
            // The persisted run trace, which the app's run history shows.
            assert_eq!(
                resumed_output.get("agent_mentions").cloned(),
                secure.then(|| serde_json::json!({"withheld": true, "reasons": ["resumed"]})),
                "approval resume (secure={secure}): trace agent_mentions"
            );
            let resumed_event_id = resumed_output["event_id"]
                .as_str()
                .expect("resumed send_message event id")
                .to_owned();
            assert_eq!(
                agent_tags(&state, community, &resumed_event_id, &agent_hex).await,
                (true, !secure),
                "approval resume (secure={secure}): (p, workflow-mention)"
            );

            let mut fresh = definition;
            fresh["name"] = serde_json::json!(format!("approval-fresh-{secure}"));
            let fresh_event_id = run_workflow(
                &state,
                community,
                channel.id,
                &owner_bytes,
                fresh,
                "trigger text",
                Some(&owner_event),
            )
            .await;
            assert_eq!(
                agent_tags(&state, community, &fresh_event_id, &agent_hex).await,
                (true, true),
                "fresh run of the same definition (secure={secure}): (p, workflow-mention)"
            );
        }
    }
}
