//! What an integration does with a delivery: how it finds destination
//! channels, what it posts, and how it groups related deliveries. Every
//! expression is CEL over `event` and `payload`, checked by the management
//! API before it is stored.
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

/// How a delivery finds its destination channels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// Each subscription's filter decides whether its channel receives the
    /// delivery.
    #[default]
    ChannelSubscriptions,
    /// [`IntegrationExpressions::channel_expr`] resolves the payload to one
    /// destination channel.
    CallerSelectsChannel,
}

impl DeliveryMode {
    /// Stable storage and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChannelSubscriptions => "channel_subscriptions",
            Self::CallerSelectsChannel => "caller_selects_channel",
        }
    }

    /// Inverse of [`DeliveryMode::as_str`].
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "channel_subscriptions" => Some(Self::ChannelSubscriptions),
            "caller_selects_channel" => Some(Self::CallerSelectsChannel),
            _ => None,
        }
    }
}

/// How a subsequent delivery with the same group key relates to the first
/// message in its destination channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum GroupKeyAction {
    /// Post a reply in the original message's thread.
    #[default]
    ReplyInThread,
    /// Edit the original message.
    UpdateMessage,
}

/// An integration's delivery settings and CEL expressions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationConfig {
    pub delivery_mode: DeliveryMode,
    /// Action for a repeated key from `group_key_expr`.
    pub group_key_action: GroupKeyAction,
    /// CEL expressions, edited together through [`ExpressionsEdit`].
    #[serde(flatten)]
    pub expressions: IntegrationExpressions,
}

/// The CEL expressions evaluated for webhook deliveries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationExpressions {
    /// Resolves the destination channel id. Required for
    /// [`DeliveryMode::CallerSelectsChannel`].
    pub channel_expr: Option<String>,
    /// Renders the message text; `None` sends the default message.
    pub message_expr: Option<String>,
    /// Produces the structured payload of the message's `message-data` tag.
    pub message_data_expr: Option<String>,
    /// Extracts the key that groups related deliveries, such as an incident.
    pub group_key_expr: Option<String>,
    /// Lists the people to notify, as pubkeys or `npub`s. They become `p`
    /// tags on the root or thread-reply event the delivery produces, not on
    /// an edit.
    #[serde(default)]
    pub mentions_expr: Option<String>,
    /// Names the group whose first message this delivery replies under, in
    /// thread, whatever the integration's [`GroupKeyAction`] is. The reply
    /// itself joins no group.
    #[serde(default)]
    pub thread_key_expr: Option<String>,
}

impl IntegrationExpressions {
    /// The expressions in a fixed order, named by their request field.
    pub(crate) fn fields(&self) -> [(&'static str, Option<&str>); 6] {
        [
            ("channel_expr", self.channel_expr.as_deref()),
            ("message_expr", self.message_expr.as_deref()),
            ("message_data_expr", self.message_data_expr.as_deref()),
            ("group_key_expr", self.group_key_expr.as_deref()),
            ("mentions_expr", self.mentions_expr.as_deref()),
            ("thread_key_expr", self.thread_key_expr.as_deref()),
        ]
    }

    pub(super) fn fingerprint(&self, hasher: &mut Sha256) {
        // The first four are hashed as they always were, so a retry of a
        // request applied before the others existed still matches.
        for (_, expression) in self.fields().into_iter().take(4) {
            match expression {
                None => hasher.update(b"\0"),
                Some(source) => {
                    hasher.update(b"\x01");
                    hasher.update(
                        u64::try_from(source.len())
                            .unwrap_or(u64::MAX)
                            .to_be_bytes(),
                    );
                    hasher.update(source.as_bytes());
                }
            }
        }
        for (name, source) in self.fields().into_iter().skip(4) {
            if let Some(source) = source {
                hasher.update(b"\x02");
                hasher.update(name.as_bytes());
                hasher.update(b"\0");
                hasher.update(
                    u64::try_from(source.len())
                        .unwrap_or(u64::MAX)
                        .to_be_bytes(),
                );
                hasher.update(source.as_bytes());
            }
        }
    }
}

/// An owner's edit of an integration's expressions. The first four are always
/// replaced, so omitting one clears it. The later two are kept when omitted and
/// cleared only by `null`, so a client that predates them cannot erase them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ExpressionsEdit {
    /// Replaces [`IntegrationExpressions::channel_expr`].
    pub channel_expr: Option<String>,
    /// Replaces [`IntegrationExpressions::message_expr`].
    pub message_expr: Option<String>,
    /// Replaces [`IntegrationExpressions::message_data_expr`].
    pub message_data_expr: Option<String>,
    /// Replaces [`IntegrationExpressions::group_key_expr`].
    pub group_key_expr: Option<String>,
    /// `None` keeps the stored expression; `Some(None)` clears it.
    #[serde(default, deserialize_with = "present")]
    pub mentions_expr: Option<Option<String>>,
    /// `None` keeps the stored expression; `Some(None)` clears it.
    #[serde(default, deserialize_with = "present")]
    pub thread_key_expr: Option<Option<String>>,
}

/// Runs only when the field is in the request, so `null` differs from absent.
fn present<'de, D: Deserializer<'de>>(value: D) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(value).map(Some)
}

