//! Channel and membership enums shared across crates.
//!
//! These live in `buzz-core` (zero I/O deps) so both the SDK (client-side)
//! and the DB layer (server-side) can use the same types without pulling in
//! sqlx/tokio.

use std::fmt;
use std::str::FromStr;

/// Returns the canonical display name for a channel.
///
/// Channel names are rendered with a leading `#` by clients, so surrounding
/// whitespace and user-supplied hash prefixes are removed here to keep the
/// stored name prefix-free.
pub fn canonical_channel_name(name: &str) -> &str {
    name.trim_start_matches(|c: char| c == '#' || c.is_whitespace())
        .trim_end()
}

/// Require content beyond whitespace, controls and default-ignorable characters.
/// This checks the name without stripping joiners or selectors from valid text.
pub fn channel_name_has_content(name: &str) -> bool {
    name.chars().any(|c| {
        // Unicode 17.0 Default_Ignorable_Code_Point, plus BRAILLE PATTERN BLANK.
        // https://www.unicode.org/Public/17.0.0/ucd/DerivedCoreProperties.txt
        // Keep in sync with buzz-app's channelNameHasContent and name fixtures.
        !c.is_whitespace()
            && !c.is_control()
            && !matches!(
                c,
                '\u{ad}'
                    | '\u{34f}'
                    | '\u{61c}'
                    | '\u{115f}'..='\u{1160}'
                    | '\u{17b4}'..='\u{17b5}'
                    | '\u{180b}'..='\u{180f}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{2800}'
                    | '\u{3164}'
                    | '\u{fe00}'..='\u{fe0f}'
                    | '\u{feff}'
                    | '\u{ffa0}'
                    | '\u{fff0}'..='\u{fff8}'
                    | '\u{1bca0}'..='\u{1bca3}'
                    | '\u{1d173}'..='\u{1d17a}'
                    | '\u{e0000}'..='\u{e0fff}'
            )
    })
}

/// Maximum length of a canonical channel name, in characters. Matches
/// `channels.name VARCHAR(255)`, so the relay can refuse a longer name before
/// it stores the command event instead of failing when it applies it.
pub const MAX_CHANNEL_NAME_CHARS: usize = 255;

/// Whether `name` is a storable channel name: visible content and at most
/// [`MAX_CHANNEL_NAME_CHARS`] characters after [`canonical_channel_name`].
pub fn channel_name_error(name: &str) -> Option<&'static str> {
    let name = canonical_channel_name(name);
    if name.is_empty() {
        Some("channel name is required")
    } else if !channel_name_has_content(name) {
        Some("channel name must contain at least one visible character")
    } else if name.chars().count() > MAX_CHANNEL_NAME_CHARS {
        Some("channel name is longer than 255 characters")
    } else {
        None
    }
}

/// Maximum length of a group handle, in characters. Matches
/// `channels.handle VARCHAR(64)`.
pub const MAX_GROUP_HANDLE_CHARS: usize = 64;

/// The refusal for a handle that [`parse_group_handle`] does not accept.
pub const GROUP_HANDLE_INVALID: &str =
    "a group handle is 1-64 characters of lowercase a-z, 0-9 and -";

/// A group handle as a kind:9007 or kind:9002 `handle` tag carries it, in
/// its stored form: a leading `@` is dropped and letters are lowercased, so
/// handles compare ignoring case. The result is 1 to
/// [`MAX_GROUP_HANDLE_CHARS`] characters of `[a-z0-9-]`.
pub fn parse_group_handle(raw: &str) -> Result<String, &'static str> {
    let handle = raw.strip_prefix('@').unwrap_or(raw).to_ascii_lowercase();
    let valid = !handle.is_empty()
        && handle.len() <= MAX_GROUP_HANDLE_CHARS
        && handle
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(handle)
    } else {
        Err(GROUP_HANDLE_INVALID)
    }
}

/// The handle a group named `name` gets by default, before any suffix that
/// keeps it unique: its ASCII letters and digits lowercased, every other run
/// of characters made one `-`, with no `-` at either end, cut to
/// [`MAX_GROUP_HANDLE_CHARS`]. A name with no ASCII letter or digit gives
/// [`DEFAULT_GROUP_HANDLE`]. The result always parses as a handle.
pub fn group_handle_from_name(name: &str) -> String {
    let mut handle = String::new();
    let mut gap = false;
    for c in canonical_channel_name(name).chars() {
        if c.is_ascii_alphanumeric() {
            if gap && !handle.is_empty() {
                handle.push('-');
            }
            gap = false;
            handle.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    handle.truncate(MAX_GROUP_HANDLE_CHARS);
    let handle = handle.trim_end_matches('-');
    if handle.is_empty() {
        DEFAULT_GROUP_HANDLE.to_owned()
    } else {
        handle.to_owned()
    }
}

/// The default handle of a group whose name has no ASCII letter or digit.
pub const DEFAULT_GROUP_HANDLE: &str = "group";

/// `base` with the suffix `-n` (none for `n` 1), cut so the whole stays
/// within [`MAX_GROUP_HANDLE_CHARS`] characters: the `n`th candidate for a
/// default handle whose earlier candidates are taken. `base` is normally
/// [`group_handle_from_name`]'s output (ASCII); any other input is cut on a
/// character boundary, never inside one.
pub fn group_handle_candidate(base: &str, n: u32) -> String {
    let fit = |s: &str, max: usize| -> String { s.chars().take(max).collect() };
    if n <= 1 {
        return fit(base, MAX_GROUP_HANDLE_CHARS);
    }
    let suffix = format!("-{n}");
    let kept = fit(base, MAX_GROUP_HANDLE_CHARS.saturating_sub(suffix.len()));
    format!("{}{suffix}", kept.trim_end_matches('-'))
}

/// Maximum number of labels on one channel.
pub const MAX_CHANNEL_LABELS: usize = 8;

/// Maximum length of one channel label, in bytes.
pub const MAX_CHANNEL_LABEL_LEN: usize = 64;

/// Maximum number of messages one channel can pin (NIP-PM).
pub const MAX_CHANNEL_PINS: usize = 250;

/// Names a label may not take, because the channel type uses the same `t`
/// tag. A label equal to one of these could make a channel look like
/// another type. The list includes types that a later relay may add.
pub const RESERVED_CHANNEL_LABELS: &[&str] =
    &["stream", "forum", "dm", "workflow", "system", "group"];

/// The `t` value a mentionable group's kind:39000 also carries, after `P`,
/// so `{"kinds":[39000],"#t":["mentionable"]}` finds every mentionable group.
/// Following `P`, it is never read as a label (NIP-CL identity tags).
pub const MENTIONABLE_GROUP_TAG: &str = "mentionable";

/// Why a set of channel labels was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChannelLabelError {
    /// More than [`MAX_CHANNEL_LABELS`] distinct labels.
    #[error("too many labels: at most {MAX_CHANNEL_LABELS} are allowed")]
    TooMany,
    /// A label is not 1–64 characters from `a-z`, `0-9`, `.`, `:` and `-`.
    #[error("invalid label {0:?}: use 1-{MAX_CHANNEL_LABEL_LEN} characters from a-z, 0-9, '.', ':' and '-'")]
    Invalid(String),
    /// A label equals a channel type name.
    #[error("invalid label {0:?}: a label cannot be a channel type name")]
    Reserved(String),
    /// The clear marker `""` was combined with other labels.
    #[error("an empty label clears all labels and cannot be combined with other labels")]
    ClearWithOthers,
}

/// Validate the values of a channel's `["t", <label>]` tags and return the
/// label set to store, in first-seen order without duplicates.
///
/// `""` alone (one or more times) means "no labels" and returns an empty
/// set; kind:9002 uses it to clear the labels, the same convention as
/// `["ttl", ""]`. Repeated labels are stored once and count once toward
/// [`MAX_CHANNEL_LABELS`].
pub fn parse_channel_labels<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>, ChannelLabelError> {
    let values: Vec<&str> = values.into_iter().collect();
    if values.contains(&"") {
        return if values.iter().all(|value| value.is_empty()) {
            Ok(Vec::new())
        } else {
            Err(ChannelLabelError::ClearWithOthers)
        };
    }
    let mut labels: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        let valid = value.len() <= MAX_CHANNEL_LABEL_LEN
            && value.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".:-".contains(&byte)
            });
        if !valid {
            return Err(ChannelLabelError::Invalid(value.to_owned()));
        }
        if RESERVED_CHANNEL_LABELS.contains(&value) {
            return Err(ChannelLabelError::Reserved(value.to_owned()));
        }
        if !labels.iter().any(|label| label == value) {
            labels.push(value.to_owned());
        }
    }
    if labels.len() > MAX_CHANNEL_LABELS {
        return Err(ChannelLabelError::TooMany);
    }
    Ok(labels)
}

