//! Freeze a delivery's routing decision before the first relay side effect.
use super::{
    message_for, message_group, render, ClaimedDelivery, Delivery, EvalError, Evaluation,
    FanoutOutcome, NewMessage, SignerError, Store, StoreError,
};
use crate::relay_client::dm::RelayDmOpener;
use crate::store::DmSnapshot;
use nostr::PublicKey;

fn render_dm(delivery: &ClaimedDelivery) -> Result<DmSnapshot, EvalError> {
    let fail = |message: &str| EvalError::Failed(message.into());
    let author = delivery
        .source_agent
        .ok_or_else(|| fail("DM delivery requires a registered source agent"))?;
    let payload =
        serde_json::from_slice(&delivery.body).map_err(|_| fail("stored payload is not JSON"))?;
    let input = Delivery::new(delivery.provider.as_str(), &delivery.event_type, &payload);
    let source = delivery
        .config
        .expressions
        .recipient_pubkey_expr
        .as_deref()
        .ok_or_else(|| fail("missing recipient_pubkey_expr"))?;
    let value = render(source, &input)?;
    let recipient = PublicKey::from_hex(&value)
        .ok()
        .filter(|key| key.xonly().is_ok() && key != &author)
        .ok_or_else(|| {
            fail("recipient_pubkey_expr must return the hex public key of another person")
        })?;
    let message = message_for(delivery, &input)?;
    if message
        .group_key
        .as_deref()
        .is_some_and(|key| key.contains('\0'))
    {
        return Err(fail("DM grouping key contains a NUL character"));
    }
    Ok(DmSnapshot {
        author,
        recipient,
        content: message.content,
        data: message.data,
        group_key: message.group_key,
    })
}

pub(super) async fn route(
    store: &dyn Store,
    mut delivery: ClaimedDelivery,
    opener: Option<&RelayDmOpener>,
) -> Result<Evaluation, StoreError> {
    let Some(opener) = opener else {
        return Ok(Evaluation::Retry("DM opening unavailable".into()));
    };
    let snapshot = match delivery.dm_snapshot.take() {
        Some(snapshot) => snapshot,
        None => {
            let evaluated = tokio::task::spawn_blocking(move || {
                let snapshot = render_dm(&delivery);
                (delivery, snapshot)
            })
            .await;
            let Ok((claim, result)) = evaluated else {
                return Ok(Evaluation::Retry("DM evaluator unavailable".into()));
            };
            delivery = claim;
            let snapshot = match result {
                Ok(s) => s,
                Err(EvalError::Unavailable(error)) => return Ok(Evaluation::Retry(error)),
                Err(e) => return Ok(Evaluation::Settled(FanoutOutcome::Failed(e.to_string()))),
            };
            if !store.freeze_dm(&delivery, &snapshot).await? {
                return Ok(Evaluation::Retry("DM delivery claim changed".into()));
            }
            snapshot
        }
    };
    let opened = opener
        .open(
            &delivery.community_host,
            snapshot.author,
            snapshot.recipient,
        )
        .await;
    crate::metrics::record_dm_open(&opened);
    let channel = match opened {
        Ok(channel) => channel,
        Err(SignerError::Unavailable(error)) => return Ok(Evaluation::Retry(error)),
        Err(SignerError::Unconfigured(error)) => {
            return Ok(Evaluation::Settled(FanoutOutcome::Failed(error)))
        }
    };
    Ok(Evaluation::Settled(FanoutOutcome::Directed {
        author: snapshot.author,
        recipient: Some(snapshot.recipient),
        message: NewMessage {
            subscription_id: channel,
            channel_id: channel,
            group: message_group(&delivery, channel, snapshot.group_key.as_deref()),
            content: Ok(snapshot.content),
            data: snapshot.data,
        },
    }))
}