impl ExpressionsEdit {
    /// The expressions an integration holding `current` has after this edit.
    pub(crate) fn applied_to(&self, current: &IntegrationExpressions) -> IntegrationExpressions {
        let edited = |edit: &Option<Option<String>>, current: &Option<String>| {
            edit.as_ref().unwrap_or(current).clone()
        };
        IntegrationExpressions {
            channel_expr: self.channel_expr.clone(),
            message_expr: self.message_expr.clone(),
            message_data_expr: self.message_data_expr.clone(),
            group_key_expr: self.group_key_expr.clone(),
            mentions_expr: edited(&self.mentions_expr, &current.mentions_expr),
            thread_key_expr: edited(&self.thread_key_expr, &current.thread_key_expr),
        }
    }

    /// The expressions this edit sets, without any it keeps.
    pub(crate) fn supplied(&self) -> IntegrationExpressions {
        self.applied_to(&IntegrationExpressions::default())
    }

    /// Omitting a later expression hashes as requests did before it existed. An
    /// explicit `null` is marked, so it is not taken for a retry of one of those.
    pub(super) fn fingerprint(&self, hasher: &mut Sha256) {
        self.supplied().fingerprint(hasher);
        for (name, edit) in [
            ("mentions_expr", &self.mentions_expr),
            ("thread_key_expr", &self.thread_key_expr),
        ] {
            if matches!(edit, Some(None)) {
                hasher.update(b"\x03");
                hasher.update(name.as_bytes());
                hasher.update(b"\0");
            }
        }
    }
}

impl IntegrationConfig {
    /// Feed every field into an operation fingerprint. Each expression is
    /// length-prefixed so no expression collides with another request's, and
    /// absent differs from every expression.
    pub(super) fn fingerprint(&self, hasher: &mut Sha256) {
        hasher.update(self.delivery_mode.as_str().as_bytes());
        hasher.update(b"\0");
        self.expressions.fingerprint(hasher);
        hasher.update(match self.group_key_action {
            GroupKeyAction::ReplyInThread => b"reply_in_thread".as_slice(),
            GroupKeyAction::UpdateMessage => b"update_message",
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_new_expressions_keep_the_fingerprint_of_earlier_requests() {
        let mut hasher = Sha256::new();
        IntegrationConfig::default().fingerprint(&mut hasher);
        let mut earlier = Sha256::new();
        earlier.update(b"channel_subscriptions\0");
        earlier.update(b"\0\0\0\0");
        earlier.update(b"reply_in_thread");
        assert_eq!(hasher.finalize(), earlier.finalize());
    }

    #[test]
    fn an_edit_fingerprints_omitted_null_and_set_expressions_apart() {
        let digest = |body: serde_json::Value| {
            let mut hasher = Sha256::new();
            serde_json::from_value::<ExpressionsEdit>(body)
                .unwrap()
                .fingerprint(&mut hasher);
            hasher.finalize()
        };
        let omitted = digest(serde_json::json!({}));
        assert_eq!(
            omitted,
            Sha256::digest(b"\0\0\0\0"),
            "matches earlier edits"
        );
        let mut seen = vec![omitted];
        for body in [
            serde_json::json!({ "mentions_expr": null }),
            serde_json::json!({ "thread_key_expr": null }),
            serde_json::json!({ "mentions_expr": null, "thread_key_expr": null }),
            serde_json::json!({ "mentions_expr": "payload.x" }),
            serde_json::json!({ "thread_key_expr": "payload.x" }),
            serde_json::json!({ "mentions_expr": "payload.x", "thread_key_expr": null }),
        ] {
            let d = digest(body.clone());
            assert!(!seen.contains(&d), "{body}");
            seen.push(d);
        }
    }

    #[test]
    fn every_field_changes_the_fingerprint() {
        let digest = |config: &IntegrationConfig| {
            let mut hasher = Sha256::new();
            config.fingerprint(&mut hasher);
            hasher.finalize()
        };
        let base = IntegrationConfig::default();
        let some = || Some("payload.x".to_owned());
        let variants = [
            IntegrationConfig {
                delivery_mode: DeliveryMode::CallerSelectsChannel,
                ..base.clone()
            },
            IntegrationConfig {
                expressions: IntegrationExpressions {
                    channel_expr: some(),
                    ..Default::default()
                },
                ..base.clone()
            },
            IntegrationConfig {
                expressions: IntegrationExpressions {
                    message_expr: some(),
                    ..Default::default()
                },
                ..base.clone()
            },
            IntegrationConfig {
                expressions: IntegrationExpressions {
                    message_data_expr: some(),
                    ..Default::default()
                },
                ..base.clone()
            },
            IntegrationConfig {
                expressions: IntegrationExpressions {
                    group_key_expr: some(),
                    ..Default::default()
                },
                ..base.clone()
            },
            IntegrationConfig {
                expressions: IntegrationExpressions {
                    mentions_expr: some(),
                    ..Default::default()
                },
                ..base.clone()
            },
            IntegrationConfig {
                expressions: IntegrationExpressions {
                    thread_key_expr: some(),
                    ..Default::default()
                },
                ..base.clone()
            },
            IntegrationConfig {
                group_key_action: GroupKeyAction::UpdateMessage,
                ..base.clone()
            },
        ];
        let mut seen = vec![digest(&base)];
        for variant in &variants {
            let d = digest(variant);
            assert!(!seen.contains(&d), "{variant:?}");
            seen.push(d);
        }
        for mode in [
            DeliveryMode::ChannelSubscriptions,
            DeliveryMode::CallerSelectsChannel,
        ] {
            assert_eq!(DeliveryMode::parse(mode.as_str()), Some(mode));
        }
    }
}
