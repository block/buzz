use super::*;
use crate::config::IntakeHosts;
use crate::store::{InsertOutcome, NewDelivery};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{json, Value};

const SERVICE_HOST: &str = "services.example.org";
const VENDOR_HOST: &str = "hooks.example.org";
const BODY: &str = r#"{"message":"build complete"}"#;

async fn manage(
    router: &Router,
    owner: &Keys,
    method: &str,
    path: &str,
    value: Option<&Value>,
) -> (StatusCode, Value) {
    let body = value
        .map(|json| serde_json::to_vec(json).unwrap())
        .unwrap_or_default();
    let proof = signed_header(owner, method, &format!("{ORIGIN}{path}"), Some(&body));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "gateway.example.org")
        .header(AUTHORIZATION, proof)
        .body(Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cache = response.headers().get("cache-control").cloned();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    if value.get("secret").is_some() {
        assert_eq!(cache.unwrap(), "no-store");
    }
    (status, value)
}

async fn deliver(
    public: &Router,
    path: &str,
    host: &str,
    key: &str,
    id: &str,
    age: i64,
) -> StatusCode {
    let timestamp = Utc::now().timestamp() - age;
    let raw = STANDARD
        .decode(key.strip_prefix("whsec_").unwrap())
        .unwrap();
    assert_eq!(raw.len(), 32);
    let mut mac = Hmac::<Sha256>::new_from_slice(&raw).unwrap();
    mac.update(format!("{id}.{timestamp}.{BODY}").as_bytes());
    let signature = STANDARD.encode(mac.finalize().into_bytes());
    let req = Request::post(path)
        .header("host", host)
        .header("webhook-id", id)
        .header("webhook-timestamp", timestamp.to_string())
        .header("webhook-signature", format!("v1,AAAA v1,{signature}"))
        .body(Body::from(BODY))
        .unwrap();
    public.clone().oneshot(req).await.unwrap().status()
}

