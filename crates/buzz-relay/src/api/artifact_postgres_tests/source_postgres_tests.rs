use super::*;
use buzz_core::artifact_source::{Binding, Command, Mode, TAG, UNBOUND};
use buzz_core::kind::KIND_ARTIFACT_SOURCE;
use nostr::nips::nip44::{self, Version};

const RESOURCE: &str = "0000000000000000000000000000000000000000000000000000000000000001";

struct SourceFixture {
    relay: Fixture,
    scope: Uuid,
}

impl SourceFixture {
    async fn new() -> Self {
        let mut fixture = Self {
            relay: Fixture::new().await,
            scope: Uuid::new_v4(),
        };
        fixture.set_epoch(Some(Uuid::new_v4()));
        fixture
    }

    fn set_epoch(&mut self, epoch: Option<Uuid>) {
        let state = Arc::get_mut(&mut self.relay.state).unwrap();
        Arc::make_mut(&mut state.config).artifact_source_epoch = epoch;
    }

    fn enrollment(&self) -> Event {
        self.command(Command::Enroll {
            scope: self.scope,
            namespace: "example.integration".into(),
            artifact_type: "buzz.task".into(),
        })
    }

    async fn enroll(&self) {
        self.relay.publish(&self.enrollment()).await;
    }

    async fn certify(&self) -> Value {
        let prior = self.inventory().await;
        let event = self.coverage(&prior, true);
        self.relay.publish(&event).await;
        let inventory = self.inventory().await;
        assert_eq!(inventory["coverage"], "complete");
        inventory
    }

    fn coverage(&self, prior: &Value, complete: bool) -> Event {
        self.command(Command::Coverage {
            scope: self.scope,
            expected_generation: prior["generation"].as_i64().unwrap(),
            complete,
        })
    }

    fn command(&self, body: Command) -> Event {
        EventBuilder::new(
            Kind::Custom(KIND_ARTIFACT_SOURCE as u16),
            serde_json::to_string(&body).unwrap(),
        )
        .tags([Tag::parse(["h", &self.relay.home.to_string()]).unwrap()])
        .sign_with_keys(&self.relay.owner)
        .unwrap()
    }

    fn reserve(&self, mode: Mode, operation: Uuid, proof: Option<&Value>) -> Event {
        self.command(Command::Reserve {
            scope: self.scope,
            operation,
            resource: RESOURCE.into(),
            mode,
            proof: proof.map(|proof| serde_json::from_value(proof.clone()).unwrap()),
        })
    }

    fn release(&self, operation: Uuid) -> Event {
        self.command(Command::Release {
            scope: self.scope,
            operation,
        })
    }

    fn filter(&self) -> Value {
        json!({"artifact":"source","#h":[self.relay.home],"scope":self.scope})
    }

    async fn inventory(&self) -> Value {
        let (status, body) = self.relay.request("/query", json!([self.filter()])).await;
        assert!(status.is_success(), "{status}: {body}");
        body
    }

    async fn operation(&self, operation: Uuid) -> Value {
        let mut filter = self.filter();
        filter["operation"] = json!(operation);
        let (status, body) = self.relay.request("/query", json!([filter])).await;
        assert!(status.is_success(), "{status}: {body}");
        body["operation"].clone()
    }

    async fn revoke_destination_membership(&self) {
        sqlx::query(
            "UPDATE channel_members SET removed_at=now()
             WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3",
        )
        .bind(self.relay.community.as_uuid())
        .bind(self.relay.private)
        .bind(self.relay.owner.public_key().as_bytes())
        .execute(&self.relay.pool)
        .await
        .unwrap();
    }

    fn binding(&self) -> Binding {
        Binding {
            scope: self.scope,
            resource: RESOURCE.into(),
            source: r#"{"id":"example-resource","taskId":"example-task"}"#.into(),
            worker: self.relay.peer.public_key(),
            channel: self.relay.home,
            root: None,
            archived: false,
            dispatch: None,
        }
    }

    fn bound(&self, base: Event, binding: &Binding) -> Event {
        let payload = serde_json::to_string(binding).unwrap();
        let encrypted = nip44::encrypt(
            self.relay.owner.secret_key(),
            &self.relay.state.relay_keypair.public_key(),
            payload,
            Version::V2,
        )
        .unwrap();
        self.annotate(base, &encrypted)
    }

