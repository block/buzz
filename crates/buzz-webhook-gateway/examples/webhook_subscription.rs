//! Write one channel's webhook subscription using a local channel member key.
use buzz_webhook_gateway::subscription_artifact::{id, Content, KIND, RECORD_TYPE};
use nostr::hashes::{sha256::Hash as Sha256Hash, Hash};
use nostr::nips::nip98::{HttpData, HttpMethod};
use nostr::{EventBuilder, EventId, JsonUtil, Keys, Kind, PublicKey, Tag, Url};
use uuid::Uuid;

const USAGE: &str = "usage: webhook_subscription <http(s)://relay> <channel-uuid> <agent-pubkey> \
    <create FILTER [TRANSFORM] | update PREV FILTER [TRANSFORM] | delete PREV | restore PREV FILTER [TRANSFORM]>. \
    Set BUZZ_PRIVATE_KEY to a channel member's local secret key.";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [relay, channel, agent, op, rest @ ..] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let keys = Keys::parse(&std::env::var("BUZZ_PRIVATE_KEY")?)?;
    let channel = Uuid::parse_str(channel)?;
    let agent = PublicKey::parse(agent)?;
    let artifact = id(channel, agent);
    let (prev, expressions) = match (op.as_str(), rest) {
        ("create", [_, ..]) if rest.len() <= 2 => (None, rest),
        ("update" | "restore", [prev, _, ..]) if rest.len() <= 3 => {
            (Some(EventId::from_hex(prev)?), &rest[1..])
        }
        ("delete", [prev]) => (Some(EventId::from_hex(prev)?), &rest[1..]),
        _ => return Err(USAGE.into()),
    };
    let mut tags = vec![
        Tag::parse(["ar", "1"])?,
        Tag::parse(["d", &artifact.to_string()])?,
        Tag::parse(["h", &channel.to_string()])?,
        Tag::parse(["type", RECORD_TYPE])?,
        Tag::parse(["op", op])?,
    ];
    if let Some(prev) = prev {
        tags.push(Tag::parse(["prev", &prev.to_hex()])?);
    }
    let content = if let Some(filter) = expressions.first() {
        tags.push(Tag::parse(["title", "Webhook subscription"])?);
        tags.push(Tag::parse(["p", &agent.to_hex()])?);
        serde_json::to_string(&Content {
            version: 1,
            filter: filter.clone(),
            transform: expressions.get(1).cloned(),
        })?
    } else {
        String::new()
    };
    let event = EventBuilder::new(Kind::Custom(KIND), content)
        .tags(tags)
        .sign_with_keys(&keys)?;
    let body = event.as_json();
    let url = Url::parse(relay)?.join("/events")?;
    let auth = HttpData::new(url.clone(), HttpMethod::POST)
        .payload(Sha256Hash::hash(body.as_bytes()))
        .to_authorization(&keys)
        .await?;
    // The NIP-98 proof names this URL, so a redirect target would refuse it.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let response = client
        .post(url)
        .header("authorization", auth)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await?;
    let status = response.status();
    let body: serde_json::Value = response.json().await?;
    if !status.is_success()
        || body.get("accepted").and_then(serde_json::Value::as_bool) != Some(true)
    {
        return Err(format!("relay replied {status}: {body}").into());
    }
    println!("{}", event.id.to_hex());
    Ok(())
}
