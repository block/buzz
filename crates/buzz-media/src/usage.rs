//! The `usage` hint of an upload's Blossom auth event
//! (docs/nips/NIP-B7-labels.md).

/// What an upload is for, from the `usage` tag of its Blossom auth event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usage {
    Emoji,
    Attachment,
    Avatar,
}

impl Usage {
    /// The value of the event's one `usage` tag. None when the tag is
    /// missing, repeated or unknown, so new values don't break older relays.
    pub fn from_auth(event: &nostr::Event) -> Option<Self> {
        Self::read(event).ok().flatten()
    }

    /// The `usage` label of `buzz_media_upload_usage_total` for an upload's auth
    /// event: its usage, `none` without a `usage` tag, or `unknown`.
    pub fn label(event: &nostr::Event) -> &'static str {
        match Self::read(event) {
            Ok(Some(Self::Emoji)) => "emoji",
            Ok(Some(Self::Attachment)) => "attachment",
            Ok(Some(Self::Avatar)) => "avatar",
            Ok(None) => "none",
            Err(()) => "unknown",
        }
    }

    /// `Ok(None)` without a `usage` tag; `Err` when it is repeated or its
    /// value is missing or unknown.
    fn read(event: &nostr::Event) -> Result<Option<Self>, ()> {
        let mut values = event
            .tags
            .iter()
            .filter(|tag| tag.as_slice().first().is_some_and(|name| name == "usage"))
            .map(|tag| tag.content());
        let Some(value) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some() {
            return Err(());
        }
        match value {
            Some("emoji") => Ok(Some(Self::Emoji)),
            Some("attachment") => Ok(Some(Self::Attachment)),
            Some("avatar") => Ok(Some(Self::Avatar)),
            _ => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_is_read_from_one_known_usage_tag() {
        let keys = nostr::Keys::generate();
        let usage = |tags: &[&[&str]]| {
            let tags = tags
                .iter()
                .map(|t| nostr::Tag::parse(t.iter().copied()).unwrap());
            let event = nostr::EventBuilder::new(nostr::Kind::from(24242), "Upload")
                .tags(tags)
                .sign_with_keys(&keys)
                .unwrap();
            (Usage::from_auth(&event), Usage::label(&event))
        };
        assert_eq!(
            usage(&[&["t", "upload"], &["usage", "emoji"]]),
            (Some(Usage::Emoji), "emoji")
        );
        assert_eq!(
            usage(&[&["usage", "attachment"]]),
            (Some(Usage::Attachment), "attachment")
        );
        assert_eq!(
            usage(&[&["usage", "avatar"]]),
            (Some(Usage::Avatar), "avatar")
        );
        assert_eq!(usage(&[&["t", "upload"]]), (None, "none"), "missing");
        assert_eq!(usage(&[&["usage", "banner"]]), (None, "unknown"), "unknown");
        assert_eq!(usage(&[&["usage"]]), (None, "unknown"), "valueless");
        assert_eq!(
            usage(&[&["usage", "emoji"], &["usage", "avatar"]]),
            (None, "unknown"),
            "repeated"
        );
    }
}