/// Tags that identify a channel on every NIP-29 group-state event the relay
/// signs (kinds 39000–39002), in this order:
///
/// 1. `["t", <channel_type>]`. It comes first, so a client that reads the
///    first `t` tag gets the channel type.
/// 2. `["t", <label>]` for each label, in stored order.
/// 3. `["P", <creator hex>]`: the key that signed the channel's kind:9007.
///    It comes from the database and does not change when ownership moves.
///    Uppercase `P` names the author of the root object, as in NIP-22,
///    NIP-34 and NIP-72; lowercase `p` already means members and DM
///    participants on these kinds.
///
/// Filters such as `{kinds:[39000], #P:[<key>], #t:[<label>]}` select by
/// these tags.
pub fn group_state_identity_tags(
    channel_type: &str,
    labels: &[String],
    created_by: &[u8],
) -> Result<Vec<nostr::Tag>, nostr::event::tag::Error> {
    let mut tags = Vec::with_capacity(labels.len() + 2);
    tags.push(nostr::Tag::parse(["t", channel_type])?);
    for label in labels {
        tags.push(nostr::Tag::parse(["t", label.as_str()])?);
    }
    tags.push(nostr::Tag::parse(["P", &hex::encode(created_by)])?);
    Ok(tags)
}

/// Return the channel type from group-state tags: the value of the first
/// `t` tag. Later `t` tags are labels.
pub fn channel_type_from_group_state_tags<'a>(
    tags: impl IntoIterator<Item = &'a nostr::Tag>,
) -> Option<&'a str> {
    tags.into_iter()
        .find(|tag| tag.kind() == nostr::TagKind::t())
        .and_then(|tag| tag.content())
}

/// Tag on kind:39000 that holds the channel's creation time in Unix seconds.
///
/// The event's own `created_at` is the time of the last edit, so it cannot
/// rank channels by age.
pub const CHANNEL_CREATED_AT_TAG: &str = "created_at";

/// The [`CHANNEL_CREATED_AT_TAG`] tag for a channel created at `unix_seconds`.
pub fn channel_created_at_tag(unix_seconds: i64) -> Result<nostr::Tag, nostr::event::tag::Error> {
    nostr::Tag::parse([CHANNEL_CREATED_AT_TAG, &unix_seconds.to_string()])
}

/// Whether a channel is publicly visible or invite-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelVisibility {
    /// Searchable; anyone can join without an invite.
    Open,
    /// Hidden; requires an invite to join.
    Private,
}

impl ChannelVisibility {
    /// Canonical string representation (matches DB enum and Nostr tags).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Private => "private",
        }
    }
}

impl fmt::Display for ChannelVisibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChannelVisibility {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "open" => Ok(Self::Open),
            "private" => Ok(Self::Private),
            other => Err(format!("unknown channel visibility: {other:?}")),
        }
    }
}

/// The role a person gets in a channel when nobody picks one
/// (`channels.join_role`): a self-join (kind:9021, or a kind:9000 self-add),
/// or a kind:9000 add with no `role` tag.
///
/// This never changes what a role can do. [`MemberRole`] permissions are the
/// same in every channel; this setting only decides admission. An open channel
/// with `Guest` is an **announce channel**: anyone can follow and read it, but
/// only people a member, admin or owner makes a member can write. In NIP-29
/// terms, `Guest` on an open channel is the `restricted` flag of kind:39000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelJoinRole {
    /// New people become members. The default, and today's behavior.
    Member,
    /// New people become guests: they can read and leave, not write.
    Guest,
    // There is deliberately no `Writer`: a write-only member is granted by an
    // owner or admin, never by joining. `FromStr` rejects "writer".
}

impl ChannelJoinRole {
    /// Canonical string representation (matches the DB column and Nostr tags).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Guest => "guest",
        }
    }

    /// Parse a stored value for an authorization decision. An unknown value
    /// is treated as [`ChannelJoinRole::Guest`], so it can never widen access.
    pub fn parse_fail_closed(value: &str) -> Self {
        value.parse().unwrap_or(Self::Guest)
    }

    /// The [`MemberRole`] this setting gives a new person.
    pub fn member_role(&self) -> MemberRole {
        match self {
            Self::Member => MemberRole::Member,
            Self::Guest => MemberRole::Guest,
        }
    }

    /// Whether a non-member who adds themselves may ask for `requested`.
    /// A joiner may ask for `join_role` or a lower role, never a higher one.
    /// `Bot` has member permissions, so it counts as `Member` here.
    pub fn allows_self_join_as(&self, requested: MemberRole) -> bool {
        match requested {
            MemberRole::Guest => true,
            MemberRole::Member | MemberRole::Bot => *self == Self::Member,
            // Only an owner or admin grants `writer`; no self-join gives it.
            MemberRole::Owner | MemberRole::Admin | MemberRole::Writer => false,
        }
    }
}