    fn annotate(&self, base: Event, value: &str) -> Event {
        EventBuilder::new(base.kind, &base.content)
            .tags(
                base.tags
                    .iter()
                    .cloned()
                    .chain([Tag::parse([TAG, value]).unwrap()]),
            )
            .sign_with_keys(&self.relay.owner)
            .unwrap()
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_competing_connections_choose_one_reservation() {
    let f = SourceFixture::new().await;
    f.enroll().await;
    let inventory = f.certify().await;
    let dispatch_id = Uuid::new_v4();
    let sweep_id = Uuid::new_v4();
    let dispatch = f.reserve(Mode::Dispatch, dispatch_id, None);
    let sweep = f.reserve(Mode::Sweep, sweep_id, Some(&inventory["proof"]));

    let (dispatch, sweep) =
        tokio::join!(f.relay.try_publish(&dispatch), f.relay.try_publish(&sweep));
    assert_ne!(
        dispatch.0.is_success(),
        sweep.0.is_success(),
        "{dispatch:?}; {sweep:?}"
    );
    let mut binding = f.binding();
    binding.dispatch = Some(dispatch_id);
    let creation = f.bound(f.relay.revision(Uuid::new_v4(), "create", None), &binding);
    let created = f.relay.try_publish(&creation).await;
    assert_eq!(
        created.0.is_success(),
        dispatch.0.is_success(),
        "{created:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_retains_sweep_after_lost_ack_and_refuses_old_receipts() {
    let f = SourceFixture::new().await;
    f.enroll().await;
    let inventory = f.certify().await;
    let operation = Uuid::new_v4();
    let reserve = f.reserve(Mode::Sweep, operation, Some(&inventory["proof"]));
    // The second installation uses the durable operation ID, with no ACK from the first.
    f.relay.publish(&reserve).await;
    assert_eq!(
        f.operation(operation).await,
        json!({"held":true,"mode":"sweep","admitted":false})
    );
    let competing = f.reserve(Mode::Dispatch, Uuid::new_v4(), None);
    assert!(!f.relay.try_publish(&competing).await.0.is_success());

    f.relay.publish(&f.release(operation)).await;
    assert_eq!(
        f.operation(operation).await,
        json!({"held":false,"mode":"sweep","admitted":false})
    );
    assert!(!f.relay.try_publish(&reserve).await.0.is_success());
    f.relay.publish(&competing).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_legacy_fence_and_immutable_adoption() {
    let f = SourceFixture::new().await;
    let id = Uuid::new_v4();
    let legacy = f.relay.revision(id, "create", None);
    f.relay.publish(&legacy).await;
    f.enroll().await;
    assert_eq!(f.inventory().await["coverage"], "incomplete");
    let old_writer = f.relay.revision_as(
        &f.relay.owner,
        f.relay.private,
        Uuid::new_v4(),
        "create",
        None,
    );
    assert!(!f.relay.try_publish(&old_writer).await.0.is_success());
    f.relay.publish(&f.annotate(old_writer, UNBOUND)).await;

    let binding = f.binding();
    let adopted = f.bound(f.relay.revision(id, "update", Some(&legacy)), &binding);
    let dispatch = Uuid::new_v4();
    f.relay
        .publish(&f.reserve(Mode::Dispatch, dispatch, None))
        .await;
    assert!(!f.relay.try_publish(&adopted).await.0.is_success());
    f.relay.publish(&f.release(dispatch)).await;
    f.relay.publish(&adopted).await;
    let mut rewritten = f.binding();
    rewritten.source = "a different resource reference".into();
    let edited = f.bound(f.relay.revision(id, "update", Some(&adopted)), &rewritten);
    assert!(!f.relay.try_publish(&edited).await.0.is_success());
    let mut replaced = f.binding();
    replaced.worker = Keys::generate().public_key();
    let edited = f.bound(f.relay.revision(id, "update", Some(&adopted)), &replaced);
    assert!(!f.relay.try_publish(&edited).await.0.is_success());

    let inventory = f.certify().await;
    assert_eq!(inventory["rows"][0]["source"], binding.source);
    assert_eq!(inventory["rows"][0]["revision"], adopted.id.to_hex());
    let sweep = f.reserve(Mode::Sweep, Uuid::new_v4(), Some(&inventory["proof"]));
    assert!(!f.relay.try_publish(&sweep).await.0.is_success());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_move_archive_visibility_and_stale_proof() {
    let f = SourceFixture::new().await;
    f.enroll().await;
    let original = f.certify().await;
    let dispatch = Uuid::new_v4();
    f.relay
        .publish(&f.reserve(Mode::Dispatch, dispatch, None))
        .await;
    let id = Uuid::new_v4();
    let mut binding = f.binding();
    binding.dispatch = Some(dispatch);
    let created = f.bound(f.relay.revision(id, "create", None), &binding);
    f.relay.publish(&created).await;
    f.relay.publish(&f.release(dispatch)).await;

    binding.dispatch = None;
    binding.archived = true;
    binding.channel = f.relay.private;
    let moved = f.bound(
        f.relay
            .revision_as(&f.relay.owner, f.relay.private, id, "move", Some(&created)),
        &binding,
    );
    f.relay.publish(&moved).await;
    let stale = f.reserve(Mode::Sweep, Uuid::new_v4(), Some(&original["proof"]));
    assert!(!f.relay.try_publish(&stale).await.0.is_success());

    let inventory = f.inventory().await;
    assert_eq!(inventory["coverage"], "complete");
    assert_eq!(
        inventory["rows"],
        json!([{
            "resource":RESOURCE,"source":binding.source,"artifact":id,"revision":moved.id.to_hex(),
            "home":f.relay.private,"worker":binding.worker.to_hex(),"channel":f.relay.private,
            "root":null,"archived":true,
        }])
    );
    let sweep = f.reserve(Mode::Sweep, Uuid::new_v4(), Some(&inventory["proof"]));
    f.relay.publish(&sweep).await;
    binding.archived = false;
    let activate = f.bound(
        f.relay
            .revision_as(&f.relay.owner, f.relay.private, id, "update", Some(&moved)),
        &binding,
    );
    assert!(!f.relay.try_publish(&activate).await.0.is_success());

    let (_, stranger) = f
        .relay
        .request_as(&f.relay.peer, "/query", json!([f.filter()]))
        .await;
    assert_eq!(stranger, json!({"rows":[],"coverage":"incomplete"}));
    f.revoke_destination_membership().await;
    let restricted = f.inventory().await;
    assert_eq!(
        restricted,
        json!({"rows":[],"coverage":"incomplete","generation":inventory["generation"]})
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_scope_proof_requires_unrelated_route_visibility() {
    let f = SourceFixture::new().await;
    let id = Uuid::new_v4();
    let legacy = f.relay.revision(id, "create", None);
    f.relay.publish(&legacy).await;
    f.enroll().await;
    let mut binding = f.binding();
    binding.channel = f.relay.private;
    let adoption = f.bound(f.relay.revision(id, "update", Some(&legacy)), &binding);
    f.relay.publish(&adoption).await;
    sqlx::query(
        "UPDATE channels SET visibility='open',unlisted=true WHERE community_id=$1 AND id=$2",
    )
    .bind(f.relay.community.as_uuid())
    .bind(f.relay.private)
    .execute(&f.relay.pool)
    .await
    .unwrap();
    let inventory = f.certify().await;
    assert_eq!(inventory["rows"][0]["channel"], f.relay.private.to_string());
    f.revoke_destination_membership().await;
    assert_eq!(
        f.inventory().await,
        json!({"rows":[],"coverage":"incomplete","generation":inventory["generation"]})
    );
    let unrelated = f.command(Command::Reserve {
        scope: f.scope,
        operation: Uuid::new_v4(),
        resource: "0000000000000000000000000000000000000000000000000000000000000002".into(),
        mode: Mode::Sweep,
        proof: serde_json::from_value(inventory["proof"].clone()).unwrap(),
    });
    assert!(!f.relay.try_publish(&unrelated).await.0.is_success());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_refuses_to_certify_a_diverged_head() {
    let f = SourceFixture::new().await;
    let id = Uuid::new_v4();
    let legacy = f.relay.revision(id, "create", None);
    f.relay.publish(&legacy).await;
    f.enroll().await;
    let mut binding = f.binding();
    binding.archived = true;
    let adopted = f.bound(f.relay.revision(id, "update", Some(&legacy)), &binding);
    f.relay.publish(&adopted).await;
    let inventory = f.certify().await;

    // Simulate a head change by a writer that did not update source membership.
    sqlx::query("UPDATE artifact_heads SET event_id=$3 WHERE community_id=$1 AND artifact_id=$2")
        .bind(f.relay.community.as_uuid())
        .bind(id)
        .bind(legacy.id.as_bytes())
        .execute(&f.relay.pool)
        .await
        .unwrap();
    assert_eq!(
        f.inventory().await,
        json!({
            "rows":[],"coverage":"incomplete","generation":inventory["generation"]
        })
    );
    let sweep = f.reserve(Mode::Sweep, Uuid::new_v4(), Some(&inventory["proof"]));
    assert!(!f.relay.try_publish(&sweep).await.0.is_success());
    let mut changed = binding;
    changed.channel = f.relay.private;
    let edit = f.bound(f.relay.revision(id, "update", Some(&legacy)), &changed);
    assert!(!f.relay.try_publish(&edit).await.0.is_success());
    let dispatch = f.reserve(Mode::Dispatch, Uuid::new_v4(), None);
    assert!(!f.relay.try_publish(&dispatch).await.0.is_success());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_rollout_gate_preserves_existing_scope_recovery() {
    let mut f = SourceFixture::new().await;
    let enrollment = f.enrollment();
    f.set_epoch(None);
    assert!(!f.relay.try_publish(&enrollment).await.0.is_success());

    f.set_epoch(Some(Uuid::new_v4()));
    f.relay.publish(&enrollment).await;
    let operation = Uuid::new_v4();
    f.relay
        .publish(&f.reserve(Mode::Dispatch, operation, None))
        .await;

    f.set_epoch(None);
    f.relay.publish(&enrollment).await;
    let legacy = f.relay.revision(Uuid::new_v4(), "create", None);
    assert!(!f.relay.try_publish(&legacy).await.0.is_success());
    f.relay.publish(&f.release(operation)).await;
    assert_eq!(f.operation(operation).await["held"], false);
    let dispatch = f.reserve(Mode::Dispatch, Uuid::new_v4(), None);
    assert!(!f.relay.try_publish(&dispatch).await.0.is_success());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_new_epoch_requires_coverage_reconciliation() {
    let mut f = SourceFixture::new().await;
    f.enroll().await;
    let original = f.certify().await;
    let certify = f.coverage(&original, true);
    let dispatch_id = Uuid::new_v4();
    f.relay
        .publish(&f.reserve(Mode::Dispatch, dispatch_id, None))
        .await;

    f.set_epoch(Some(Uuid::new_v4()));
    let pending = f.inventory().await;
    assert_eq!(pending["coverage"], "incomplete");
    assert!(pending.get("proof").is_none());
    assert!(!f.relay.try_publish(&certify).await.0.is_success());

    let mut binding = f.binding();
    binding.dispatch = Some(dispatch_id);
    let proposed = f.bound(f.relay.revision(Uuid::new_v4(), "create", None), &binding);
    assert!(!f.relay.try_publish(&proposed).await.0.is_success());
    f.relay.publish(&f.release(dispatch_id)).await;

    f.relay.publish(&f.coverage(&pending, false)).await;
    assert!(!f.relay.try_publish(&certify).await.0.is_success());
    let dispatch = f.reserve(Mode::Dispatch, Uuid::new_v4(), None);
    assert!(!f.relay.try_publish(&dispatch).await.0.is_success());
    f.certify().await;
    let stale = f.reserve(Mode::Sweep, Uuid::new_v4(), Some(&original["proof"]));
    assert!(!f.relay.try_publish(&stale).await.0.is_success());
    f.relay.publish(&dispatch).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn artifact_source_interrupted_inventory_requires_a_new_complete_read() {
    let f = SourceFixture::new().await;
    f.enroll().await;
    f.certify().await;

    let mut blocker = f.relay.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE artifact_source_bindings IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let interrupted = futures::future::join_all((0..4).map(|_| {
        tokio::time::timeout(
            std::time::Duration::from_millis(150),
            f.relay.request("/query", json!([f.filter()])),
        )
    }))
    .await;
    assert!(interrupted.iter().all(Result::is_err));
    let refused = tokio::time::timeout(std::time::Duration::from_millis(300), f.inventory())
        .await
        .expect("the work limit must refuse immediately while the table is locked");
    assert_eq!(refused, json!({"rows":[],"coverage":"incomplete"}));
    blocker.rollback().await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if f.inventory().await.get("proof").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fresh inventory can complete after the canceled work drains");
}
