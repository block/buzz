//! The data a store call touches.

use buzz_core::CommunityId;
use nostr::PublicKey;
use uuid::Uuid;

use crate::{DbError, Result};

/// The channel id of a community's home: the rows that belong to the
/// community but to no channel.
///
/// It is the all-zero UUID. Channel creation rejects it, so no real channel
/// can take it. A [`Scope::Home`] key uses it as its channel part, so every
/// tenant row has a full community and channel key.
pub const HOME_CHANNEL_ID: Uuid = Uuid::nil();

/// A stored `channel_id` as the rest of the code sees it: `None` for a row
/// with no channel.
///
/// Channel-less rows in `events`, `event_mentions` and the moderation tables
/// store either NULL (older rows) or [`HOME_CHANNEL_ID`]. Both read as `None`,
/// so callers keep one representation while the stored one changes.
pub fn channel_from_db(channel_id: Option<Uuid>) -> Option<Uuid> {
    channel_id.filter(|id| *id != HOME_CHANNEL_ID)
}

/// The `channel_id` to store for a row whose channel is `channel_id`:
/// [`HOME_CHANNEL_ID`] for a channel-less row, so new rows never store NULL.
///
/// The inverse of [`channel_from_db`] for new rows. Writers keep `None` in
/// Rust (lock keys, floor checks and fan-out keys are unchanged) and convert
/// only where they bind the column.
pub(crate) fn channel_to_db(channel_id: Option<Uuid>) -> Uuid {
    channel_id.unwrap_or(HOME_CHANNEL_ID)
}

/// SQL that matches a channel-less row on `{column}`: NULL or
/// [`HOME_CHANNEL_ID`]. For `QueryBuilder` callers; static queries spell the
/// same test inline.
pub(crate) fn channel_less_sql(column: &str) -> String {
    format!("({column} IS NULL OR {column} = '00000000-0000-0000-0000-000000000000'::uuid)")
}

/// The data a store call touches.
///
/// A store call names one scope, so the caller states which rows it reads or
/// writes. Each scope maps to one key, to an explicit list of keys, or to the
/// whole community:
///
/// | Scope | Rows | Key |
/// |---|---|---|
/// | [`Scope::Channel`] | One channel's rows: events, thread metadata, reactions, read state, channel membership | community + channel |
/// | [`Scope::User`] | One user's index rows in a community: mentions, notices, "my channels" | community + pubkey |
/// | [`Scope::Home`] | Small community-wide rows that are listed together: roster, bans, invites, tokens, channel-less events | community + [`HOME_CHANNEL_ID`] |
/// | [`Scope::Channels`] | An explicit list of channels, such as a REQ over the viewer's readable channels | the listed channel keys |
/// | [`Scope::Community`] | Rows in any channel of the community, found without a channel key: an unpinned query, a bulk scan, a cross-channel cleanup | every key in the community |
/// | [`Scope::Fleet`] | Background work across communities. Operator-global tables move to [`crate::ControlPlane`], whose calls take no scope | none; the call reads every community |
///
/// [`Scope::Home`] and [`Scope::Community`] are different. A home call
/// touches one key. A community call touches every key in the community, so
/// it is the list of calls that still need work before the data can be split
/// by channel.
///
/// A write transaction ([`crate::CommunityTx`]) takes a [`WriteScope`], which
/// has no variant for [`Scope::Channels`] or [`Scope::Fleet`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// One channel in a community.
    Channel(CommunityId, Uuid),
    /// One user's rows in a community.
    User(CommunityId, PublicKey),
    /// The community's home: rows with no channel.
    Home(CommunityId),
    /// An explicit list of channels in a community.
    Channels(CommunityId, Vec<Uuid>),
    /// Rows in any channel of a community, found without a channel key.
    Community(CommunityId),
    /// Work across communities.
    Fleet,
}

impl Scope {
    /// The community this scope is inside, or `None` for [`Scope::Fleet`].
    pub fn community(&self) -> Option<CommunityId> {
        match self {
            Self::Channel(community, _)
            | Self::User(community, _)
            | Self::Home(community)
            | Self::Channels(community, _)
            | Self::Community(community) => Some(*community),
            Self::Fleet => None,
        }
    }

    /// [`Scope::Channel`] for a row in a channel, [`Scope::Home`] for a row
    /// with no channel. For callers that hold an optional channel id, such as
    /// an event write.
    pub fn channel_or_home(community: CommunityId, channel: Option<Uuid>) -> Self {
        match channel {
            Some(channel) => Self::Channel(community, channel),
            None => Self::Home(community),
        }
    }

    /// The community of any scope except [`Scope::Fleet`].
    ///
    /// For calls that find rows by an id that already fixes their place,
    /// such as an event id. The caller passes the most specific scope it
    /// knows.
    pub(crate) fn community_key(&self) -> Result<CommunityId> {
        self.community().ok_or_else(|| self.wrong("a community"))
    }