impl fmt::Display for ChannelJoinRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChannelJoinRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "member" => Ok(Self::Member),
            "guest" => Ok(Self::Guest),
            other => Err(format!("unknown channel join role: {other:?}")),
        }
    }
}

/// The facts a kind:9000 add or role change is decided on, for
/// [`decide_member_put`]. Every field must come from one consistent read: the
/// relay validator reads them for a fast, client-visible answer, and
/// `add_member` reads them again under the channel's membership lock, so the
/// stored role is always decided on current state.
#[derive(Debug, Clone, Copy)]
pub struct MemberPut<'a> {
    /// Whether the channel is private.
    pub private: bool,
    /// The channel's `join_role`.
    pub join_role: ChannelJoinRole,
    /// The channel's `admin_adds` setting: only owners and admins may add
    /// people or change roles, and nobody may join on their own.
    pub admin_adds: bool,
    /// The actor's active role, or `None` when the actor is not a member.
    pub actor_role: Option<MemberRole>,
    /// Whether the actor is adding themselves.
    pub target_is_actor: bool,
    /// The target's active stored role, or `None` when the target is not an
    /// active member. A soft-removed row is not an active role.
    pub target_role: Option<&'a str>,
    /// The role the event asks for, or `None` when it has no `role` tag.
    pub requested: Option<MemberRole>,
}

/// Why [`decide_member_put`] refused an add or role change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberPutDenial {
    /// A non-member tried to add someone to a private channel.
    NotAMember,
    /// A non-elevated actor asked for owner or admin.
    ElevatedRoleGrant,
    /// A non-elevated actor tried to grant the write-only `writer` role.
    WriterGrant,
    /// Only an owner may grant ownership or change an owner's role.
    OwnershipChange,
    /// A guest or writer, or a non-member where joining does not give
    /// `member`, tried to add someone else. Adding people is a full-channel
    /// write ([`MemberRole::can_write_channel`]).
    GuestCannotAdd,
    /// A non-member adding themselves asked for a role above `join_role`.
    SelfJoinAboveJoinRole,
    /// The actor may not change the target's active role.
    RoleChange,
    /// The channel has `admin_adds` on and the actor is not an owner or
    /// admin: they may not admit anyone, themselves included, or change a
    /// role.
    AdminOnlyAdds,
}

/// Decide a kind:9000 add or role change, and the role to store.
///
/// This is the one definition of the admission rules: a guest or writer never
/// adds anyone; only an owner or admin grants `writer` (and no joiner gets it);
/// a non-member adds others only where joining gives `member`; a
/// joiner gets `join_role` or a lower role it asks for; only owners and admins
/// grant admin, only owners grant ownership or change an owner's role;
/// and an active role changes only as
/// [`MemberRole::may_change_role`] allows. With no `role` tag, an active member
/// keeps their role and a new member gets `join_role`. With `admin_adds` on,
/// only owners and admins admit anyone or change a role; anyone else may only
/// repeat an active member's current role, which changes nothing.
///
/// A writer adding someone else is refused before any check that reads the
/// target, so its denial never depends on whether the target has a row.
///
/// Returns the role to store. The last-owner rule needs the owner count and
/// the target agent's `channel_add_policy` needs its own read; callers check
/// both separately.
pub fn decide_member_put(put: MemberPut<'_>) -> Result<MemberRole, MemberPutDenial> {
    let actor_elevated = put.actor_role.is_some_and(|role| role.is_elevated());
    if put.private && put.actor_role.is_none() {
        return Err(MemberPutDenial::NotAMember);
    }
    if put.requested == Some(MemberRole::Writer) && !actor_elevated {
        // Granting the write-only role, to someone new or as a role change, is
        // for owners and admins. A self-join never gets it either.
        return Err(MemberPutDenial::WriterGrant);
    }
    // A writer never adds anyone else, and is refused before every check that
    // reads the target's row, `admin_adds` included. A writer reads no roster,
    // so its denial must not depend on whether the target has a row, or the
    // refusal text tells it who is in the channel. (A guest reads the roster,
    // so its refusals keep their usual order.)
    if !put.target_is_actor && put.actor_role == Some(MemberRole::Writer) {
        return Err(MemberPutDenial::GuestCannotAdd);
    }
    if put.admin_adds && !actor_elevated {
        // A member's put that leaves an active member's role as it is stays
        // idempotent; anything else is an admission or a role change. A
        // non-member writes nothing here, as `non_member_may_post` says.
        let unchanged = put.actor_role.is_some()
            && put.target_role.is_some_and(|current| {
                put.requested
                    .is_none_or(|requested| requested.as_str() == current)
            });
        if !unchanged {
            return Err(MemberPutDenial::AdminOnlyAdds);
        }
    }

    if put.target_is_actor && put.actor_role.is_none() {
        // A joiner (open channels only; private ones are refused above).
        if put
            .requested
            .is_some_and(|role| !put.join_role.allows_self_join_as(role))
        {
            return Err(MemberPutDenial::SelfJoinAboveJoinRole);
        }
    } else if put.target_role.is_none()
        && put.requested.is_some_and(|role| role.is_elevated())
        && !actor_elevated
    {
        // Granting an elevated role to a new member. An active member's role
        // change is decided by `may_change_role` below.
        return Err(MemberPutDenial::ElevatedRoleGrant);
    }
    if !put.target_is_actor {
        let may_add = match put.actor_role {
            Some(role) => role.can_write_channel(),
            None => !put.admin_adds && put.join_role == ChannelJoinRole::Member,
        };
        if !may_add {
            return Err(MemberPutDenial::GuestCannotAdd);
        }
    }

    if put.actor_role != Some(MemberRole::Owner)
        && put.requested.is_some_and(|requested| {
            put.target_role != Some(requested.as_str())
                && (put.target_role == Some("owner") || requested == MemberRole::Owner)
        })
    {
        return Err(MemberPutDenial::OwnershipChange);
    }

    let Some(current) = put.target_role else {
        return Ok(put.requested.unwrap_or(put.join_role.member_role()));
    };
    let Some(requested) = put.requested else {
        // No role tag: an active member keeps their role.
        return current.parse().map_err(|_| MemberPutDenial::RoleChange);
    };
    if current == requested.as_str() {
        return Ok(requested);
    }
    // A stored role this build does not know is changed only by an elevated
    // actor.
    match current.parse::<MemberRole>() {
        Ok(current) if MemberRole::may_change_role(put.actor_role, current, requested) => {
            Ok(requested)
        }
        Ok(_) => Err(MemberPutDenial::RoleChange),
        Err(_) if actor_elevated => Ok(requested),
        Err(_) => Err(MemberPutDenial::RoleChange),
    }
}

