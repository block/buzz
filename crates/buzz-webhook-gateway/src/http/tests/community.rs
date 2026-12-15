use super::*;
use crate::{
    channel_subscriptions::ChannelSubscriptions,
    config::DeletionAuthority,
    signer::GatewayKeySigner,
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
async fn only_private_job_signatures_can_delete_and_retries_are_bound_to_the_host() {
    let state = memory_state();
    let store = Arc::clone(&state.store);
    let job = Keys::generate();
    let other = Keys::generate();
    let authority = DeletionAuthority {
        origin: ORIGIN.into(),
        pubkey: job.public_key(),
    };
    let subscriptions = Arc::new(ChannelSubscriptions::new(
        RelayScheme::Https,
        Arc::new(GatewayKeySigner::new(other.clone())),
    ));
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let public = router(state.clone());
    let disabled = private_router(state.clone(), recorder.handle(), None);
    let app = private_router(state, recorder.handle(), Some((authority, subscriptions)));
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
    let body = payload(host, operation);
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
    // Whitespace gives the retry a distinct payload digest even in the same second.
    let retry = format!("{body}\n");
    assert_eq!(
        post(&app, &sign(&job, &retry).await, &retry).await,
        StatusCode::OK
    );
    for conflict in [neighbor, payload(host, Uuid::new_v4())] {
        assert_eq!(
            post(&app, &sign(&job, &conflict).await, &conflict).await,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(
        store.apply(create, Utc::now()).await.unwrap(),
        ApplyOutcome::NotFound
    );
    let intake = Request::post(format!("/v1/webhooks/{id}"))
        .header("host", host)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        public.oneshot(intake).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}