    /// Whether a row stored with `channel` (the raw `channel_id` column) is in
    /// the channels this scope names.
    ///
    /// A [`Scope::Channel`] holds only its channel, a [`Scope::Home`] only
    /// channel-less rows (NULL or [`HOME_CHANNEL_ID`]), and a [`Scope::Channels`]
    /// only the listed channels. [`Scope::Community`] and [`Scope::User`] name no
    /// channel, so they hold every row. A lookup by event id applies this to the
    /// row it found, so an id from another channel reads as missing.
    pub(crate) fn holds_channel(&self, channel: Option<Uuid>) -> bool {
        let channel = channel_from_db(channel);
        match self {
            Self::Channel(_, wanted) => channel == Some(*wanted),
            Self::Home(_) => channel.is_none(),
            Self::Channels(_, list) => list.contains(&channel.unwrap_or(HOME_CHANNEL_ID)),
            Self::Community(_) | Self::User(..) => true,
            Self::Fleet => false,
        }
    }

    /// The community and channel of a [`Scope::Channel`].
    pub(crate) fn channel_key(&self) -> Result<(CommunityId, Uuid)> {
        match self {
            Self::Channel(community, channel) => Ok((*community, *channel)),
            _ => Err(self.wrong("a channel")),
        }
    }

    /// The community and channel of a [`Scope::Channel`], or the community
    /// and no channel of a [`Scope::Home`]. For rows that may have no
    /// channel, such as events.
    pub(crate) fn channel_or_home_key(&self) -> Result<(CommunityId, Option<Uuid>)> {
        match self {
            Self::Channel(community, channel) => Ok((*community, Some(*channel))),
            Self::Home(community) => Ok((*community, None)),
            _ => Err(self.wrong("a channel or home")),
        }
    }

    /// The community and pubkey of a [`Scope::User`].
    pub(crate) fn user_key(&self) -> Result<(CommunityId, PublicKey)> {
        match self {
            Self::User(community, pubkey) => Ok((*community, *pubkey)),
            _ => Err(self.wrong("a user")),
        }
    }

    /// The community of a [`Scope::Home`].
    pub(crate) fn home_key(&self) -> Result<CommunityId> {
        match self {
            Self::Home(community) => Ok(*community),
            _ => Err(self.wrong("a home")),
        }
    }

    /// The community of a [`Scope::Community`]: a call that reads or writes
    /// rows in any channel of the community.
    pub(crate) fn whole_community_key(&self) -> Result<CommunityId> {
        match self {
            Self::Community(community) => Ok(*community),
            _ => Err(self.wrong("a whole-community")),
        }
    }

    /// The community and channel list of a [`Scope::Channels`].
    pub(crate) fn channels_key(&self) -> Result<(CommunityId, &[Uuid])> {
        match self {
            Self::Channels(community, channels) => Ok((*community, channels.as_slice())),
            _ => Err(self.wrong("a channel list")),
        }
    }

    /// Check that this is [`Scope::Fleet`].
    pub(crate) fn fleet_key(&self) -> Result<()> {
        match self {
            Self::Fleet => Ok(()),
            _ => Err(self.wrong("the fleet")),
        }
    }

    fn wrong(&self, expected: &str) -> DbError {
        DbError::InvalidData(format!("this call needs {expected} scope, not {self:?}"))
    }
}

/// The scope of a write transaction ([`crate::CommunityTx`]).
///
/// A write transaction writes inside one community, so this type has no
/// [`Scope::Fleet`] variant. It has no [`Scope::Channels`] variant either: a
/// list of channels is a read fan-out, not one write.
/// [`WriteScope::Community`] is for a write that touches more than one
/// channel, such as a cleanup.
///
/// These do not compile:
///
/// ```compile_fail
/// let _ = buzz_db::WriteScope::Fleet;
/// ```
///
/// ```compile_fail
/// let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::nil());
/// let _ = buzz_db::WriteScope::Channels(community, vec![]);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WriteScope {
    /// One channel in a community.
    Channel(CommunityId, Uuid),
    /// One user's rows in a community.
    User(CommunityId, PublicKey),
    /// The community's home: rows with no channel.
    Home(CommunityId),
    /// Rows in more than one channel of a community.
    Community(CommunityId),
}

impl WriteScope {
    /// [`WriteScope::Channel`] for a row in a channel, [`WriteScope::Home`]
    /// for a row with no channel.
    pub fn channel_or_home(community: CommunityId, channel: Option<Uuid>) -> Self {
        match channel {
            Some(channel) => Self::Channel(community, channel),
            None => Self::Home(community),
        }
    }

    /// The community this write is inside.
    pub fn community(&self) -> CommunityId {
        match self {
            Self::Channel(community, _)
            | Self::User(community, _)
            | Self::Home(community)
            | Self::Community(community) => *community,
        }
    }
}