/// The functional type of a channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelType {
    /// Linear message stream (the default).
    Stream,
    /// Threaded forum-style discussion.
    Forum,
    /// Direct message conversation.
    Dm,
    /// Internal workflow execution channel.
    Workflow,
    /// Access-control channel. The relay leaves it out of queries unless a
    /// filter names it, or asks for system channels with `#t:["system"]` on
    /// kinds 39000-39003.
    System,
    /// A named list of people (a Buzz group). Always open, so anyone in the
    /// community reads its name, description and members; by default only
    /// owners and admins add people (`admin_adds` is on unless turned off);
    /// and only people, never agents, are members. Like a system channel it is named-only: the relay
    /// leaves it out of queries unless a filter names it, or asks for groups
    /// with `#t:["group"]` on kinds 39000-39003.
    Group,
}

/// The channel types that every client knew before NIP-CL added new ones.
///
/// A client sees a channel only if it knows the channel's type. Queries that
/// do not ask for a type therefore return only these types. Every other type,
/// including any type added later, stays hidden unless a filter asks for it.
///
/// It is also the rule for membership notices (kind 44100/44101): a filter
/// without `#t` sees notices only about these types.
///
/// Frozen. Do not add a type here: a new type must stay hidden from clients
/// that do not know it, so it needs its own opt-in.
pub const LEGACY_CHANNEL_TYPES: [&str; 4] = ["stream", "forum", "dm", "workflow"];

impl ChannelType {
    /// Canonical string representation (matches DB enum and Nostr tags).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Forum => "forum",
            Self::Dm => "dm",
            Self::Workflow => "workflow",
            Self::System => "system",
            Self::Group => "group",
        }
    }

    /// Visibility of a new channel of this type when its create event has no
    /// `visibility` tag. A system channel holds access-control data, so it is
    /// private unless its creator asks for open.
    pub fn default_visibility(&self) -> ChannelVisibility {
        match self {
            Self::System => ChannelVisibility::Private,
            Self::Stream | Self::Forum | Self::Dm | Self::Workflow | Self::Group => {
                ChannelVisibility::Open
            }
        }
    }
}

impl fmt::Display for ChannelType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChannelType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "stream" => Ok(Self::Stream),
            "forum" => Ok(Self::Forum),
            "dm" => Ok(Self::Dm),
            "workflow" => Ok(Self::Workflow),
            "system" => Ok(Self::System),
            "group" => Ok(Self::Group),
            other => Err(format!("unknown channel type: {other:?}")),
        }
    }
}

/// A member's role within a channel.
///
/// The hierarchy for permission checks is: Owner > Admin > Member > Guest.
/// Bot and Writer are **separate designations** — they are not part of the
/// linear hierarchy. Do not ask "at least guest" to decide whether a role can
/// read: use [`MemberRole::can_read`], [`MemberRole::can_post`] and
/// [`MemberRole::can_write_channel`], which state each authority explicitly.
/// Use [`MemberRole::permission_level`] for numeric comparisons in authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberRole {
    /// Full control — can manage members and delete the channel.
    Owner,
    /// Can manage members and channel settings.
    Admin,
    /// Standard participant.
    Member,
    /// Read-only external participant.
    Guest,
    /// Automated agent or integration (not in the role hierarchy).
    Bot,
    /// Write-only participant, for integrations that post into a private
    /// channel. It can post chat messages, reply, react, and edit or delete its
    /// own events, and it can leave. It cannot read the channel: no events,
    /// member list, metadata, search, canvas, git or huddles, and no channel
    /// content is pushed to it. Membership notices about its own membership
    /// (kinds 44100 and 44101) are still delivered. Only an owner or admin
    /// grants it. Not in the role hierarchy.
    Writer,
}

impl MemberRole {
    /// Canonical string representation (matches DB enum and Nostr tags).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Member => "member",
            Self::Guest => "guest",
            Self::Bot => "bot",
            Self::Writer => "writer",
        }
    }

    /// Elevated roles that only existing owners/admins may grant.
    pub fn is_elevated(&self) -> bool {
        matches!(self, Self::Owner | Self::Admin)
    }

    /// Whether a membership with this role carries read authority: events,
    /// member list, metadata, search, canvas, git, huddles, push and
    /// notifications. Every role except [`MemberRole::Writer`] does. A writer
    /// still reads whatever a non-member reads in an open channel; that comes
    /// from the channel being open, not from the membership.
    pub fn can_read(&self) -> bool {
        !matches!(self, Self::Writer)
    }

    /// Whether this role may post chat messages and replies, react, and edit
    /// or delete its own events. Every role except [`MemberRole::Guest`] may,
    /// and a bot counts as a member. This is the narrow write authority a
    /// [`MemberRole::Writer`] has; topic, adding people, git push, canvas and
    /// the rest of a channel's writes need [`MemberRole::can_write_channel`].
    pub fn can_post(&self) -> bool {
        !matches!(self, Self::Guest)
    }

    /// Whether this role may do every channel write: what [`Self::can_post`]
    /// allows plus change topic, add people, push to git, edit canvas, save
    /// workflows and join huddles. The same in every channel: a guest or
    /// writer may not, and a bot counts as a member.
    pub fn can_write_channel(&self) -> bool {
        !matches!(self, Self::Guest | Self::Writer)
    }

    /// Whether an actor whose active role is `actor` may change another
    /// active member's role from `current` to `requested`.
    ///
    /// Owners may make any change (the last-owner rule is checked separately).
    /// Admins may change roles other than owner, but cannot grant ownership.
    /// Any other active member who may write in the channel
    /// ([`Self::can_write_channel`]) may make a guest a member: the same
    /// authority they have to add a new member. This holds for agents too; a
    /// later restricted-agent level may limit it. Nobody else may change a
    /// role; a guest or writer cannot promote anyone, including themselves.
    ///
    /// Granting `writer`, and changing a writer's role, is for an owner or
    /// admin only (never a member, who may still promote a guest).
    pub fn may_change_role(
        actor: Option<MemberRole>,
        current: MemberRole,
        requested: MemberRole,
    ) -> bool {
        let Some(actor) = actor else {
            return false;
        };
        actor == Self::Owner
            || (actor == Self::Admin && current != Self::Owner && requested != Self::Owner)
            || (actor.can_write_channel()
                && current == Self::Guest
                && matches!(requested, Self::Member | Self::Bot))
    }

    /// Numeric permission level for authorization comparisons.
    ///
    /// Higher = more privileged. Bot and Writer return 0 (must use explicit
    /// grants). Never use it to decide read access: use [`Self::can_read`].
    /// Use `role.permission_level() >= required.permission_level()` for checks.
    pub fn permission_level(self) -> u8 {
        match self {
            Self::Owner => 4,
            Self::Admin => 3,
            Self::Member => 2,
            Self::Guest => 1,
            Self::Bot | Self::Writer => 0,
        }
    }

    /// Returns true if this role meets or exceeds the required role's permission level.
    ///
    /// Bot never meets any requirement (returns false for all non-Bot requirements).
    /// Writer meets only a requirement of Writer: it never passes `Guest`, so a
    /// "guest or better" check cannot grant it read access.
    pub fn has_at_least(self, required: MemberRole) -> bool {
        if self == Self::Writer || required == Self::Writer {
            return self == required;
        }
        self.permission_level() >= required.permission_level()
    }
}

