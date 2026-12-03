//! Build a management operation from a verified owner and the agent's current relay profile.
use crate::relay_client::ProfileReader;
use crate::secrets::SecretKeyring;
use crate::store::{
    DeliveryMode, GroupKeyAction, IntegrationConfig, Mutation, Operation, Provider, Registration,
};
use nostr::{Event, Kind, PublicKey, Timestamp};
use serde::Deserialize;
use uuid::Uuid;

pub(super) struct VerifiedOwner {
    pub community: String,
    pub pubkey: PublicKey,
    pub timestamp: Timestamp,
}

pub(super) enum RegistrationError {
    Invalid,
    OwnershipUnavailable,
    NotOwner,
    InvalidProfile,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Configure {
    operation_id: Uuid,
    revision: i64,
    source_agent: PublicKey,
    provider: Provider,
    secret: Option<String>,
    delivery_mode: DeliveryMode,
    message_expr: String,
    channel_expr: Option<String>,
    message_data_expr: Option<String>,
    group_key_expr: Option<String>,
    #[serde(default)]
    group_key_action: Option<GroupKeyAction>,
}

/// Both signatures matter: the agent publishes the profile carrying the owner's authorization.
pub(super) fn individual_owner(
    profile: &Event,
    agent: PublicKey,
    now: Timestamp,
) -> Option<PublicKey> {
    if profile.kind != Kind::Metadata || profile.pubkey != agent || profile.verify().is_err() {
        return None;
    }
    let mut proofs = profile
        .tags
        .iter()
        .map(|t| t.as_slice())
        .filter(|t| t.first().is_some_and(|k| k == "auth"));
    let tag = proofs.next()?;
    if proofs.next().is_some() || tag.len() != 4 {
        return None;
    }
    // The credential must authorize this kind-0 profile when it was authored and still be current.
    if tag[2]
        .split('&')
        .filter_map(|c| c.strip_prefix("kind="))
        .any(|k| k != "0")
    {
        return None;
    }
    let tag = serde_json::to_string(tag).ok()?;
    let verify = buzz_sdk::nip_oa::verify_auth_tag_for_auth_event;
    verify(&tag, &agent, profile.created_at.as_secs()).ok()?;
    verify(&tag, &agent, now.as_secs()).ok()
}

pub(super) async fn prepare_registration(
    profiles: &dyn ProfileReader,
    secrets: &SecretKeyring,
    id: Uuid,
    owner: VerifiedOwner,
    request: Configure,
) -> Result<Operation, RegistrationError> {
    if request.revision <= 0
        || (request.group_key_action.is_some() && request.group_key_expr.is_none())
    {
        return Err(RegistrationError::Invalid);
    }
    let profile = profiles
        .current_profile(&owner.community, request.source_agent)
        .await
        .map_err(|_| RegistrationError::OwnershipUnavailable)?;
    let Some(profile) = profile.filter(|p| {
        individual_owner(p, request.source_agent, owner.timestamp) == Some(owner.pubkey)
    }) else {
        return Err(RegistrationError::NotOwner);
    };
    if !profile.tags.iter().any(|tag| {
        let fields = tag.as_slice();
        fields.first().is_some_and(|key| key == "t")
            && fields
                .get(1)
                .is_some_and(|value| value == "buzz:integration-source")
    }) {
        return Err(RegistrationError::InvalidProfile);
    }
    let config = IntegrationConfig {
        delivery_mode: request.delivery_mode,
        channel_expr: request.channel_expr,
        message_expr: Some(request.message_expr),
        message_data_expr: request.message_data_expr,
        group_key_expr: request.group_key_expr,
        group_key_action: request.group_key_action.unwrap_or_default(),
    };
    let secret = request
        .secret
        .map(|value| {
            let ciphertext = secrets
                .seal(value.as_bytes())
                .map_err(|_| RegistrationError::Invalid)?;
            Ok((secrets.current_id().to_owned(), ciphertext))
        })
        .transpose()?;
    Ok(Operation {
        operation_id: request.operation_id,
        integration_id: id,
        revision: request.revision,
        mutation: Mutation::PutIntegration {
            community_host: owner.community,
            provider: request.provider,
            config,
            registration: Some(Registration {
                owner: owner.pubkey,
                agent: request.source_agent,
                secret,
            }),
        },
    })
}