// Run against both stores through the real NIP-98 management and intake routers.
pub(super) async fn exercise(mut state: AppState, owner: Keys, agent: Keys) {
    state.intake_hosts = Some(IntakeHosts {
        vendor: VENDOR_HOST.into(),
        first_party: SERVICE_HOST.into(),
    });
    let private = crate::http::private_router(state.clone());
    let public = crate::router(state.clone());
    let create = "/v1/integrations";
    let config = json!({"operation_id":Uuid::new_v4(), "revision":1,"source_agent":agent.public_key(),
        "delivery_mode":"channel_subscriptions","provider":"first_party_hmac","message_expr":"payload.message"});
    let (status, registration) = manage(&private, &owner, "POST", create, Some(&config)).await;
    assert_eq!(status, StatusCode::OK, "{registration}");
    let id = Uuid::parse_str(registration["id"].as_str().unwrap()).unwrap();
    let secret = registration["secret"].as_str().unwrap();
    let path = format!("/v1/webhooks/{id}");
    assert_eq!(
        registration["delivery_url"],
        format!("https://{SERVICE_HOST}{path}")
    );
    let (_, listed) = manage(&private, &owner, "GET", create, None).await;
    assert_eq!(
        listed["integrations"][0]["delivery_url"],
        registration["delivery_url"]
    );
    assert!(!listed.to_string().contains(secret));
    let (status, retry) = manage(&private, &owner, "POST", create, Some(&config)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retry["id"], registration["id"]);
    assert!(retry.get("secret").is_none());
    assert_eq!(
        deliver(&public, &path, VENDOR_HOST, secret, "a", 0).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        deliver(&public, &path, SERVICE_HOST, secret, "a", 600).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        deliver(&public, &path, SERVICE_HOST, secret, "a", 0).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        deliver(&public, &path, SERVICE_HOST, secret, "a", 0).await,
        StatusCode::OK
    );

    let edit = format!("{create}/{id}");
    let rotation = json!({"operation_id":Uuid::new_v4(),"revision":2,"grace_seconds":60});
    let rotate = format!("{edit}/secret");
    let (_, replaced) = manage(&private, &owner, "PUT", &rotate, Some(&rotation)).await;
    let new_key = replaced["secret"].as_str().unwrap();
    assert_ne!(new_key, secret);
    let overlap = json!({"operation_id":Uuid::new_v4(),"revision":3,"grace_seconds":60});
    let (status, refused) = manage(&private, &owner, "PUT", &rotate, Some(&overlap)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["error"], "rotation_in_progress");
    let (_, replay) = manage(&private, &owner, "PUT", &rotate, Some(&rotation)).await;
    assert!(replay.get("secret").is_none());
    assert_eq!(
        deliver(&public, &path, SERVICE_HOST, secret, "b", 0).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        deliver(&public, &path, SERVICE_HOST, new_key, "c", 0).await,
        StatusCode::ACCEPTED
    );
    let after_grace = Utc::now() + chrono::Duration::seconds(61);
    assert_eq!(
        state
            .store
            .verifying_secrets(id, after_grace)
            .await
            .unwrap()
            .len(),
        1
    );

    let toggle = format!("{edit}/enabled");
    for (revision, enabled, expected) in [
        (3, false, StatusCode::GONE),
        (4, true, StatusCode::ACCEPTED),
    ] {
        let change = json!({"operation_id":Uuid::new_v4(),"revision":revision,"enabled":enabled});
        assert_eq!(
            manage(&private, &owner, "PUT", &toggle, Some(&change))
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            deliver(&public, &path, SERVICE_HOST, new_key, "d", 0).await,
            expected
        );
    }
    let revoke = json!({"operation_id":Uuid::new_v4(),"revision":5});
    assert_eq!(
        manage(
            &private,
            &owner,
            "PUT",
            &format!("{edit}/secret/revoke"),
            Some(&revoke)
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        deliver(&public, &path, SERVICE_HOST, new_key, "e", 0).await,
        StatusCode::CONFLICT
    );
    let in_flight = NewDelivery {
        integration_id: id,
        verified_revision: 4,
        delivery_id: "late".into(),
        event_type: "delivery".into(),
        body: BODY.as_bytes().to_vec(),
        received_at: Utc::now(),
    };
    assert_eq!(
        state.store.insert_delivery(in_flight).await.unwrap(),
        InsertOutcome::RegistrationChanged
    );

    assert_eq!(
        manage(&private, &owner, "POST", &format!("{edit}/delete"), None)
            .await
            .0,
        StatusCode::OK
    );

    // The same vendor signature format can be bound to either intake host.
    for first_party in [true, false] {
        let mut registration = config.clone();
        registration["operation_id"] = Uuid::new_v4().to_string().into();
        registration["provider"] = "pagerduty".into();
        registration["first_party"] = first_party.into();
        registration["secret"] = "example-signing-key".into();
        let (status, created) = manage(&private, &owner, "POST", create, Some(&registration)).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let id = created["id"].as_str().unwrap();
        let path = format!("/v1/webhooks/{id}");
        let (right, wrong) = if first_party {
            (SERVICE_HOST, VENDOR_HOST)
        } else {
            (VENDOR_HOST, SERVICE_HOST)
        };
        assert_eq!(created["delivery_url"], format!("https://{right}{path}"));
        let body = r#"{"event":{"id":"incident-1","event_type":"incident.triggered"}}"#;
        let mut mac = Hmac::<Sha256>::new_from_slice(b"example-signing-key").unwrap();
        mac.update(body.as_bytes());
        let signature = format!("v1={}", hex::encode(mac.finalize().into_bytes()));
        for (host, expected) in [
            (wrong, StatusCode::NOT_FOUND),
            (right, StatusCode::ACCEPTED),
        ] {
            let request = Request::post(&path)
                .header("host", host)
                .header("x-pagerduty-signature", &signature)
                .body(Body::from(body))
                .unwrap();
            assert_eq!(
                public.clone().oneshot(request).await.unwrap().status(),
                expected
            );
        }
        assert_eq!(
            manage(
                &private,
                &owner,
                "POST",
                &format!("{create}/{id}/delete"),
                None
            )
            .await
            .0,
            StatusCode::OK
        );
    }
}

#[tokio::test]
#[ignore = "requires BUZZ_TEST_DATABASE_URL pointing to a scratch database"]
async fn delivery_reverifies_across_a_concurrent_edit_without_spending_a_second_permit() {
    let pool = sqlx::PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    PostgresStore::migrate_scratch(&pool).await.unwrap();
    let store = Arc::new(PostgresStore::new(pool.clone()));
    let keys =
        Arc::new(SecretKeyring::new(vec![SecretKey::new("test", &[5; 32]).unwrap()]).unwrap());
    let id = Uuid::new_v4();
    let secret = [9; 32];
    let owner = Keys::generate().public_key();
    let create = Operation {
        operation_id: Uuid::new_v4(),
        integration_id: id,
        revision: 1,
        mutation: Mutation::CreateIntegration {
            registration: Some(crate::store::Registration {
                agent: Keys::generate().public_key(),
                owner,
                secret: Some(keys.seal(&secret).unwrap()),
            }),
            community_host: SERVICE_HOST.into(),
            provider: Provider::FirstPartyHmac,
            config: IntegrationConfig {
                first_party: true,
                ..Default::default()
            },
        },
    };
    store.apply(create, Utc::now()).await.unwrap();
    let public = crate::router(AppState {
        store: store.clone(),
        secrets: keys,
        user_management: None,
        intake: IntakeLimits {
            max_body_bytes: 1024,
            timestamp_tolerance_seconds: 300,
        },
        rate_limiter: Arc::new(RateLimiter::new(1)),
        now: Utc::now,
        draining: tokio_util::sync::CancellationToken::new(),
        public_scheme: RelayScheme::Https,
        intake_hosts: Some(IntakeHosts {
            vendor: VENDOR_HOST.into(),
            first_party: SERVICE_HOST.into(),
        }),
    });
    let mut editing = pool.begin().await.unwrap();
    let editor_pid: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM webhook_gateway_integrations WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_one(&mut *editing)
    .await
    .unwrap();
    let request = tokio::spawn(async move {
        deliver(
            &public,
            &format!("/v1/webhooks/{id}"),
            SERVICE_HOST,
            &format!("whsec_{}", STANDARD.encode(secret)),
            "during-edit",
            0,
        )
        .await
    });
    // The intake INSERT has already verified revision 1 when it waits for this row.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))")
                .bind(editor_pid).fetch_one(&pool).await.unwrap();
            if waiting {break;}
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("intake did not reach the revision fence");
    sqlx::query("UPDATE webhook_gateway_integrations SET revision = 2 WHERE id = $1")
        .bind(id)
        .execute(&mut *editing)
        .await
        .unwrap();
    editing.commit().await.unwrap();
    assert_eq!(request.await.unwrap(), StatusCode::ACCEPTED);
    assert!(store
        .delete_owned_integration(id, SERVICE_HOST, owner, Utc::now())
        .await
        .unwrap());
}
