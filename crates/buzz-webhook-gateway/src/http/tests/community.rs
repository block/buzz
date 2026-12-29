use super::*;
use crate::{
    config::DeletionAuthority,
    store::{ApplyOutcome, IntegrationConfig, Mutation, Operation, Provider},
};
use nostr::{
    hashes::{sha256::Hash, Hash as _},
    nips::nip98::{HttpData, HttpMethod},
    Keys,
};
use uuid::Uuid;

const PATH: &str = "/v1/communities/delete";
const ORIGIN: &str = "https://jobs.example.org";

async fn sign(key: &Keys, body: &str) -> String {
    HttpData::new(format!("{ORIGIN}{PATH}").parse().unwrap(), HttpMethod::POST)
        .payload(Hash::hash(body.as_bytes()))
        .to_authorization(key)
        .await
        .unwrap()
}

async fn post(app: &Router, auth: &str, body: &str) -> StatusCode {
    let request = Request::post(PATH)
        .header("host", "jobs.example.org")
        .header("authorization", auth)
        .body(Body::from(body.to_owned()))
        .unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn only_private_job_signatures_can_delete_and_retries_are_no_ops() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::sync::Mutex;
    use tracing_subscriber::fmt::MakeWriter;

    static LOGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_env_filter("buzz_webhook_gateway::audit=info")
        .with_writer(|| LOGS.make_writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let state = memory_state();
    let store = Arc::clone(&state.store);
    let job = Keys::generate();
    let other = Keys::generate();
    let authority = DeletionAuthority {
        origin: ORIGIN.into(),
        pubkey: job.public_key(),
    };
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let public = router(state.clone());
    let disabled = private_router(state.clone(), recorder.handle(), None);
    let app = private_router(state, recorder.handle(), Some(authority));
    let host = "gone.example.org";
    let create = Operation {
        operation_id: Uuid::new_v4(),
        integration_id: Uuid::new_v4(),
        revision: 1,
        mutation: Mutation::CreateIntegration {
            community_host: host.into(),
            registration: None,
            provider: Provider::Github,
            config: IntegrationConfig::default(),
        },
    };
    let id = create.integration_id;
    assert!(matches!(
        store.apply(create.clone(), Utc::now()).await.unwrap(),
        ApplyOutcome::Applied(_)
    ));
    let operation = Uuid::new_v4();
    let payload =
        |host: &str, op: Uuid| json!({"community_host":host, "operation_id":op}).to_string();
    let body = json!({"community_host":host}).to_string();
    let auth = sign(&job, &body).await;
    assert_eq!(post(&public, &auth, &body).await, StatusCode::NOT_FOUND);
    assert_eq!(post(&disabled, &auth, &body).await, StatusCode::NOT_FOUND);
    assert_eq!(post(&app, "", &body).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        post(&app, &sign(&other, &body).await, &body).await,
        StatusCode::UNAUTHORIZED
    );
    let neighbor = payload("other.example.org", operation);
    assert_eq!(post(&app, &auth, &neighbor).await, StatusCode::UNAUTHORIZED);
    for invalid in [
        payload(host, Uuid::nil()),
        payload("https://example.org", operation),
    ] {
        assert_eq!(
            post(&app, &sign(&job, &invalid).await, &invalid).await,
            StatusCode::BAD_REQUEST
        );
    }
    assert!(store.integration(id).await.unwrap().is_some());
    assert_eq!(post(&app, &auth, &body).await, StatusCode::OK);
    assert_eq!(post(&app, &auth, &body).await, StatusCode::UNAUTHORIZED);
    let retry = payload(host, operation);
    assert_eq!(
        post(&app, &sign(&job, &retry).await, &retry).await,
        StatusCode::OK
    );
    let events: Vec<Value> = serde_json::Deserializer::from_slice(&LOGS.lock().unwrap())
        .into_iter::<Value>()
        .map(|event| event.unwrap()["fields"].take())
        .collect();
    assert_eq!(events.len(), 2, "only successful commits are audited");
    let proof: Value = serde_json::from_slice(
        &STANDARD
            .decode(auth.strip_prefix("Nostr ").unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        events[0],
        json!({
            "message": "webhook gateway community deletion committed",
            "community_host": host,
            "signer_pubkey": job.public_key(),
            "proof_event_id": proof["id"],
            "integrations": 1, "applied_operations": 1,
            "integration_secrets": 0, "agent_bindings": 0,
            "deliveries": 0, "messages": 0, "message_groups": 0
        })
    );
    assert_eq!(events[1]["operation_id"], json!(operation));
    assert_eq!(events[1]["integrations"], 0);
    assert_eq!(events[1]["applied_operations"], 0);
    assert!(store
        .applied_operation(create.operation_id)
        .await
        .unwrap()
        .is_none());
    let intake = Request::post(format!("/v1/webhooks/{id}"))
        .header("host", host)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        public.oneshot(intake).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert!(matches!(
        store.apply(create, Utc::now()).await.unwrap(),
        ApplyOutcome::Applied(_)
    ));
}