impl fmt::Display for MemberRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MemberRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "owner" => Ok(Self::Owner),
            "admin" => Ok(Self::Admin),
            "member" => Ok(Self::Member),
            "guest" => Ok(Self::Guest),
            "bot" => Ok(Self::Bot),
            "writer" => Ok(Self::Writer),
            other => Err(format!("unknown member role: {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        canonical_channel_name, channel_name_error, channel_type_from_group_state_tags,
        decide_member_put, group_handle_candidate, group_handle_from_name,
        group_state_identity_tags, parse_channel_labels, parse_group_handle, ChannelJoinRole,
        ChannelLabelError, ChannelType, MemberPut, MemberPutDenial, MemberRole,
        DEFAULT_GROUP_HANDLE, GROUP_HANDLE_INVALID, LEGACY_CHANNEL_TYPES, MAX_CHANNEL_LABELS,
        RESERVED_CHANNEL_LABELS,
    };

    #[test]
    fn channel_names_require_content_without_rewriting_unicode() {
        // Identical fixture in buzz-app: src/features/relay/channel-names.fixture.json.
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/channel-names.json")).unwrap();
        for name in cases["invalid"].as_array().unwrap() {
            let name = name.as_str().unwrap();
            assert!(channel_name_error(name).is_some(), "accepted {name:?}");
        }
        for name in cases["valid"].as_array().unwrap() {
            let name = name.as_str().unwrap();
            assert_eq!(channel_name_error(name), None, "rejected {name:?}");
            assert_eq!(canonical_channel_name(name), name);
        }
    }

    #[test]
    fn channel_name_error_matches_the_column_limit() {
        assert_eq!(
            channel_name_error("  ## "),
            Some("channel name is required")
        );
        assert_eq!(channel_name_error(&"é".repeat(255)), None);
        assert_eq!(channel_name_error(&format!("# {}", "a".repeat(255))), None);
        assert!(channel_name_error(&"a".repeat(256)).is_some());
    }

    #[test]
    fn only_the_types_from_before_nip_cl_are_legacy() {
        for name in LEGACY_CHANNEL_TYPES {
            let _: ChannelType = name.parse().expect("legacy type parses");
        }
        assert!(!LEGACY_CHANNEL_TYPES.contains(&ChannelType::System.as_str()));
        assert!(!LEGACY_CHANNEL_TYPES.contains(&ChannelType::Group.as_str()));
    }

    /// Every channel type name is reserved, so a label cannot pose as a type.
    /// The `match` has no wildcard: a new `ChannelType` variant does not
    /// compile until it is added to `ALL` here, and then this test fails
    /// until its name is in `RESERVED_CHANNEL_LABELS`.
    #[test]
    fn every_channel_type_name_is_a_reserved_label() {
        const ALL: [ChannelType; 6] = [
            ChannelType::Stream,
            ChannelType::Forum,
            ChannelType::Dm,
            ChannelType::Workflow,
            ChannelType::System,
            ChannelType::Group,
        ];
        for channel_type in ALL {
            match channel_type {
                ChannelType::Stream
                | ChannelType::Forum
                | ChannelType::Dm
                | ChannelType::Workflow
                | ChannelType::System
                | ChannelType::Group => {}
            }
            assert!(
                RESERVED_CHANNEL_LABELS.contains(&channel_type.as_str()),
                "{channel_type:?} is not a reserved label"
            );
        }
    }

    #[test]
    fn desktop_solo_creation_preserves_mobile_identity_contract() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../test-fixtures/solo-creation.json"))
                .expect("Solo creation fixture");
        let tags: Vec<Vec<String>> = serde_json::from_value(fixture["creation"]["tags"].clone())
            .expect("captured production command tags");
        let labels = super::parse_channel_labels(
            tags.iter()
                .filter(|tag| tag[0] == "t")
                .map(|tag| tag[1].as_str()),
        )
        .expect("valid creation labels");
        let channel_type = tags
            .iter()
            .find(|tag| tag[0] == "channel_type")
            .expect("creation type")[1]
            .as_str();
        let creator =
            hex::decode(fixture["creator"].as_str().expect("creator")).expect("creator hex");
        let actual: Vec<Vec<String>> = group_state_identity_tags(channel_type, &labels, &creator)
            .expect("relay identity tags")
            .into_iter()
            .map(|tag| tag.to_vec())
            .collect();
        assert_eq!(
            serde_json::to_value(actual).expect("identity JSON"),
            fixture["identity_tags"]
        );
    }

    #[test]
    fn group_state_identity_tags_put_the_type_first_then_labels_then_the_creator() {
        let creator = [0xab; 32];
        let labels = vec!["workspace".to_string(), "team:core".to_string()];
        let built = group_state_identity_tags("forum", &labels, &creator).expect("valid tags");
        assert_eq!(channel_type_from_group_state_tags(&built), Some("forum"));
        let tags: Vec<Vec<String>> = built.into_iter().map(|tag| tag.to_vec()).collect();
        assert_eq!(
            tags,
            vec![
                vec!["t".to_string(), "forum".to_string()],
                vec!["t".to_string(), "workspace".to_string()],
                vec!["t".to_string(), "team:core".to_string()],
                vec!["P".to_string(), "ab".repeat(32)],
            ]
        );
    }

    #[test]
    fn channel_labels_accept_the_allowed_alphabet_and_drop_duplicates() {
        assert_eq!(
            parse_channel_labels(["agent-attention", "v1.2:x", "agent-attention"]),
            Ok(vec!["agent-attention".to_string(), "v1.2:x".to_string()])
        );
        assert_eq!(
            parse_channel_labels(["a".repeat(64).as_str()]),
            Ok(vec!["a".repeat(64)])
        );
    }

    #[test]
    fn channel_labels_refuse_bad_characters_lengths_and_type_names() {
        for bad in ["Upper", "has space", "under_score", "emoji🙂"] {
            assert_eq!(
                parse_channel_labels([bad]),
                Err(ChannelLabelError::Invalid(bad.to_string()))
            );
        }
        let long = "a".repeat(65);
        assert_eq!(
            parse_channel_labels([long.as_str()]),
            Err(ChannelLabelError::Invalid(long.clone()))
        );
        for reserved in ["stream", "forum", "dm", "workflow", "system", "group"] {
            assert_eq!(
                parse_channel_labels([reserved]),
                Err(ChannelLabelError::Reserved(reserved.to_string()))
            );
        }
    }

    #[test]
    fn channel_labels_cap_the_distinct_count() {
        let names: Vec<String> = (0..=MAX_CHANNEL_LABELS).map(|i| format!("l{i}")).collect();
        assert_eq!(
            parse_channel_labels(names.iter().map(String::as_str)),
            Err(ChannelLabelError::TooMany)
        );
        assert_eq!(
            parse_channel_labels(names[..MAX_CHANNEL_LABELS].iter().map(String::as_str))
                .map(|labels| labels.len()),
            Ok(MAX_CHANNEL_LABELS)
        );
        // Nine tags with one repeat are 8 distinct labels.
        let mut repeated: Vec<&str> = names[..MAX_CHANNEL_LABELS]
            .iter()
            .map(String::as_str)
            .collect();
        repeated.push(repeated[0]);
        assert_eq!(
            parse_channel_labels(repeated).map(|labels| labels.len()),
            Ok(MAX_CHANNEL_LABELS)
        );
    }

    #[test]
    fn empty_labels_clear_and_cannot_mix_with_labels() {
        assert_eq!(parse_channel_labels([""]), Ok(Vec::new()));
        assert_eq!(parse_channel_labels(["", ""]), Ok(Vec::new()));
        assert_eq!(
            parse_channel_labels(["", "workspace"]),
            Err(ChannelLabelError::ClearWithOthers)
        );
    }

    #[test]
    fn join_role_parses_known_values_and_fails_closed() {
        assert_eq!("member".parse(), Ok(ChannelJoinRole::Member));
        assert_eq!("guest".parse(), Ok(ChannelJoinRole::Guest));
        assert!("announce".parse::<ChannelJoinRole>().is_err());
        assert_eq!(
            ChannelJoinRole::parse_fail_closed("member"),
            ChannelJoinRole::Member
        );
        // A write-only member is granted by an owner or admin, never by
        // joining, so `writer` is not a join role.
        assert!("writer".parse::<ChannelJoinRole>().is_err());
        for unknown in ["", "Member", "everyone", "bot", "writer", "member "] {
            assert_eq!(
                ChannelJoinRole::parse_fail_closed(unknown),
                ChannelJoinRole::Guest,
                "{unknown:?}"
            );
        }
        assert_eq!(ChannelJoinRole::Member.member_role(), MemberRole::Member);
        assert_eq!(ChannelJoinRole::Guest.member_role(), MemberRole::Guest);
    }

    #[test]
    fn a_joiner_may_ask_for_join_role_or_lower() {
        use MemberRole::*;
        for (join_role, requested, allowed) in [
            (ChannelJoinRole::Member, Guest, true),
            (ChannelJoinRole::Member, Member, true),
            (ChannelJoinRole::Member, Bot, true),
            (ChannelJoinRole::Member, Admin, false),
            (ChannelJoinRole::Member, Owner, false),
            (ChannelJoinRole::Member, Writer, false),
            (ChannelJoinRole::Guest, Writer, false),
            (ChannelJoinRole::Guest, Guest, true),
            (ChannelJoinRole::Guest, Member, false),
            (ChannelJoinRole::Guest, Bot, false),
            (ChannelJoinRole::Guest, Admin, false),
            (ChannelJoinRole::Guest, Owner, false),
        ] {
            assert_eq!(
                join_role.allows_self_join_as(requested),
                allowed,
                "{join_role} {requested}"
            );
        }
    }

    #[test]
    fn role_authorities_are_explicit() {
        use MemberRole::*;
        // (role, can_read, can_post, can_write_channel)
        for (role, read, post, write) in [
            (Owner, true, true, true),
            (Admin, true, true, true),
            (Member, true, true, true),
            (Bot, true, true, true),
            (Guest, true, false, false),
            (Writer, false, true, false),
        ] {
            assert_eq!(role.can_read(), read, "{role} can_read");
            assert_eq!(role.can_post(), post, "{role} can_post");
            assert_eq!(role.can_write_channel(), write, "{role} can_write_channel");
            assert_eq!(role.as_str().parse(), Ok(role), "{role} round trip");
        }
        assert_eq!("writer".parse(), Ok(Writer));
        // A writer never passes a hierarchy check that could be read as read
        // access, and does not meet Bot's level by accident either.
        for required in [Owner, Admin, Member, Guest, Bot] {
            assert!(!Writer.has_at_least(required), "{required}");
        }
        assert!(Writer.has_at_least(Writer));
        assert!(!Guest.has_at_least(Writer));
        assert!(!Writer.is_elevated());
    }

    #[test]
    fn role_changes_respect_owner_precedence_and_guest_promotion() {
        use MemberRole::*;
        const ALL: [MemberRole; 6] = [Owner, Admin, Member, Guest, Bot, Writer];
        for actor in [Owner, Admin] {
            for current in ALL {
                for requested in ALL {
                    assert_eq!(
                        MemberRole::may_change_role(Some(actor), current, requested),
                        actor == Owner || (current != Owner && requested != Owner),
                        "{actor}: {current} -> {requested}"
                    );
                }
            }
        }
        for actor in [Member, Bot] {
            for current in ALL {
                for requested in ALL {
                    let promotes_guest = current == Guest && matches!(requested, Member | Bot);
                    assert_eq!(
                        MemberRole::may_change_role(Some(actor), current, requested),
                        promotes_guest,
                        "{actor}: {current} -> {requested}"
                    );
                }
            }
        }
        // A guest or a writer cannot change anyone's role, nor their own, and
        // a member or bot cannot grant or remove writer (checked above: only
        // guest promotion is allowed for them).
        for actor in [None, Some(Guest), Some(Writer)] {
            for current in ALL {
                for requested in ALL {
                    assert!(!MemberRole::may_change_role(actor, current, requested));
                }
            }
        }
    }

    #[test]
    fn admins_cannot_acquire_or_change_ownership_through_member_put() {
        use MemberRole::*;
        // New members, existing members (including self), and unknown stored
        // roles must all use the same ownership boundary. Unchanged roles are
        // still idempotent, and omitting the role still preserves it.
        for target_role in [None, Some("member"), Some("admin"), Some("future_role")] {
            for target_is_actor in [false, true] {
                let put = MemberPut {
                    private: true,
                    join_role: ChannelJoinRole::Member,
                    admin_adds: false,
                    actor_role: Some(Admin),
                    target_is_actor,
                    target_role,
                    requested: Some(Owner),
                };
                assert_eq!(
                    decide_member_put(put),
                    Err(MemberPutDenial::OwnershipChange)
                );
                assert_eq!(
                    decide_member_put(MemberPut {
                        actor_role: Some(Owner),
                        ..put
                    }),
                    Ok(Owner)
                );
            }
        }
        for requested in [
            Some(Admin),
            Some(Member),
            Some(Bot),
            Some(Guest),
            Some(Owner),
            None,
        ] {
            let result = decide_member_put(MemberPut {
                private: true,
                join_role: ChannelJoinRole::Member,
                admin_adds: false,
                actor_role: Some(Admin),
                target_is_actor: false,
                target_role: Some("owner"),
                requested,
            });
            let expected = if requested.is_none() || requested == Some(Owner) {
                Ok(Owner)
            } else {
                Err(MemberPutDenial::OwnershipChange)
            };
            assert_eq!(result, expected, "requested {requested:?}");
        }
    }

    /// With `admin_adds` on, only owners and admins admit anyone or change a
    /// role, in open and private channels alike; anyone else may only repeat
    /// an active member's current role. Off, the same puts follow the usual
    /// rules.
    #[test]
    fn admin_adds_leaves_admission_to_owners_and_admins() {
        use MemberRole::*;
        let denied = Err(MemberPutDenial::AdminOnlyAdds);
        // (private, actor_role, target_is_actor, target_role, requested, expected with admin_adds)
        type Case<'a> = (
            bool,
            Option<MemberRole>,
            bool,
            Option<&'a str>,
            Option<MemberRole>,
            Result<MemberRole, MemberPutDenial>,
        );
        let cases: &[Case] = &[
            // A non-member joining an open channel, with or without a role tag.
            (false, None, true, None, None, denied),
            (false, None, true, None, Some(Guest), denied),
            // A non-member adding someone else to an open channel, or naming
            // an active member with or without their current role.
            (false, None, false, None, None, denied),
            (false, None, false, Some("member"), None, denied),
            (false, None, false, Some("member"), Some(Member), denied),
            // Members, bots and guests adding someone new.
            (false, Some(Member), false, None, None, denied),
            (true, Some(Member), false, None, Some(Guest), denied),
            (false, Some(Bot), false, None, None, denied),
            (false, Some(Guest), false, None, None, denied),
            // A writer never adds anyone, and is told so before the
            // `admin_adds` check reads the target's row.
            (
                true,
                Some(Writer),
                false,
                Some("member"),
                None,
                Err(MemberPutDenial::GuestCannotAdd),
            ),
            // A member promoting a guest: a role change.
            (
                false,
                Some(Member),
                false,
                Some("guest"),
                Some(Member),
                denied,
            ),
            // Repeating an active member's role, or no role tag, changes nothing.
            (
                false,
                Some(Member),
                false,
                Some("member"),
                Some(Member),
                Ok(Member),
            ),
            (false, Some(Member), false, Some("guest"), None, Ok(Guest)),
            (
                false,
                Some(Guest),
                true,
                Some("guest"),
                Some(Guest),
                Ok(Guest),
            ),
            // A private channel still answers a non-member first.
            (
                true,
                None,
                true,
                None,
                None,
                Err(MemberPutDenial::NotAMember),
            ),
            // Owners and admins admit and change roles as before.
            (false, Some(Admin), false, None, None, Ok(Member)),
            (true, Some(Admin), false, None, Some(Guest), Ok(Guest)),
            (
                false,
                Some(Admin),
                false,
                Some("guest"),
                Some(Member),
                Ok(Member),
            ),
            (true, Some(Owner), false, None, Some(Admin), Ok(Admin)),
        ];
        for &(private, actor_role, target_is_actor, target_role, requested, expected) in cases {
            let put = MemberPut {
                private,
                join_role: ChannelJoinRole::Member,
                admin_adds: true,
                actor_role,
                target_is_actor,
                target_role,
                requested,
            };
            let case = format!(
                "private {private} actor {actor_role:?} self {target_is_actor} \
                 target {target_role:?} requested {requested:?}"
            );
            assert_eq!(decide_member_put(put), expected, "{case}");
            if expected == denied {
                assert_ne!(
                    decide_member_put(MemberPut {
                        admin_adds: false,
                        ..put
                    }),
                    denied,
                    "off: {case}"
                );
            }
        }
    }

    #[test]
    fn only_owners_and_admins_grant_or_change_writer() {
        use MemberRole::*;
        let put = |actor_role, target_role, requested, target_is_actor, join_role| MemberPut {
            private: true,
            join_role,
            admin_adds: false,
            actor_role,
            target_is_actor,
            target_role,
            requested,
        };
        for actor in [Owner, Admin] {
            // Add a new writer, make a member a writer, and make a writer a
            // member again.
            for (target_role, requested) in [
                (None, Writer),
                (Some("member"), Writer),
                (Some("guest"), Writer),
                (Some("writer"), Member),
            ] {
                assert_eq!(
                    decide_member_put(put(
                        Some(actor),
                        target_role,
                        Some(requested),
                        false,
                        ChannelJoinRole::Member
                    )),
                    Ok(requested),
                    "{actor}: {target_role:?} -> {requested}"
                );
            }
        }
        for actor in [Member, Bot, Guest, Writer] {
            for (target_role, requested) in [
                (None, Writer),
                (Some("member"), Writer),
                (Some("guest"), Writer),
                (Some("writer"), Member),
                (Some("writer"), Guest),
                (Some("writer"), Writer),
            ] {
                let result = decide_member_put(put(
                    Some(actor),
                    target_role,
                    Some(requested),
                    false,
                    ChannelJoinRole::Member,
                ));
                // Even re-asserting an existing writer is a grant request.
                if requested == Writer {
                    assert_eq!(result, Err(MemberPutDenial::WriterGrant));
                } else {
                    assert!(result.is_err(), "{actor}: {target_role:?} -> {requested}");
                }
            }
        }
        // Nobody asks for writer by joining, on any join_role, or by adding
        // themselves while a member, guest or writer.
        for join_role in [ChannelJoinRole::Member, ChannelJoinRole::Guest] {
            let joiner = MemberPut {
                private: false,
                ..put(None, None, Some(Writer), true, join_role)
            };
            assert_eq!(
                decide_member_put(joiner),
                Err(MemberPutDenial::WriterGrant),
                "{join_role}"
            );
        }
        for actor in [Member, Bot, Guest, Writer] {
            assert!(decide_member_put(put(
                Some(actor),
                Some(actor.as_str()),
                Some(Writer),
                true,
                ChannelJoinRole::Member
            ))
            .is_err());
        }
        // A writer does not read like a joiner: with no role tag it keeps its
        // role, but it cannot add other people or change roles.
        assert_eq!(
            decide_member_put(put(
                Some(Admin),
                Some("writer"),
                None,
                false,
                ChannelJoinRole::Member
            )),
            Ok(Writer)
        );
        assert_eq!(
            decide_member_put(put(
                Some(Writer),
                None,
                Some(Member),
                false,
                ChannelJoinRole::Member
            )),
            Err(MemberPutDenial::GuestCannotAdd)
        );
        assert_eq!(
            decide_member_put(put(
                Some(Writer),
                Some("guest"),
                Some(Member),
                false,
                ChannelJoinRole::Member
            )),
            Err(MemberPutDenial::GuestCannotAdd)
        );
    }

    /// A writer adding anyone else gets the same denial whether or not the
    /// target has a row, for every role the event can ask for. A writer reads
    /// no roster, so a denial that varied with the target would tell it who
    /// is in a private channel, one `p` tag at a time.
    ///
    /// Mutation: run the elevated-grant or `admin_adds` check before the
    /// writer refusal in `decide_member_put` and a writer's `admin` request
    /// for an absent target is refused as `ElevatedRoleGrant` or
    /// `AdminOnlyAdds`, not `GuestCannotAdd`.
    #[test]
    fn a_refused_adder_is_refused_the_same_for_every_target() {
        use MemberRole::*;
        let targets = [
            None,
            Some("owner"),
            Some("admin"),
            Some("member"),
            Some("bot"),
            Some("guest"),
            Some("writer"),
        ];
        let requests = [
            None,
            Some(Guest),
            Some(Member),
            Some(Bot),
            Some(Admin),
            Some(Owner),
            Some(Writer),
        ];
        // (private, join_role, actor_role, admin_adds): a writer of a private
        // or open channel, also with `admin_adds` on, whose own check reads
        // the target's row. A guest or a non-member of an open channel can
        // read the roster, so their refusals need not match.
        let refused = [
            (true, ChannelJoinRole::Member, Some(Writer), false),
            (false, ChannelJoinRole::Guest, Some(Writer), false),
            (false, ChannelJoinRole::Member, Some(Writer), false),
            (true, ChannelJoinRole::Member, Some(Writer), true),
            (false, ChannelJoinRole::Member, Some(Writer), true),
        ];
        for (private, join_role, actor_role, admin_adds) in refused {
            for requested in requests {
                let decide = |target_role| {
                    decide_member_put(MemberPut {
                        private,
                        join_role,
                        admin_adds,
                        actor_role,
                        target_is_actor: false,
                        target_role,
                        requested,
                    })
                };
                // Several `p` tags in one event are decided one by one, so
                // every person named gets the answer the absent one gets.
                let absent = decide(None);
                let expected = if requested == Some(Writer) {
                    MemberPutDenial::WriterGrant
                } else {
                    MemberPutDenial::GuestCannotAdd
                };
                assert_eq!(
                    absent,
                    Err(expected),
                    "private {private} actor {actor_role:?} requested {requested:?}"
                );
                for target_role in targets {
                    assert_eq!(
                        decide(target_role),
                        absent,
                        "private {private} actor {actor_role:?} requested \
                         {requested:?} target {target_role:?}"
                    );
                }
            }
        }
        // A writer re-adding itself with no role tag is not refused as an
        // adder: it keeps its role.
        assert_eq!(
            decide_member_put(MemberPut {
                private: true,
                join_role: ChannelJoinRole::Member,
                admin_adds: false,
                actor_role: Some(Writer),
                target_is_actor: true,
                target_role: Some("writer"),
                requested: None,
            }),
            Ok(Writer)
        );
    }

    #[test]
    fn channel_names_trim_whitespace_and_drop_all_leading_hashes() {
        assert_eq!(canonical_channel_name("channel"), "channel");
        assert_eq!(canonical_channel_name("#channel"), "channel");
        assert_eq!(canonical_channel_name("###channel"), "channel");
        assert_eq!(canonical_channel_name("  ###channel  "), "channel");
        assert_eq!(canonical_channel_name("# channel"), "channel");
        assert_eq!(canonical_channel_name("### channel  "), "channel");
        assert_eq!(canonical_channel_name("  ###  "), "");
        assert_eq!(canonical_channel_name("# #"), "");
        assert_eq!(canonical_channel_name("### ###"), "");
        assert_eq!(canonical_channel_name("channel#topic"), "channel#topic");
    }

    /// A handle is stored lowercase without its `@`, and only `[a-z0-9-]`
    /// up to 64 characters is accepted.
    #[test]
    fn group_handles_parse_to_their_stored_form() {
        assert_eq!(parse_group_handle("design").as_deref(), Ok("design"));
        assert_eq!(
            parse_group_handle("@Design-Team2").as_deref(),
            Ok("design-team2")
        );
        assert_eq!(parse_group_handle(&"a".repeat(64)).map(|h| h.len()), Ok(64));
        for bad in [
            "",
            "@",
            "design team",
            "design_team",
            "dé",
            "a.b",
            &"a".repeat(65),
        ] {
            assert_eq!(
                parse_group_handle(bad),
                Err(GROUP_HANDLE_INVALID),
                "{bad:?}"
            );
        }
    }

    /// The default handle keeps a name's ASCII letters and digits and joins
    /// the rest with single dashes; it always parses as a handle.
    #[test]
    fn default_group_handle_comes_from_the_name() {
        for (name, handle) in [
            ("Design", Some("design")),
            ("Design Team", Some("design-team")),
            ("  #iOS  Platform / Core!! ", Some("ios-platform-core")),
            ("design-team", Some("design-team")),
            ("Café crew", Some("caf-crew")),
            ("🎨🎨", None),
            ("", None),
        ] {
            let derived = group_handle_from_name(name);
            assert_eq!(derived, handle.unwrap_or(DEFAULT_GROUP_HANDLE), "{name:?}");
            assert_eq!(parse_group_handle(&derived), Ok(derived.clone()));
        }
        let long = format!("{} tail", "a".repeat(63));
        assert_eq!(group_handle_from_name(&long), "a".repeat(63));
    }

    /// Suffixed candidates stay valid handles of at most 64 characters.
    #[test]
    fn group_handle_candidates_fit_with_their_suffix() {
        assert_eq!(group_handle_candidate("design", 1), "design");
        assert_eq!(group_handle_candidate("design", 2), "design-2");
        let long = format!("{}-b", "a".repeat(61));
        let candidate = group_handle_candidate(&long, 12);
        assert_eq!(candidate, format!("{}-12", "a".repeat(61)));
        assert_eq!(parse_group_handle(&candidate), Ok(candidate.clone()));
        let full = "a".repeat(64);
        assert_eq!(group_handle_candidate(&full, 3).len(), 64);
        // Input that is not ASCII is cut on a character boundary.
        let wide = "é".repeat(64);
        assert_eq!(group_handle_candidate(&wide, 3).chars().count(), 64);
        assert_eq!(group_handle_candidate(&wide, 1).chars().count(), 64);
    }
}
