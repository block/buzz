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

/// The data a store call touches.
///
/// A store call names one scope, so the caller states which rows it reads or
/// writes. Each scope maps to one key, or to an explicit list of keys:
///
/// | Scope | Rows | Key |
/// |---|---|---|
/// | [`Scope::Channel`] | One channel's rows: events, thread metadata, reactions, read state, channel membership | community + channel |
/// | [`Scope::User`] | One user's index rows in a community: mentions, notices, "my channels" | community + pubkey |
/// | [`Scope::Home`] | Small community-wide rows that are listed together: roster, bans, invites, tokens, channel-less events | community + [`HOME_CHANNEL_ID`] |
/// | [`Scope::Channels`] | An explicit list of channels, such as a REQ over the viewer's readable channels | the listed channel keys |
/// | [`Scope::Fleet`] | Operator and background work across communities | none; the call reads every community |
///
/// A write transaction ([`crate::CommunityTx`]) writes one community. Its
/// scope is never [`Scope::Fleet`].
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
            | Self::Channels(community, _) => Some(*community),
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
        for scope in [&ch, &user, &home, &list] {
            assert_eq!(scope.community_key().unwrap(), community);
        }

        let wrong = |r: Result<()>| assert!(matches!(r, Err(DbError::InvalidData(_))));
        wrong(home.channel_key().map(drop));
        wrong(user.channel_or_home_key().map(drop));
        wrong(ch.user_key().map(drop));
        wrong(ch.home_key().map(drop));
        wrong(ch.channels_key().map(drop));
        wrong(home.fleet_key());
        wrong(Scope::Fleet.community_key().map(drop));
    }

    #[test]
    fn home_channel_id_is_the_all_zero_uuid() {
        assert_eq!(HOME_CHANNEL_ID.as_bytes(), &[0u8; 16]);
    }
}