impl From<WriteScope> for Scope {
    fn from(scope: WriteScope) -> Self {
        match scope {
            WriteScope::Channel(community, channel) => Self::Channel(community, channel),
            WriteScope::User(community, pubkey) => Self::User(community, pubkey),
            WriteScope::Home(community) => Self::Home(community),
            WriteScope::Community(community) => Self::Community(community),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn community_is_set_for_every_scope_except_fleet() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        for scope in [
            Scope::Channel(community, channel),
            Scope::User(community, pubkey),
            Scope::Home(community),
            Scope::Channels(community, vec![channel]),
            Scope::Community(community),
        ] {
            assert_eq!(scope.community(), Some(community), "{scope:?}");
        }
        assert_eq!(Scope::Fleet.community(), None);
    }

    #[test]
    fn channel_or_home_picks_the_scope_from_the_optional_channel() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        assert_eq!(
            Scope::channel_or_home(community, Some(channel)),
            Scope::Channel(community, channel)
        );
        assert_eq!(
            Scope::channel_or_home(community, None),
            Scope::Home(community)
        );
    }

    #[test]
    fn each_key_accepts_only_its_scopes() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        let ch = Scope::Channel(community, channel);
        let user = Scope::User(community, pubkey);
        let home = Scope::Home(community);
        let list = Scope::Channels(community, vec![channel]);
        let whole = Scope::Community(community);

        assert_eq!(ch.channel_key().unwrap(), (community, channel));
        assert_eq!(
            ch.channel_or_home_key().unwrap(),
            (community, Some(channel))
        );
        assert_eq!(home.channel_or_home_key().unwrap(), (community, None));
        assert_eq!(user.user_key().unwrap(), (community, pubkey));
        assert_eq!(home.home_key().unwrap(), community);
        assert_eq!(list.channels_key().unwrap(), (community, &[channel][..]));
        assert!(Scope::Fleet.fleet_key().is_ok());
        assert_eq!(whole.whole_community_key().unwrap(), community);
        for scope in [&ch, &user, &home, &list, &whole] {
            assert_eq!(scope.community_key().unwrap(), community);
        }

        let wrong = |r: Result<()>| assert!(matches!(r, Err(DbError::InvalidData(_))));
        wrong(home.channel_key().map(drop));
        wrong(user.channel_or_home_key().map(drop));
        wrong(ch.user_key().map(drop));
        wrong(ch.home_key().map(drop));
        wrong(whole.home_key().map(drop));
        wrong(home.whole_community_key().map(drop));
        wrong(whole.channel_or_home_key().map(drop));
        wrong(ch.channels_key().map(drop));
        wrong(home.fleet_key());
        wrong(Scope::Fleet.community_key().map(drop));
    }

    #[test]
    fn holds_channel_filters_a_found_row_by_the_scope_channels() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let pubkey = nostr::Keys::generate().public_key();
        let in_a = Some(a);
        let channel_less = [None, Some(HOME_CHANNEL_ID)];

        let scope = Scope::Channel(community, a);
        assert!(scope.holds_channel(in_a));
        assert!(!scope.holds_channel(Some(b)));
        for stored in channel_less {
            assert!(!scope.holds_channel(stored));
        }

        let home = Scope::Home(community);
        for stored in channel_less {
            assert!(home.holds_channel(stored));
        }
        assert!(!home.holds_channel(in_a));

        let list = Scope::Channels(community, vec![a, HOME_CHANNEL_ID]);
        assert!(list.holds_channel(in_a));
        assert!(!list.holds_channel(Some(b)));
        for stored in channel_less {
            assert!(list.holds_channel(stored));
        }
        assert!(!Scope::Channels(community, vec![a]).holds_channel(None));

        for whole in [Scope::Community(community), Scope::User(community, pubkey)] {
            assert!(whole.holds_channel(in_a) && whole.holds_channel(None));
        }
        assert!(!Scope::Fleet.holds_channel(in_a));
    }

    #[test]
    fn write_scope_converts_to_the_same_scope() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        for (write, scope) in [
            (
                WriteScope::Channel(community, channel),
                Scope::Channel(community, channel),
            ),
            (
                WriteScope::User(community, pubkey),
                Scope::User(community, pubkey),
            ),
            (WriteScope::Home(community), Scope::Home(community)),
            (
                WriteScope::Community(community),
                Scope::Community(community),
            ),
        ] {
            assert_eq!(write.community(), community, "{write:?}");
            assert_eq!(Scope::from(write), scope);
        }
    }

    #[test]
    fn home_channel_id_is_the_all_zero_uuid() {
        assert_eq!(HOME_CHANNEL_ID.as_bytes(), &[0u8; 16]);
    }

    #[test]
    fn channel_from_db_reads_null_and_home_as_no_channel() {
        let channel = Uuid::new_v4();
        assert_eq!(channel_from_db(None), None);
        assert_eq!(channel_from_db(Some(HOME_CHANNEL_ID)), None);
        assert_eq!(channel_from_db(Some(channel)), Some(channel));
    }

    #[test]
    fn channel_sql_spells_the_home_channel_id() {
        let home = HOME_CHANNEL_ID.hyphenated().to_string();
        assert!(channel_less_sql("e.channel_id").contains(&home));
    }
}
