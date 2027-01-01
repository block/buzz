//! Real ingress controls for signed governance and evidence.
use super::group_state_postgres_tests::{community, create_channel, state};
use super::ingest::{ingest_event, HttpAuthMethod, IngestAuth};
use buzz_auth::Scope;
use buzz_core::governance::{CheckContext, CheckStatus, Evidence, EvidenceBody, RepoCoordinate};
use nostr::{EventBuilder, Keys, Kind, Tag};

fn auth(keys: &Keys) -> IngestAuth {
    IngestAuth::Http {
        pubkey: keys.public_key(),
        scopes: vec![Scope::ReposWrite],
        auth_method: HttpAuthMethod::Nip98,
        issuer: None,
    }
}

/// These fixtures reserve repository names without publishing a Git pointer.
/// Serve missing GETs locally so the sweep exercises the real storage client.
pub(super) async fn use_empty_git_store(state: &mut std::sync::Arc<crate::state::AppState>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback_service(axum::routing::get(|| async {
        axum::http::StatusCode::NOT_FOUND
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::sync::Arc::make_mut(state).git_store = crate::api::git::store::GitStore::new(
        &format!("http://{addr}"),
        "fixture",
        "fixture",
        "fixture",
        "us-east-1",
        buzz_media::config::S3AddressingStyle::Path,
    )
    .unwrap();
}

async fn fixture() -> (
    std::sync::Arc<crate::state::AppState>,
    buzz_core::TenantContext,
    Keys,
    Evidence,
) {
    fixture_on(state().await).await
}
async fn fixture_on(
    state: std::sync::Arc<crate::state::AppState>,
) -> (
    std::sync::Arc<crate::state::AppState>,
    buzz_core::TenantContext,
    Keys,
    Evidence,
) {
    let (state, tenant, keys, subject, _) = fixture_with_channel_on(state).await;
    (state, tenant, keys, subject)
}

async fn fixture_with_channel_on(
    mut state: std::sync::Arc<crate::state::AppState>,
) -> (
    std::sync::Arc<crate::state::AppState>,
    buzz_core::TenantContext,
    Keys,
    Evidence,
    uuid::Uuid,
) {
    use_empty_git_store(&mut state).await;
    let tenant = community(&state, "git-evidence").await;
    let keys = Keys::generate();
    let channel = create_channel(&state, &tenant, &keys, &[]).await;
    let repo = RepoCoordinate {
        owner: keys.public_key().to_hex(),
        name: format!("evidence-{}", uuid::Uuid::new_v4().simple()),
    };
    buzz_db::git_repo::reserve_repo_name(
        state.db.pool(),
        tenant.community(),
        &repo.name,
        &repo.owner,
    )
    .await
    .unwrap();
    let announcement = EventBuilder::new(Kind::Custom(30617), "")
        .tags([
            Tag::parse(["d", &repo.name]).unwrap(),
            Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();
    state
        .db
        .insert_event(
            buzz_db::Scope::Channel(tenant.community(), channel),
            &announcement,
        )
        .await
        .unwrap();
    let subject = Evidence {
        community: *tenant.community().as_uuid(),
        repo: repo.to_string(),
        git_ref: "refs/heads/main".into(),
        head: "a".repeat(40),
        base: "b".repeat(40),
        context: Default::default(),
        merge: None,
        body: EvidenceBody::Approval { approved: true },
    };
    (state, tenant, keys, subject, channel)
}

async fn read_fixture_evidence(
    tx: &mut buzz_db::CommunityTx,
    repo: &RepoCoordinate,
    heads: &[String],
) -> Result<Vec<buzz_db::git_evidence::EvidenceRow>, buzz_db::DbError> {
    let channel = buzz_db::governance::repo_channel(tx, repo).await?;
    let trusted = std::collections::BTreeSet::from([repo.owner.clone()]);
    let base = "b".repeat(40);
    let subjects: Vec<_> = heads
        .iter()
        .map(|head| buzz_db::git_evidence::DecisionSubject {
            head,
            git_ref: "refs/heads/main",
            base: &base,
            reviews: true,
            checks: vec![buzz_db::git_evidence::WantedCheck {
                name: "ci",
                context: CheckContext::Commit,
                producers: trusted.iter().map(String::as_str).collect(),
            }],
        })
        .collect();
    buzz_db::git_evidence::read_in_transaction(tx, repo, channel, &subjects, false).await
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn evidence_preserves_history_and_replays_without_another_row() {
    let (state, tenant, keys, subject) = fixture().await;
    let approval = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
    for _ in 0..2 {
        ingest_event(&state, &tenant, approval.clone(), auth(&keys))
            .await
            .unwrap();
    }
    let withdrawal = Evidence {
        body: EvidenceBody::Approval { approved: false },
        ..subject.clone()
    }
    .builder()
    .unwrap()
    .sign_with_keys(&keys)
    .unwrap();
    ingest_event(&state, &tenant, withdrawal, auth(&keys))
        .await
        .unwrap();
    let other = Evidence {
        git_ref: "refs/heads/other".into(),
        head: "c".repeat(40),
        body: EvidenceBody::CheckRun {
            name: "ci".into(),
            run: 1,
            status: CheckStatus::Failed,
        },
        ..subject.clone()
    }
    .builder()
    .unwrap()
    .sign_with_keys(&keys)
    .unwrap();
    ingest_event(&state, &tenant, other, auth(&keys))
        .await
        .unwrap();
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let repo = subject.repo.parse().unwrap();
    buzz_db::git_land::hold(&mut tx, &repo)
        .await
        .unwrap()
        .unwrap();
    let rows = read_fixture_evidence(&mut tx, &repo, &["a".repeat(40), "c".repeat(40)])
        .await
        .unwrap();
    let history: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE community_id=$1 AND action='git_evidence'",
    )
    .bind(tenant.community().as_uuid())
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(history, 3);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].evidence.git_ref, "refs/heads/other");
    assert_eq!(
        rows[0].evidence.body,
        EvidenceBody::CheckRun {
            name: "ci".into(),
            run: 1,
            status: CheckStatus::Failed,
        }
    );
    assert!(rows.iter().all(|r| r.actor == keys.public_key().to_hex()));
    tx.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn evidence_withdrawal_waits_for_in_flight_land() {
    let (state, tenant, keys, mut subject) = fixture().await;
    subject.body = EvidenceBody::Approval { approved: false };
    let event = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
    let mut land = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let repo = subject.repo.parse().unwrap();
    let before = buzz_db::git_land::hold(&mut land, &repo)
        .await
        .unwrap()
        .unwrap();
    let mut writer = Box::pin(ingest_event(&state, &tenant, event, auth(&keys)));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut writer)
            .await
            .is_err(),
        "withdrawal passed the held land fence"
    );
    assert!(
        read_fixture_evidence(&mut land, &repo, &["a".repeat(40), "c".repeat(40)])
            .await
            .unwrap()
            .is_empty()
    );
    land.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), writer)
        .await
        .unwrap()
        .unwrap();
    let mut after = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    assert!(
        buzz_db::git_land::hold(&mut after, &repo)
            .await
            .unwrap()
            .unwrap()
            .version
            > before.version
    );
    assert_eq!(
        read_fixture_evidence(&mut after, &repo, &["a".repeat(40), "c".repeat(40)])
            .await
            .unwrap()
            .len(),
        0
    );
    after.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn repeated_evidence_counts_once_toward_limit() {
    let (state, tenant, keys, subject) = fixture().await;
    // Synthetic history isolates the bounded reader. Real append/signature and
    // replay behavior are exercised above; these rows are not a valid chain.
    sqlx::query("INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,detail) SELECT $1,100000+n,decode(md5(n::text),'hex'),'git_evidence',$2,$3 FROM generate_series(1,10001) n")
        .bind(tenant.community().as_uuid()).bind(keys.public_key().to_bytes().to_vec())
        .bind(serde_json::json!({"evidence":subject})).execute(state.db.pool()).await.unwrap();
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let repo = subject.repo.parse().unwrap();
    buzz_db::git_land::hold(&mut tx, &repo)
        .await
        .unwrap()
        .unwrap();
    let rows = read_fixture_evidence(&mut tx, &repo, &["a".repeat(40), "c".repeat(40)])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq, 110001);
    // Historical evidence for other commits never exhausts a new candidate's budget.
    assert!(read_fixture_evidence(&mut tx, &repo, &["d".repeat(40)])
        .await
        .unwrap()
        .is_empty());
    tx.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn evidence_limit_is_independent_for_each_candidate_head() {
    let (state, tenant, keys, subject) = fixture().await;
    let heads = ["a".repeat(40), "c".repeat(40)];
    sqlx::query("INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,detail)
        SELECT $1,100000+n,decode(md5(n::text),'hex'),'git_evidence',$5,
               jsonb_set($2::jsonb,'{evidence,head}',to_jsonb(CASE WHEN n % 2 = 0 THEN $3::text ELSE $4::text END))
        FROM generate_series(1,10001) n")
        .bind(tenant.community().as_uuid()).bind(serde_json::json!({"evidence":subject}))
        .bind(&heads[0]).bind(&heads[1]).bind(keys.public_key().to_bytes().to_vec()).execute(state.db.pool()).await.unwrap();
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let rows = read_fixture_evidence(&mut tx, &subject.repo.parse().unwrap(), &heads)
        .await
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| &r.evidence.head)
            .collect::<std::collections::BTreeSet<_>>(),
        heads.iter().collect()
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn historical_bases_do_not_displace_the_current_target_approval() {
    let (state, tenant, keys, subject) = fixture().await;
    // Archived fixture data predates the admission limit. Every row remains in the audit.
    sqlx::query("INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,detail)
        SELECT $1,100000+n,decode(md5(n::text),'hex'),'git_evidence',$2,
            jsonb_set($3::jsonb,'{evidence,base}',to_jsonb(CASE WHEN n=1 THEN $4::text ELSE lpad(to_hex(n),40,'0') END))
        FROM generate_series(1,10001) n")
        .bind(tenant.community().as_uuid()).bind(keys.public_key().to_bytes().to_vec())
        .bind(serde_json::json!({"evidence":subject})).bind(&subject.base)
        .execute(state.db.pool()).await.unwrap();
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let repo = subject.repo.parse().unwrap();
    let rows = read_fixture_evidence(&mut tx, &repo, std::slice::from_ref(&subject.head))
        .await
        .unwrap();
    assert!(rows.len() <= 2);
    assert!(rows.iter().any(|row| row.evidence.base == subject.base));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn decision_evidence_ignores_untrusted_checks_and_superseded_issuer_facts() {
    let (state, tenant, keys, subject) = fixture().await;
    let outsider = Keys::generate();
    let alternate = "0".repeat(40);
    let mut evidence = subject.clone();
    let mut statements = Vec::new();
    for (signer, base, issuer) in [
        (&keys, &subject.base, "person"),
        (&keys, &subject.base, "agent"),
        (&keys, &alternate, "person"),
        (&outsider, &subject.base, "person"),
    ] {
        evidence.base.clone_from(base);
        statements.push((signer, evidence.clone(), issuer));
    }
    for (signer, passed) in [(&keys, false), (&outsider, true)] {
        evidence.body = EvidenceBody::Check {
            name: "ci".into(),
            passed,
        };
        evidence.git_ref = "refs/heads/other".into();
        statements.push((signer, evidence.clone(), "client"));
    }
    // Write through the production audit path: the relay's own audit worker
    // appends to this community's chain while the fixture runs.
    let mut seqs = Vec::new();
    for (signer, evidence, issuer) in statements {
        let mut tx = state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
            .await
            .unwrap();
        let entry = buzz_audit::AuditService::log_in_transaction(
            &mut tx,
            buzz_audit::NewAuditEntry {
                community_id: tenant.community(),
                action: buzz_audit::AuditAction::GitEvidence,
                actor_pubkey: Some(signer.public_key().to_bytes().to_vec()),
                object_id: None,
                detail: serde_json::json!({"evidence":evidence,"issuer":issuer}),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        seqs.push(entry.seq);
    }
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let repo = subject.repo.parse().unwrap();
    let channel = buzz_db::governance::repo_channel(&mut tx, &repo)
        .await
        .unwrap();
    let trusted = std::collections::BTreeSet::from([keys.public_key().to_hex()]);
    let wanted = buzz_db::git_evidence::DecisionSubject {
        git_ref: &subject.git_ref,
        head: &subject.head,
        base: &subject.base,
        reviews: true,
        checks: vec![buzz_db::git_evidence::WantedCheck {
            name: "ci",
            context: CheckContext::Commit,
            producers: trusted.iter().map(String::as_str).collect(),
        }],
    };
    let rows = buzz_db::git_evidence::read_in_transaction(&mut tx, &repo, channel, &[wanted], true)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|r| r.seq).collect::<Vec<_>>(),
        [seqs[2], seqs[4]]
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn evidence_subject_limit_allows_existing_subject_updates() {
    let (state, tenant, keys, mut subject) = fixture().await;
    sqlx::query(
        "INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,detail)
        SELECT $1,100000+n,decode(md5(n::text),'hex'),'git_evidence',$2,
               jsonb_set($3::jsonb,'{evidence,git_ref}',to_jsonb('refs/heads/r'||n))
        FROM generate_series(1,256) n",
    )
    .bind(tenant.community().as_uuid())
    .bind(keys.public_key().to_bytes().to_vec())
    .bind(serde_json::json!({"evidence":subject}))
    .execute(state.db.pool())
    .await
    .unwrap();
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let new = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
    let error = buzz_db::git_evidence::prepare(&mut tx, &new, true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("subject limit"));
    subject.git_ref = "refs/heads/r1".into();
    subject.body = EvidenceBody::Approval { approved: false };
    let withdrawal = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
    let (_, version) = buzz_db::git_evidence::prepare(&mut tx, &withdrawal, true)
        .await
        .unwrap();
    assert!(version.is_some());
}

async fn evidence_rows(state: &crate::state::AppState, tenant: &buzz_core::TenantContext) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE community_id=$1 AND action='git_evidence'",
    )
    .bind(tenant.community().as_uuid())
    .fetch_one(state.db.pool())
    .await
    .unwrap()
}

/// A no-op leaves no event id in the audit log. A stale first submission
/// of that status is indistinguishable from a retry.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn accepted_check_noops_survive_the_freshness_window() {
    use CheckStatus::*;
    let (state, tenant, keys, subject) = fixture().await;
    let statement = |run, status, at| {
        Evidence {
            body: EvidenceBody::CheckRun {
                name: "ci".into(),
                run,
                status,
            },
            ..subject.clone()
        }
        .builder()
        .unwrap()
        .custom_created_at(nostr::Timestamp::from(at))
        .sign_with_keys(&keys)
        .unwrap()
    };
    let submit = |event| ingest_event(&state, &tenant, event, auth(&keys));
    let now = nostr::Timestamp::now().as_secs();
    let terminal = statement(2, Passed, now);
    let at = now - 121;
    let duplicate = statement(2, Passed, at);
    let late = statement(2, Pending, at);
    assert_ne!(terminal.id, duplicate.id);
    assert!(submit(terminal).await.unwrap().accepted);
    assert_eq!(evidence_rows(&state, &tenant).await, 1);

    // A new run at the same timestamp must still be rejected.
    assert!(matches!(
        submit(statement(3, Pending, at)).await,
        Err(super::ingest::IngestError::Rejected(reason)) if reason.contains("stale evidence")
    ));
    let duplicate = submit(duplicate).await.map(|r| r.accepted);
    let late = submit(late).await.map(|r| r.accepted);
    assert!(
        matches!(duplicate, Ok(true)) && matches!(late, Ok(true)),
        "duplicate pass: {duplicate:?}, late pending: {late:?}"
    );
    assert_eq!(evidence_rows(&state, &tenant).await, 1);
}

/// Within a run, a re-signed status and a late pending are accepted and
/// append nothing; a contradicting terminal is refused; a lower run is
/// history.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn check_runs_admit_each_status_once() {
    let (state, tenant, keys, subject) = fixture().await;
    let statement = |run, status| {
        Evidence {
            body: EvidenceBody::CheckRun {
                name: "ci".into(),
                run,
                status,
            },
            ..subject.clone()
        }
        .builder()
        .unwrap()
        .sign_with_keys(&keys)
        .unwrap()
    };
    let submit = |event| ingest_event(&state, &tenant, event, auth(&keys));
    use CheckStatus::*;
    submit(statement(2, Pending)).await.unwrap();
    submit(statement(2, Passed)).await.unwrap();
    assert_eq!(evidence_rows(&state, &tenant).await, 2);
    // Re-signed with a fresh id: same run and status, nothing appended.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    submit(statement(2, Passed)).await.unwrap();
    submit(statement(2, Pending)).await.unwrap();
    assert_eq!(evidence_rows(&state, &tenant).await, 2);
    assert!(
        submit(statement(2, Failed)).await.is_err(),
        "terminal-undone"
    );
    submit(statement(1, Failed)).await.unwrap();
    assert_eq!(
        evidence_rows(&state, &tenant).await,
        3,
        "a lower run is history"
    );
    // The same run on another binding is another run stream.
    let target = Evidence {
        context: CheckContext::Target,
        body: EvidenceBody::CheckRun {
            name: "ci".into(),
            run: 2,
            status: Failed,
        },
        ..subject.clone()
    };
    submit(target.builder().unwrap().sign_with_keys(&keys).unwrap())
        .await
        .unwrap();
    assert_eq!(evidence_rows(&state, &tenant).await, 4);
}

/// A v1 producer can reach either relay during the rolling upgrade.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn replaying_a_v1_pass_preserves_the_failure_in_both_queries() {
    let (state, tenant, keys, subject) = fixture().await;
    let repo = subject.repo.parse().unwrap();
    let submit = |event| ingest_event(&state, &tenant, event, auth(&keys));

    // Use the old producer's literal wire format, with no context or run.
    let pass = EventBuilder::new(
        Kind::Custom(buzz_core::kind::KIND_GIT_EVIDENCE as u16),
        r#"{"version":1,"body":{"type":"check","name":"ci","passed":true}}"#,
    )
    .tags(
        subject
            .builder()
            .unwrap()
            .sign_with_keys(&keys)
            .unwrap()
            .tags
            .iter()
            .cloned(),
    )
    .sign_with_keys(&keys)
    .unwrap();
    assert!(submit(pass.clone()).await.unwrap().accepted);
    let failure = Evidence {
        body: EvidenceBody::Check {
            name: "ci".into(),
            passed: false,
        },
        ..subject.clone()
    };
    let event = failure.builder().unwrap().sign_with_keys(&keys).unwrap();
    assert!(submit(event).await.unwrap().accepted);

    // Replaying the original pass must not supersede the failure.
    assert!(submit(pass).await.unwrap().accepted);
    assert_eq!(evidence_rows(&state, &tenant).await, 2);
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let rows = read_fixture_evidence(&mut tx, &repo, &[subject.head])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].evidence, failure);
    tx.rollback().await.unwrap();

    // The old relay selects the latest check row and ignores check_run.
    let old_view: serde_json::Value = sqlx::query_scalar(
        "SELECT detail->'evidence' FROM audit_log
         WHERE community_id=$1 AND action='git_evidence'
           AND detail->'evidence'->'body'->>'type'='check'
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(tenant.community().as_uuid())
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert_eq!(
        old_view,
        serde_json::json!({
            "community": failure.community, "repo": failure.repo, "git_ref": failure.git_ref,
            "head": failure.head, "base": failure.base,
            "body": {"type": "check", "name": "ci", "passed": false},
        })
    );
}

/// The subject limit counts what the gate judges: the merge in merge context.
/// At capacity, a retry of a recorded result is a no-op and an existing run
/// can still finish; provenance can neither open a new subject nor exhaust
/// another object's capacity.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn the_subject_limit_counts_judged_objects() {
    let (state, tenant, keys, subject) = fixture().await;
    let merge = "d".repeat(40);
    let statement = |head: &str, git_ref: &str, run, status| {
        Evidence {
            git_ref: git_ref.into(),
            head: head.into(),
            context: CheckContext::Merge,
            merge: Some(merge.clone()),
            body: EvidenceBody::CheckRun {
                name: "ci".into(),
                run,
                status,
            },
            ..subject.clone()
        }
        .builder()
        .unwrap()
        .sign_with_keys(&keys)
        .unwrap()
    };
    let submit = |event| ingest_event(&state, &tenant, event, auth(&keys));
    use CheckStatus::*;
    // The provenance head is full of approvals; the merge is not.
    let fill = |seq: i64, evidence: serde_json::Value| {
        let pool = state.db.pool().clone();
        let community = *tenant.community().as_uuid();
        let actor = keys.public_key().to_bytes().to_vec();
        async move {
            sqlx::query(
                "INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,detail)
                SELECT $1,$2+n,decode(md5(($2+n)::text),'hex'),'git_evidence',$3,
                       jsonb_set($4::jsonb,'{evidence,git_ref}',to_jsonb('refs/heads/r'||n))
                FROM generate_series(1,256) n",
            )
            .bind(community)
            .bind(seq)
            .bind(actor)
            .bind(serde_json::json!({ "evidence": evidence }))
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    fill(100000, serde_json::to_value(&subject).unwrap()).await;
    submit(statement(&subject.head, "refs/heads/main", 1, Pending))
        .await
        .unwrap();
    // The merge fills up through statements signed with another head.
    let other = "e".repeat(40);
    let row = Evidence::parse(&statement(&other, "refs/heads/main", 1, Pending)).unwrap();
    fill(200000, serde_json::to_value(&row).unwrap()).await;
    let rows = evidence_rows(&state, &tenant).await;
    submit(statement(&"f".repeat(40), "refs/heads/main", 1, Pending))
        .await
        .unwrap();
    assert_eq!(evidence_rows(&state, &tenant).await, rows, "a retry");
    // An existing subject finishes and reruns under the full head.
    submit(statement(&subject.head, "refs/heads/main", 1, Passed))
        .await
        .unwrap();
    submit(statement(&subject.head, "refs/heads/main", 2, Failed))
        .await
        .unwrap();
    assert_eq!(evidence_rows(&state, &tenant).await, rows + 2);
    // A fresh provenance head opens no new subject on the full merge.
    let Err(error) = submit(statement(&"f".repeat(40), "refs/heads/new", 1, Passed)).await else {
        panic!("a new subject on a full merge");
    };
    assert!(format!("{error:?}").contains("subject limit"), "{error:?}");
    // Merge rows signed with `other` leave its own capacity alone.
    let commit = Evidence {
        head: other,
        body: EvidenceBody::CheckRun {
            name: "ci".into(),
            run: 1,
            status: Passed,
        },
        ..subject.clone()
    };
    submit(commit.builder().unwrap().sign_with_keys(&keys).unwrap())
        .await
        .unwrap();
    assert_eq!(evidence_rows(&state, &tenant).await, rows + 3);
}

/// Synthetic evidence rows at `base + seq`, in one statement. The relay's
/// audit worker appends at the chain head + 1 asynchronously, so inserting
/// row by row lets it take a sequence between two of them that the next
/// insert then reuses (a duplicate `audit_log_pkey`). One statement leaves it
/// only the sequences before or after the batch.
async fn insert_evidence(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    base: i64,
    rows: &[(i64, &Keys, serde_json::Value)],
) {
    let rows: Vec<_> = rows
        .iter()
        .map(|(seq, signer, evidence)| {
            serde_json::json!({
                "seq": base + seq,
                "actor": signer.public_key().to_hex(),
                "detail": { "evidence": evidence },
            })
        })
        .collect();
    sqlx::query(
        "INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,detail)
         SELECT $1,r.seq,decode(md5(r.seq::text),'hex'),'git_evidence',decode(r.actor,'hex'),r.detail
         FROM jsonb_to_recordset($2) AS r(seq bigint, actor text, detail jsonb)",
    )
    .bind(tenant.community().as_uuid())
    .bind(serde_json::Value::Array(rows))
    .execute(state.db.pool())
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn legacy_check_can_fail_at_the_subject_limit() {
    let (state, tenant, keys, subject) = fixture().await;
    // The old relay stored checks without a run or context.
    let mut legacy = serde_json::to_value(&subject).unwrap();
    legacy["body"] = serde_json::json!({"type":"check","name":"ci","passed":true});
    let mut rows = vec![(1, &keys, legacy)];
    for n in 2..=256 {
        let mut approval = subject.clone();
        approval.git_ref = format!("refs/heads/r{n}");
        rows.push((n, &keys, serde_json::to_value(approval).unwrap()));
    }
    insert_evidence(&state, &tenant, 100000, &rows).await;

    let failure = |name: &str| EvidenceBody::CheckRun {
        name: name.into(),
        run: 1,
        status: CheckStatus::Failed,
    };
    let submit = |name: &str| {
        let event = Evidence {
            body: failure(name),
            ..subject.clone()
        }
        .builder()
        .unwrap()
        .sign_with_keys(&keys)
        .unwrap();
        ingest_event(&state, &tenant, event, auth(&keys))
    };
    let legacy_failure = Evidence {
        body: EvidenceBody::Check {
            name: "ci".into(),
            passed: false,
        },
        ..subject.clone()
    }
    .builder()
    .unwrap()
    .sign_with_keys(&keys)
    .unwrap();
    assert!(
        ingest_event(&state, &tenant, legacy_failure, auth(&keys))
            .await
            .unwrap()
            .accepted
    );
    submit("ci").await.unwrap();
    let Err(error) = submit("new").await else {
        panic!("admitted a new subject at capacity");
    };
    assert!(format!("{error:?}").contains("subject limit"), "{error:?}");

    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let repo: RepoCoordinate = subject.repo.parse().unwrap();
    let channel = buzz_db::governance::repo_channel(&mut tx, &repo)
        .await
        .unwrap();
    let key = keys.public_key().to_hex();
    let wanted = buzz_db::git_evidence::DecisionSubject {
        git_ref: &subject.git_ref,
        head: &subject.head,
        base: &subject.base,
        reviews: false,
        checks: vec![buzz_db::git_evidence::WantedCheck {
            name: "ci",
            context: CheckContext::Commit,
            producers: [key.as_str()].into(),
        }],
    };
    let current =
        buzz_db::git_evidence::read_in_transaction(&mut tx, &repo, channel, &[wanted], false)
            .await
            .unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].evidence.body, failure("ci"));
    tx.rollback().await.unwrap();

    // Free one approval. Both versions of ci together consume just one slot.
    sqlx::query("DELETE FROM audit_log WHERE community_id=$1 AND seq=100256")
        .bind(tenant.community().as_uuid())
        .execute(state.db.pool())
        .await
        .unwrap();
    submit("another").await.unwrap();
}

/// The land reads each producer's current run only, however many reruns
/// the history holds, finds merge results by the merge they publish, and
/// reads a stored version 1 row verbatim.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn decision_reads_current_runs_by_bound_subject() {
    let (state, tenant, keys, subject) = fixture().await;
    let merge = "d".repeat(40);
    let stranger = Keys::generate();
    let run = |context, run, status| {
        let mut e = Evidence {
            context,
            body: EvidenceBody::CheckRun {
                name: "ci".into(),
                run,
                status,
            },
            ..subject.clone()
        };
        if context == CheckContext::Merge {
            e.head = "c".repeat(40);
            e.merge = Some(merge.clone());
        }
        serde_json::to_value(e).unwrap()
    };
    // A version 1 row exactly as the base relay stored it.
    let mut v1 = serde_json::to_value(&subject).unwrap();
    v1["body"] = serde_json::json!({"type":"check","name":"ci","passed":true});
    use CheckStatus::*;
    let mut rows = vec![(1, &keys, v1)];
    for (seq, r, status) in [
        (2, 1, Pending),
        (3, 1, Passed),
        (4, 3, Pending),
        (5, 2, Passed),
    ] {
        rows.push((seq, &keys, run(CheckContext::Commit, r, status)));
    }
    rows.push((6, &keys, run(CheckContext::Merge, 1, Passed)));
    rows.push((7, &keys, run(CheckContext::Merge, 2, Failed)));
    // A newer run at a stale base is another subject's run, so it cannot
    // outrank the current run at this base.
    rows.push((8, &keys, run(CheckContext::Target, 2, Passed)));
    let mut stale = run(CheckContext::Target, 3, Passed);
    stale["base"] = "e".repeat(40).into();
    rows.push((9, &keys, stale));
    // A key outside the trusted producers is not read at all.
    rows.push((10, &stranger, run(CheckContext::Commit, 9, Passed)));
    insert_evidence(&state, &tenant, 200000, &rows).await;
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let repo: RepoCoordinate = subject.repo.parse().unwrap();
    let channel = buzz_db::governance::repo_channel(&mut tx, &repo)
        .await
        .unwrap();
    let key = keys.public_key().to_hex();
    let read = |head: &'static str, context| {
        let key = key.clone();
        (head, context, key)
    };
    let mut seqs = Vec::new();
    for (head, context, key) in [
        read("a", CheckContext::Commit),
        read("d", CheckContext::Merge),
        read("a", CheckContext::Target),
    ] {
        let head = head.repeat(40);
        let wanted = buzz_db::git_evidence::DecisionSubject {
            git_ref: &subject.git_ref,
            head: &head,
            base: &subject.base,
            reviews: false,
            checks: vec![buzz_db::git_evidence::WantedCheck {
                name: "ci",
                context,
                producers: [key.as_str()].into(),
            }],
        };
        let rows =
            buzz_db::git_evidence::read_in_transaction(&mut tx, &repo, channel, &[wanted], false)
                .await
                .unwrap();
        seqs.push(rows.iter().map(|r| r.seq - 200000).collect::<Vec<_>>());
    }
    assert_eq!(seqs, [vec![4], vec![7], vec![8]]);
    // Without signed runs the stored version 1 row is read verbatim.
    sqlx::query("DELETE FROM audit_log WHERE community_id=$1 AND seq BETWEEN 200002 AND 200010")
        .bind(tenant.community().as_uuid())
        .execute(state.db.pool())
        .await
        .unwrap();
    let wanted = buzz_db::git_evidence::DecisionSubject {
        git_ref: &subject.git_ref,
        head: &subject.head,
        base: &subject.base,
        reviews: false,
        checks: vec![buzz_db::git_evidence::WantedCheck {
            name: "ci",
            context: CheckContext::Commit,
            producers: [key.as_str()].into(),
        }],
    };
    let rows =
        buzz_db::git_evidence::read_in_transaction(&mut tx, &repo, channel, &[wanted], false)
            .await
            .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].evidence.body,
        EvidenceBody::Check {
            name: "ci".into(),
            passed: true
        }
    );
    tx.rollback().await.unwrap();
}

const FLOOR: &str =
    r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{},"max_grant_seconds":3600}}"#;
const RULES: &str = r#"{"version":1,"body":{"type":"rules","rules":[]}}"#;

fn command(
    tenant: &buzz_core::TenantContext,
    keys: &Keys,
    document: &str,
    body: &str,
) -> nostr::Event {
    buzz_core::governance::command_builder(
        *tenant.community().as_uuid(),
        &document.parse().unwrap(),
        &buzz_core::governance::ExpectedHead::Absent,
        body,
    )
    .unwrap()
    .sign_with_keys(keys)
    .unwrap()
}
async fn community_role(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    keys: &Keys,
    role: &str,
) {
    sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,$3) ON CONFLICT (community_id,pubkey) DO UPDATE SET role=EXCLUDED.role")
        .bind(tenant.community().as_uuid()).bind(keys.public_key().to_hex()).bind(role).execute(state.db.pool()).await.unwrap();
}
async fn demote(state: &crate::state::AppState, tenant: &buzz_core::TenantContext, keys: &Keys) {
    sqlx::query("UPDATE channel_members SET role='member' WHERE community_id=$1 AND pubkey=$2")
        .bind(tenant.community().as_uuid())
        .bind(keys.public_key().to_bytes().to_vec())
        .execute(state.db.pool())
        .await
        .unwrap();
}
fn authority_denied(result: Result<super::ingest::IngestResult, super::ingest::IngestError>) {
    assert!(
        matches!(result, Err(super::ingest::IngestError::AuthFailed(ref reason)) if reason.contains("governance authority required")),
        "{:?}",
        result.err()
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn repo_admin_floor() {
    let (state, tenant, keys, _) = fixture().await;
    community_role(&state, &tenant, &keys, "member").await;
    let event = command(&tenant, &keys, "floor", FLOOR);
    authority_denied(ingest_event(&state, &tenant, event.clone(), auth(&keys)).await);
    community_role(&state, &tenant, &keys, "admin").await;
    ingest_event(&state, &tenant, event, auth(&keys))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn repo_admin_labels() {
    let (state, tenant, keys, subject) = fixture().await;
    community_role(&state, &tenant, &keys, "admin").await;
    ingest_event(
        &state,
        &tenant,
        command(&tenant, &keys, "floor", FLOOR),
        auth(&keys),
    )
    .await
    .unwrap();
    community_role(&state, &tenant, &keys, "member").await;
    let event = command(
        &tenant,
        &keys,
        &format!("labels:{}", subject.repo),
        r#"{"version":1,"body":{"type":"labels","values":{}}}"#,
    );
    authority_denied(ingest_event(&state, &tenant, event.clone(), auth(&keys)).await);
    community_role(&state, &tenant, &keys, "admin").await;
    ingest_event(&state, &tenant, event, auth(&keys))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn authority_at_sign() {
    let (state, tenant, keys, subject) = fixture().await;
    let event = command(&tenant, &keys, &format!("rules:{}", subject.repo), RULES);
    demote(&state, &tenant, &keys).await;
    authority_denied(ingest_event(&state, &tenant, event, auth(&keys)).await);
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn freshness_window_only() {
    let (state, tenant, keys, subject) = fixture().await;
    let document = format!("rules:{}", subject.repo);
    let first = command(&tenant, &keys, &document, RULES);
    let second = command(&tenant, &keys, &document, &RULES.replace("[]", "[ ]"));
    assert_ne!(first.id, second.id);
    ingest_event(&state, &tenant, first, auth(&keys))
        .await
        .unwrap();
    let result = ingest_event(&state, &tenant, second, auth(&keys)).await;
    assert!(
        matches!(result, Err(super::ingest::IngestError::Rejected(ref reason)) if reason.contains("head changed")),
        "{:?}",
        result.err()
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn command_unbound() {
    let (state, tenant, keys, subject) = fixture().await;
    let event = command(&tenant, &keys, &format!("rules:{}", subject.repo), RULES);
    for name in ["community", "d", "prev"] {
        let altered = EventBuilder::new(event.kind, event.content.clone())
            .tags(
                event
                    .tags
                    .iter()
                    .filter(|tag| tag.as_slice()[0] != name)
                    .cloned(),
            )
            .sign_with_keys(&keys)
            .unwrap();
        assert!(ingest_event(&state, &tenant, altered, auth(&keys))
            .await
            .is_err());
    }
    ingest_event(&state, &tenant, event, auth(&keys))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn unrecorded_governance() {
    let (state, tenant, keys, subject) = fixture().await;
    let document = format!("rules:{}", subject.repo);
    let event = command(&tenant, &keys, &document, RULES);
    ingest_event(&state, &tenant, event.clone(), auth(&keys))
        .await
        .unwrap();
    let detail: serde_json::Value = sqlx::query_scalar("SELECT detail FROM audit_log WHERE community_id=$1 AND action='governance_changed' AND object_id=$2")
        .bind(tenant.community().as_uuid()).bind(event.id.to_hex()).fetch_one(state.db.pool()).await.unwrap();
    assert_eq!(detail["document"], document);
    assert_eq!(detail["command_id"], event.id.to_hex());
    assert_eq!(
        detail["document_body"],
        serde_json::from_str::<serde_json::Value>(RULES).unwrap()
    );
    let head = state
        .db
        .governance_head(
            tenant.community(),
            &document.parse().unwrap(),
            keys.public_key().as_bytes(),
            !state.config.require_relay_membership,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail["state"]["id"], head.id.to_hex());
}

#[test]
fn head_is_not_a_document() {
    // The default branch changes only through the default-branch land, which
    // requires a channel admin and receipts every refusal.
    let repo = format!("30617:{}:r", "a".repeat(64));
    assert!(format!("head:{repo}")
        .parse::<buzz_core::governance::DocumentId>()
        .is_err());
}

fn announce(keys: &Keys, name: &str, tag: Option<&str>, at: u64) -> nostr::Event {
    let mut tags = vec![Tag::parse(["d", name]).unwrap()];
    if let Some(tag) = tag {
        tags.push(Tag::parse(["buzz-channel", tag]).unwrap());
    }
    EventBuilder::new(Kind::Custom(30617), "")
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from(at))
        .sign_with_keys(keys)
        .unwrap()
}
async fn pin(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    repo: &RepoCoordinate,
) -> Option<uuid::Uuid> {
    sqlx::query_scalar("SELECT channel_id FROM git_repo_names WHERE community_id=$1 AND repo_id=$2")
        .bind(tenant.community().as_uuid())
        .bind(&repo.name)
        .fetch_one(state.db.pool())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn announcer_rebinds() {
    let (state, tenant, keys, subject) = fixture().await;
    let repo: RepoCoordinate = subject.repo.parse().unwrap();
    let bind = |next: uuid::Uuid| {
        let body =
            serde_json::json!({"version":1,"body":{"type":"bind","channel":next}}).to_string();
        command(&tenant, &keys, &format!("bind:{}", subject.repo), &body)
    };
    // An authorized read resolves and commits the pin from the announcement.
    let id: buzz_core::governance::DocumentId = format!("bind:{}", subject.repo).parse().unwrap();
    state
        .db
        .governance_head(
            tenant.community(),
            &id,
            keys.public_key().as_bytes(),
            !state.config.require_relay_membership,
        )
        .await
        .unwrap();
    let bound = pin(&state, &tenant, &repo)
        .await
        .expect("read pinned the repo");
    // Admin of the bound channel only: the target channel's admin must agree.
    let foreign = create_channel(&state, &tenant, &Keys::generate(), &[]).await;
    authority_denied(ingest_event(&state, &tenant, bind(foreign), auth(&keys)).await);
    assert_eq!(pin(&state, &tenant, &repo).await, Some(bound));
    // Admin of both: the pin moves in the command's own transaction.
    let next = create_channel(&state, &tenant, &keys, &[]).await;
    ingest_event(&state, &tenant, bind(next), auth(&keys))
        .await
        .unwrap();
    assert_eq!(pin(&state, &tenant, &repo).await, Some(next));
    assert_ne!(bound, next);
    // Demoted to member everywhere: announcing the repo is not authority.
    demote(&state, &tenant, &keys).await;
    let back = command(
        &tenant,
        &keys,
        &format!("bind:{}", subject.repo),
        &serde_json::json!({"version":1,"body":{"type":"bind","channel":bound}}).to_string(),
    );
    let refused = ingest_event(&state, &tenant, back, auth(&keys)).await;
    assert!(refused.is_err(), "a member cannot rebind");
    assert_eq!(pin(&state, &tenant, &repo).await, Some(next));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn announcement_must_name_the_pin() {
    let (state, tenant, keys, subject, channel) = fixture_with_channel_on(state().await).await;
    let repo: RepoCoordinate = subject.repo.parse().unwrap();
    assert_eq!(pin(&state, &tenant, &repo).await, None);
    let other = create_channel(&state, &tenant, &keys, &[]).await;
    let now = nostr::Timestamp::now().as_secs();
    let binding = channel.to_string();

    // The stored legacy announcement already determines the binding.
    let conflicting = announce(&keys, &repo.name, Some(&other.to_string()), now + 4);
    let refused = ingest_event(&state, &tenant, conflicting, auth(&keys)).await;
    assert!(
        matches!(refused, Err(super::ingest::IngestError::Rejected(ref m)) if m.contains(&binding)),
        "the stored binding must win before the first pin: {:?}",
        refused.map(|r| r.message)
    );
    assert_eq!(pin(&state, &tenant, &repo).await, None);

    let same = announce(&keys, &repo.name, Some(&binding), now + 5);
    assert!(
        ingest_event(&state, &tenant, same, auth(&keys))
            .await
            .unwrap()
            .accepted
    );
    assert_eq!(pin(&state, &tenant, &repo).await, Some(channel));
    for (tag, why) in [
        (Some(other.to_string()), "another channel"),
        (None, "no binding"),
        (Some("not-a-uuid".to_string()), "a malformed binding"),
    ] {
        let event = announce(&keys, &repo.name, tag.as_deref(), now + 6);
        let refused = ingest_event(&state, &tenant, event, auth(&keys)).await;
        assert!(
            matches!(refused, Err(super::ingest::IngestError::Rejected(ref m))
                if m.contains(&binding)),
            "{why}: {:?}",
            refused.map(|r| r.message)
        );
    }
    assert_eq!(pin(&state, &tenant, &repo).await, Some(channel));
    let same = announce(&keys, &repo.name, Some(&binding), now + 7);
    assert!(
        ingest_event(&state, &tenant, same, auth(&keys))
            .await
            .unwrap()
            .accepted
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn concurrent_announcements_cannot_disagree_with_the_first_pin() {
    use buzz_db::replaceable::ParameterizedReplacePrecondition;
    use std::time::Duration;

    let state = state().await;
    let tenant = community(&state, "concurrent-announcements").await;
    let keys = Keys::generate();
    let first_channel = create_channel(&state, &tenant, &keys, &[]).await;
    let second_channel = create_channel(&state, &tenant, &keys, &[]).await;
    let repo = RepoCoordinate {
        owner: keys.public_key().to_hex(),
        name: "concurrent-announcements".into(),
    };
    // Reserve the name without a stored announcement so either tag could
    // supply the first binding when its writer reaches the repository row.
    buzz_db::git_repo::reserve_repo_name(
        state.db.pool(),
        tenant.community(),
        &repo.name,
        &repo.owner,
    )
    .await
    .unwrap();
    assert_eq!(pin(&state, &tenant, &repo).await, None);
    let now = nostr::Timestamp::now().as_secs();
    let first = announce(&keys, &repo.name, Some(&first_channel.to_string()), now + 5);
    let second = announce(
        &keys,
        &repo.name,
        Some(&second_channel.to_string()),
        now + 6,
    );

    // Take the real replacement lock without inserting an event. The first
    // launch waits there, and the second must wait on that lock or the first
    // writer's repository row lock. The old preflight lets both reach storage
    // before either can pin its channel.
    let holder_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&holder_pool)
        .await
        .unwrap();
    let holder_db = buzz_db::Db::from_pool(holder_pool);
    let mut holder = holder_db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    holder_db
        .replace_parameterized_event_in_transaction(
            buzz_db::Scope::Home(tenant.community()),
            &mut holder,
            &first,
            &repo.name,
            ParameterizedReplacePrecondition::ExactReplayOnly,
        )
        .await
        .unwrap();
    let launch = |event| {
        let state = state.clone();
        let tenant = tenant.clone();
        let auth = auth(&keys);
        tokio::spawn(async move { ingest_event(&state, &tenant, event, auth).await })
    };
    let first_id = first.id;
    let first_task = launch(first);
    let pool = state.db.pool();
    let wait_for_writers = |count| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let blocked: i64 = sqlx::query_scalar(
                    "WITH RECURSIVE waiting(pid) AS (
                       SELECT $1::int
                       UNION
                       SELECT l.pid FROM pg_locks l JOIN waiting w
                         ON w.pid = ANY(pg_blocking_pids(l.pid)) WHERE NOT l.granted
                     ) SELECT count(*) FROM waiting WHERE pid <> $1",
                )
                .bind(holder_pid)
                .fetch_one(pool)
                .await
                .unwrap();
                if blocked >= count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("announcement writers wait for the held replacement lock");
    };
    wait_for_writers(1).await;
    let second_task = launch(second);
    wait_for_writers(2).await;
    holder.rollback().await.unwrap();

    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        (first_task.await.unwrap(), second_task.await.unwrap())
    })
    .await
    .expect("announcement writers finish");
    assert!(first.unwrap().accepted);
    let pinned = pin(&state, &tenant, &repo).await;
    let (head_id, tags): (Vec<u8>, serde_json::Value) = sqlx::query_as(
        "SELECT id, tags FROM events WHERE community_id = $1 AND pubkey = $2
           AND kind = 30617 AND d_tag = $3 AND deleted_at IS NULL
         ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(tenant.community().as_uuid())
    .bind(keys.public_key().as_bytes())
    .bind(&repo.name)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert!(
        matches!(second, Err(super::ingest::IngestError::Rejected(ref message))
            if message.contains(&first_channel.to_string())),
        "the second announcement must be rejected by the first pin: {:?}, pin={pinned:?}, tags={tags}",
        second.map(|result| result.message),
    );
    assert_eq!(pinned, Some(first_channel));
    assert_eq!(head_id, first_id.as_bytes());
    let tags: Vec<Vec<String>> = serde_json::from_value(tags).unwrap();
    assert!(tags.contains(&vec!["buzz-channel".into(), first_channel.to_string()]));
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn channel_tags_protect() {
    let (state, tenant, keys, subject) = fixture().await;
    community_role(&state, &tenant, &keys, "admin").await;
    let floor = r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["high","low"],"default":"high"}},"max_grant_seconds":3600}}"#;
    ingest_event(
        &state,
        &tenant,
        command(&tenant, &keys, "floor", floor),
        auth(&keys),
    )
    .await
    .unwrap();
    let document = format!("labels:{}", subject.repo);
    let labels = r#"{"version":1,"body":{"type":"labels","values":{"tier":"high"}}}"#;
    ingest_event(
        &state,
        &tenant,
        command(&tenant, &keys, &document, labels),
        auth(&keys),
    )
    .await
    .unwrap();
    let id = document.parse().unwrap();
    let before = state
        .db
        .governance_head(
            tenant.community(),
            &id,
            keys.public_key().as_bytes(),
            !state.config.require_relay_membership,
        )
        .await
        .unwrap()
        .unwrap();
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .unwrap();
    let channel = buzz_db::governance::repo_channel(&mut tx, &subject.repo.parse().unwrap())
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let edit = EventBuilder::new(Kind::Custom(9002), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["t", "tier:low"]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();
    ingest_event(
        &state,
        &tenant,
        edit,
        super::group_state_postgres_tests::http_auth(&keys),
    )
    .await
    .unwrap();
    let after = state
        .db
        .governance_head(
            tenant.community(),
            &id,
            keys.public_key().as_bytes(),
            !state.config.require_relay_membership,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        before, after,
        "channel metadata changed protected governance labels"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn receipts_page_real_actions_and_recheck_current_access() {
    let (state, tenant, keys, subject) = fixture().await;
    let repo = subject.repo.parse().unwrap();
    for action in [
        buzz_audit::AuditAction::GitLanded,
        buzz_audit::AuditAction::GitRefused,
        buzz_audit::AuditAction::GitRefused,
    ] {
        let mut tx = state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
            .await
            .unwrap();
        buzz_audit::AuditService::log_in_transaction(
            &mut tx,
            buzz_audit::NewAuditEntry {
                community_id: tenant.community(),
                action,
                actor_pubkey: Some(keys.public_key().to_bytes().to_vec()),
                object_id: Some(subject.repo.clone()),
                detail: serde_json::json!({"stage":"hook","reasons":["fixture"]}),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let first = state
        .db
        .git_receipts(
            tenant.community(),
            &repo,
            keys.public_key().as_bytes(),
            None,
            2,
            !state.config.require_relay_membership,
        )
        .await
        .unwrap();
    assert_eq!(first.receipts.len(), 2);
    assert_eq!(first.receipts[0].action, "git_refused");
    let second = state
        .db
        .git_receipts(
            tenant.community(),
            &repo,
            keys.public_key().as_bytes(),
            first.next_before,
            2,
            !state.config.require_relay_membership,
        )
        .await
        .unwrap();
    assert_eq!(second.receipts.len(), 1);
    assert_eq!(second.receipts[0].action, "git_landed");
    assert!(second.next_before.is_none());
    assert!(second.receipts[0].seq < first.receipts[1].seq);
    let outsider = Keys::generate();
    assert!(matches!(
        state
            .db
            .git_receipts(
                tenant.community(),
                &repo,
                outsider.public_key().as_bytes(),
                None,
                2,
                !state.config.require_relay_membership
            )
            .await,
        Err(buzz_db::DbError::AccessDenied(_))
    ));
    sqlx::query("UPDATE channel_members SET removed_at=now() WHERE community_id=$1 AND pubkey=$2")
        .bind(tenant.community().as_uuid())
        .bind(keys.public_key().to_bytes().to_vec())
        .execute(state.db.pool())
        .await
        .unwrap();
    assert!(matches!(
        state
            .db
            .git_receipts(
                tenant.community(),
                &repo,
                keys.public_key().as_bytes(),
                None,
                2,
                !state.config.require_relay_membership
            )
            .await,
        Err(buzz_db::DbError::AccessDenied(_))
    ));
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn receipts_signed_http_query_is_private_and_strict() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    let (state, tenant, keys, subject) = fixture_on(
        crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap(),
    )
    .await;
    community_role(&state, &tenant, &keys, "member").await;
    let outsider = Keys::generate();
    community_role(&state, &tenant, &outsider, "member").await;
    for (actor, filter, status) in [
        (
            &keys,
            serde_json::json!([{"git_receipts":1,"repo":subject.repo}]),
            200,
        ),
        (
            &outsider,
            serde_json::json!([{"git_receipts":1,"repo":subject.repo}]),
            403,
        ),
        (
            &keys,
            serde_json::json!([{"git_receipts":1,"repo":subject.repo,"limit":201}]),
            400,
        ),
    ] {
        let body = serde_json::to_vec(&filter).unwrap();
        let url =
            crate::api::bridge::nip98_expected_url(&state.config.relay_url, &tenant, "/query");
        let proof = EventBuilder::new(Kind::Custom(27235), "")
            .tags([
                Tag::parse(["u", &url]).unwrap(),
                Tag::parse(["method", "POST"]).unwrap(),
                Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
                Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
            ])
            .sign_with_keys(actor)
            .unwrap();
        let authorization = format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&proof).unwrap())
        );
        let response = crate::router::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/query")
                    .header("host", tenant.host())
                    .header("authorization", authorization)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let actual = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(actual, status, "{}", String::from_utf8_lossy(&bytes));
        if status == 200 {
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["git_receipts"], 1);
            assert_eq!(value["repo"], subject.repo);
            assert_eq!(value["receipts"], serde_json::json!([]));
            assert!(value.get("next_before").unwrap().is_null());
        }
    }
    assert_eq!(reads(&state, &tenant, &subject.repo).await, 0, "ungoverned");
}

/// Recorded reads of `repo`, by any key.
async fn reads(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
    repo: &str,
) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE community_id=$1 AND action='git_read' \
         AND object_id=$2 AND detail->>'door'='state'",
    )
    .bind(tenant.community().as_uuid())
    .bind(repo)
    .fetch_one(state.db.pool())
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn receipt_read_persists_pin_for_later_reads_and_evidence() {
    let (state, tenant, keys, subject) = fixture().await;
    let repo: RepoCoordinate = subject.repo.parse().unwrap();
    let pin_sql = "SELECT channel_id FROM git_repo_names WHERE community_id=$1 AND repo_id=$2";
    let before: Option<uuid::Uuid> = sqlx::query_scalar(pin_sql)
        .bind(tenant.community().as_uuid())
        .bind(&repo.name)
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    assert!(before.is_none(), "legacy fixture starts unpinned");
    state
        .db
        .git_receipts(
            tenant.community(),
            &repo,
            keys.public_key().as_bytes(),
            None,
            30,
            !state.config.require_relay_membership,
        )
        .await
        .unwrap();
    let pinned: Option<uuid::Uuid> = sqlx::query_scalar(pin_sql)
        .bind(tenant.community().as_uuid())
        .bind(&repo.name)
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    assert!(
        pinned.is_some(),
        "receipt read must commit the initialized pin"
    );

    let outsider = Keys::generate();
    let other_channel = create_channel(&state, &tenant, &outsider, &[]).await;
    let replacement = EventBuilder::new(Kind::Custom(30617), "")
        .tags([
            Tag::parse(["d", &repo.name]).unwrap(),
            Tag::parse(["buzz-channel", &other_channel.to_string()]).unwrap(),
        ])
        .custom_created_at(nostr::Timestamp::from(
            nostr::Timestamp::now().as_secs() + 1,
        ))
        .sign_with_keys(&keys)
        .unwrap();
    state
        .db
        .insert_event(
            buzz_db::Scope::Channel(tenant.community(), other_channel),
            &replacement,
        )
        .await
        .unwrap();
    state
        .db
        .git_receipts(
            tenant.community(),
            &repo,
            keys.public_key().as_bytes(),
            None,
            30,
            !state.config.require_relay_membership,
        )
        .await
        .expect("original channel retains receipt access after reannouncement");
    assert!(matches!(
        state
            .db
            .git_receipts(
                tenant.community(),
                &repo,
                outsider.public_key().as_bytes(),
                None,
                30,
                !state.config.require_relay_membership
            )
            .await,
        Err(buzz_db::DbError::AccessDenied(_))
    ));
    let approval = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
    ingest_event(&state, &tenant, approval, auth(&keys))
        .await
        .expect("original channel retains evidence access after reannouncement");
    let outsider_approval = subject
        .builder()
        .unwrap()
        .sign_with_keys(&outsider)
        .unwrap();
    assert!(
        ingest_event(&state, &tenant, outsider_approval, auth(&outsider))
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn effective_signed_http_query_reports_sources_and_defaults() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    let (state, tenant, keys, subject) = fixture_on(
        crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap(),
    )
    .await;
    community_role(&state, &tenant, &keys, "member").await;
    community_role(&state, &tenant, &keys, "admin").await;
    let floor = command(
        &tenant,
        &keys,
        "floor",
        r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"risk":{"values":["high","low"],"default":"high"}},"max_grant_seconds":3600}}"#,
    );
    ingest_event(&state, &tenant, floor, auth(&keys))
        .await
        .unwrap();
    let outsider = Keys::generate();
    community_role(&state, &tenant, &outsider, "member").await;
    for (actor, filter, status) in [
        (
            &keys,
            serde_json::json!([{"git_effective":1,"repo":subject.repo}]),
            200,
        ),
        (
            &outsider,
            serde_json::json!([{"git_effective":1,"repo":subject.repo}]),
            403,
        ),
        (
            &keys,
            serde_json::json!([{"git_effective":1,"repo":subject.repo,"limit":201}]),
            400,
        ),
        (
            &keys,
            serde_json::json!([{"git_receipts":1,"repo":subject.repo}]),
            200,
        ),
        (
            &keys,
            serde_json::json!([{"governance_head":1,"document":format!("rules:{}", subject.repo)}]),
            200,
        ),
        (
            &keys,
            serde_json::json!([{"governance_head":1,"document":"floor"}]),
            200,
        ),
        (
            &keys,
            serde_json::json!([{"git_effective":1,"repo":subject.repo}]),
            503,
        ),
    ] {
        if status == 503 {
            sqlx::query("UPDATE events SET tags=tags || $3::jsonb WHERE community_id=$1 AND kind=30617 AND pubkey=$2")
                .bind(tenant.community().as_uuid()).bind(keys.public_key().to_bytes().to_vec())
                .bind(serde_json::json!([["buzz-protect","refs/heads/*","future-unknown-rule"]]))
                .execute(state.db.pool()).await.unwrap();
        }
        let body = serde_json::to_vec(&filter).unwrap();
        let url =
            crate::api::bridge::nip98_expected_url(&state.config.relay_url, &tenant, "/query");
        let proof = EventBuilder::new(Kind::Custom(27235), "")
            .tags([
                Tag::parse(["u", &url]).unwrap(),
                Tag::parse(["method", "POST"]).unwrap(),
                Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
                Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
            ])
            .sign_with_keys(actor)
            .unwrap();
        let authorization = format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&proof).unwrap())
        );
        let response = crate::router::build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/query")
                    .header("host", tenant.host())
                    .header("authorization", authorization)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let actual = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(actual, status, "{}", String::from_utf8_lossy(&bytes));
        if status == 200 && filter[0].get("git_effective").is_some() {
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["git_effective"], 1);
            assert_eq!(value["repo"], subject.repo);
            assert_eq!(value["evaluation"], "legacy_and_governance");
            assert!(value["floor"]["head"].is_string());
            assert!(value["labels"]["head"].is_null());
            assert_eq!(value["labels"]["source"], "floor_defaults");
            assert_eq!(value["labels"]["values"]["risk"], "high");
            assert_eq!(
                value["legacy"]["default_min_roles"][0]["fast_forward"],
                "member"
            );
            assert_eq!(
                value["legacy"]["default_min_roles"][1]["fast_forward"],
                "admin"
            );
        }
    }
    // Governed by the floor: each served read of the repo's state is
    // recorded (effective, receipts, its rules); the refused, the malformed,
    // the unavailable and the community document's are not.
    assert_eq!(reads(&state, &tenant, &subject.repo).await, 3);
}

/// A community document is readable by every key it governs: a relay member
/// or a key with a role in a channel of the community, guest or archived
/// channel included. A banned key, a removed member, an agent with no role of
/// its own, an agent whose owner is banned, and a key whose only role is in a
/// DM, a deleted channel or another community are refused.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn community_documents_are_readable_by_every_key_they_govern() {
    use buzz_core::governance::DocumentId;
    let (state, tenant, keys, _) = fixture().await;
    community_role(&state, &tenant, &keys, "admin").await;
    ingest_event(
        &state,
        &tenant,
        command(&tenant, &keys, "floor", FLOOR),
        auth(&keys),
    )
    .await
    .unwrap();
    let channel = create_channel(&state, &tenant, &keys, &[]).await;
    let archived = create_channel(&state, &tenant, &keys, &[]).await;
    let pool = state.db.pool();
    let cid = *tenant.community().as_uuid();
    let role = |key: &Keys, ch: uuid::Uuid, role: &'static str| {
        let key = key.public_key().to_bytes().to_vec();
        async move {
            sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) VALUES ($1,$2,$3,$4::member_role)")
                .bind(cid).bind(ch).bind(key).bind(role).execute(pool).await.unwrap();
        }
    };
    let ban = |key: &Keys| {
        let key = key.public_key().to_bytes().to_vec();
        async move {
            sqlx::query("INSERT INTO community_bans (community_id,pubkey,banned,actor_pubkey) VALUES ($1,$2,true,$2)")
                .bind(cid).bind(key).execute(pool).await.unwrap();
        }
    };
    let agent_of = |agent: &Keys, owner: &Keys| {
        let (agent, owner) = (
            agent.public_key().to_bytes().to_vec(),
            owner.public_key().to_bytes().to_vec(),
        );
        async move {
            sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3) ON CONFLICT (community_id,pubkey) DO UPDATE SET agent_owner_pubkey=EXCLUDED.agent_owner_pubkey")
                .bind(cid).bind(agent).bind(owner).execute(pool).await.unwrap();
        }
    };
    let guest = Keys::generate();
    role(&guest, channel, "guest").await;
    let in_archived = Keys::generate();
    role(&in_archived, archived, "member").await;
    sqlx::query("UPDATE channels SET archived_at=NOW() WHERE community_id=$1 AND id=$2")
        .bind(cid)
        .bind(archived)
        .execute(pool)
        .await
        .unwrap();
    let stranger = Keys::generate();
    let in_dm = Keys::generate();
    let dm = create_channel(&state, &tenant, &keys, &[]).await;
    role(&in_dm, dm, "member").await;
    sqlx::query("UPDATE channels SET channel_type='dm' WHERE community_id=$1 AND id=$2")
        .bind(cid)
        .bind(dm)
        .execute(pool)
        .await
        .unwrap();
    let in_deleted = Keys::generate();
    let deleted = create_channel(&state, &tenant, &keys, &[]).await;
    role(&in_deleted, deleted, "member").await;
    sqlx::query("UPDATE channels SET deleted_at=NOW() WHERE community_id=$1 AND id=$2")
        .bind(cid)
        .bind(deleted)
        .execute(pool)
        .await
        .unwrap();
    let elsewhere = Keys::generate();
    let other = community(&state, "git-evidence-other").await;
    let there = create_channel(&state, &other, &keys, &[]).await;
    sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) VALUES ($1,$2,$3,'member')")
        .bind(other.community().as_uuid())
        .bind(there)
        .bind(elsewhere.public_key().to_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    let banned = Keys::generate();
    role(&banned, channel, "member").await;
    ban(&banned).await;
    let removed = Keys::generate();
    role(&removed, channel, "member").await;
    sqlx::query("UPDATE channel_members SET removed_at=NOW() WHERE community_id=$1 AND pubkey=$2")
        .bind(cid)
        .bind(removed.public_key().to_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    let roleless_agent = Keys::generate();
    agent_of(&roleless_agent, &keys).await;
    let banned_owner = Keys::generate();
    role(&banned_owner, channel, "member").await;
    ban(&banned_owner).await;
    let agent_of_banned = Keys::generate();
    role(&agent_of_banned, channel, "member").await;
    agent_of(&agent_of_banned, &banned_owner).await;
    for (who, key, readable) in [
        ("relay member", &keys, true),
        ("guest", &guest, true),
        ("role in an archived channel", &in_archived, true),
        ("stranger", &stranger, false),
        ("role only in a DM", &in_dm, false),
        ("role only in a deleted channel", &in_deleted, false),
        ("role only in another community", &elsewhere, false),
        ("banned with a role", &banned, false),
        ("removed", &removed, false),
        ("agent with no role of its own", &roleless_agent, false),
        ("agent of a banned owner", &agent_of_banned, false),
    ] {
        for id in [DocumentId::Floor, DocumentId::Trusted] {
            let read = state
                .db
                .governance_head(
                    tenant.community(),
                    &id,
                    key.public_key().as_bytes(),
                    !state.config.require_relay_membership,
                )
                .await;
            match read {
                Ok(head) => {
                    assert!(readable, "{who} read {id}");
                    assert_eq!(head.is_some(), id == DocumentId::Floor, "{who} {id}");
                }
                Err(buzz_db::DbError::AccessDenied(_)) => assert!(!readable, "{who} refused {id}"),
                Err(error) => panic!("{who} {id}: {error}"),
            }
        }
    }
}

/// NIP-IA archival is visibility, not access (NIP-IA.md:436), so an archived
/// repo admin still governs, as it still pushes.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn an_archived_repo_admin_still_governs() {
    let (state, tenant, keys, subject) = fixture().await;
    let hex = keys.public_key().to_hex();
    assert!(state
        .db
        .archive(
            buzz_db::Scope::Home(tenant.community()),
            &hex,
            "self",
            &hex,
            None,
            None,
            &"c".repeat(64)
        )
        .await
        .unwrap());
    let event = command(&tenant, &keys, &format!("rules:{}", subject.repo), RULES);
    ingest_event(&state, &tenant, event, auth(&keys))
        .await
        .expect("an archived repo admin governs");
}

/// Direct agent admission does not substitute for its recorded owner's admission.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn restricted_governance_requires_recorded_owner_admission() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    let (state, tenant, agent, subject) = fixture_on(
        crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap(),
    )
    .await;
    let owner = Keys::generate();
    community_role(&state, &tenant, &agent, "member").await;
    sqlx::query("UPDATE channel_members SET role='admin' WHERE community_id=$1 AND pubkey=$2")
        .bind(tenant.community().as_uuid())
        .bind(agent.public_key().as_bytes())
        .execute(state.db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3) ON CONFLICT (community_id,pubkey) DO UPDATE SET agent_owner_pubkey=EXCLUDED.agent_owner_pubkey")
        .bind(tenant.community().as_uuid()).bind(agent.public_key().as_bytes()).bind(owner.public_key().as_bytes()).execute(state.db.pool()).await.unwrap();
    let rules = command(&tenant, &agent, &format!("rules:{}", subject.repo), RULES);
    let next = create_channel(&state, &tenant, &agent, &[]).await;
    let bind = command(
        &tenant,
        &agent,
        &format!("bind:{}", subject.repo),
        &serde_json::json!({"version":1,"body":{"type":"bind","channel":next}}).to_string(),
    );
    for (open, owner_member, status) in
        [(false, false, 403), (true, false, 200), (false, true, 200)]
    {
        if owner_member {
            community_role(&state, &tenant, &owner, "member").await;
        } else {
            sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
                .bind(tenant.community().as_uuid())
                .bind(owner.public_key().to_hex())
                .execute(state.db.pool())
                .await
                .unwrap();
        }
        let mut configured = (*state).clone();
        std::sync::Arc::make_mut(&mut configured.config).require_relay_membership = !open;
        let configured = std::sync::Arc::new(configured);
        for filter in [
            serde_json::json!([{"governance_head":1,"document":format!("rules:{}",subject.repo)}]),
            serde_json::json!([{"git_effective":1,"repo":subject.repo}]),
            serde_json::json!([{"git_receipts":1,"repo":subject.repo}]),
        ] {
            let body = serde_json::to_vec(&filter).unwrap();
            let url = crate::api::bridge::nip98_expected_url(
                &configured.config.relay_url,
                &tenant,
                "/query",
            );
            let proof = EventBuilder::new(Kind::Custom(27235), "")
                .tags([
                    Tag::parse(["u", &url]).unwrap(),
                    Tag::parse(["method", "POST"]).unwrap(),
                    Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
                    Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
                ])
                .sign_with_keys(&agent)
                .unwrap();
            let authorization = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&proof).unwrap())
            );
            let response = crate::router::build_router(configured.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/query")
                        .header("host", tenant.host())
                        .header("authorization", authorization)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let actual = response.status().as_u16();
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            assert_eq!(
                actual,
                status,
                "open={open} owner_member={owner_member} filter={filter}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        // The shared HTTP/WS ingestion path must also enforce the configured policy.
        if !open {
            for event in [&rules, &bind] {
                let result = ingest_event(&configured, &tenant, event.clone(), auth(&agent)).await;
                if owner_member {
                    result.unwrap();
                } else {
                    authority_denied(result);
                }
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn evidence_records_verified_owner_and_refuses_owner_switch() {
    let (state, tenant, agent, subject) = fixture().await;
    let owner = Keys::generate();
    let approval = |owner: &Keys| {
        let tag = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
        let parts: Vec<String> = serde_json::from_str(&tag).unwrap();
        subject
            .builder()
            .unwrap()
            .tags([Tag::parse(parts).unwrap()])
            .sign_with_keys(&agent)
            .unwrap()
    };
    // A signed statement for a different community must not mint an owner here.
    let wrong_subject = Evidence {
        community: uuid::Uuid::new_v4(),
        ..subject.clone()
    };
    let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let parts: Vec<String> = serde_json::from_str(&tag).unwrap();
    let wrong_tenant = wrong_subject
        .builder()
        .unwrap()
        .tags([Tag::parse(parts).unwrap()])
        .sign_with_keys(&agent)
        .unwrap();
    assert!(ingest_event(&state, &tenant, wrong_tenant, auth(&agent))
        .await
        .is_err());
    assert!(
        state
            .db
            .get_agent_channel_policy(
                buzz_db::Scope::Home(tenant.community()),
                agent.public_key().as_bytes()
            )
            .await
            .unwrap()
            .and_then(|(_, owner)| owner)
            .is_none(),
        "cross-community evidence must not record an owner"
    );

    let event = approval(&owner);
    ingest_event(&state, &tenant, event.clone(), auth(&agent))
        .await
        .unwrap();
    let policy = state
        .db
        .get_agent_channel_policy(
            buzz_db::Scope::Home(tenant.community()),
            agent.public_key().as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(
        policy.and_then(|(_, owner)| owner),
        Some(owner.public_key().to_bytes().to_vec()),
        "verified evidence owner must be available to the land's reviewer classification"
    );
    ingest_event(&state, &tenant, event, auth(&agent))
        .await
        .unwrap();
    let switched = approval(&Keys::generate());
    assert!(
        ingest_event(&state, &tenant, switched.clone(), auth(&agent))
            .await
            .is_err()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE community_id=$1 AND action='git_evidence' AND object_id=$2")
        .bind(tenant.community().as_uuid()).bind(switched.id.to_hex()).fetch_one(state.db.pool()).await.unwrap();
    assert_eq!(
        count, 0,
        "refused owner switch must not leave accepted evidence"
    );
}

/// On a members-only relay, an agent whose only admission is its owner
/// submits a governance command over HTTP as it reads one: the door admits
/// it through that owner, and the handler judges the owner's stored grant.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn http_governance_commands_are_admitted_like_their_reads() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    let (state, tenant, owner, subject) = fixture_on(
        crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap(),
    )
    .await;
    community_role(&state, &tenant, &owner, "member").await;
    let mut configured = (*state).clone();
    let config = std::sync::Arc::make_mut(&mut configured.config);
    config.require_relay_membership = true;
    config.allow_nip_oa_auth = true;
    let state = std::sync::Arc::new(configured);
    let agent = Keys::generate();
    let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let post = |path: &'static str, body: Vec<u8>, tag: Option<String>| {
        let state = state.clone();
        let tenant = tenant.clone();
        let agent = agent.clone();
        async move {
            let url =
                crate::api::bridge::nip98_expected_url(&state.config.relay_url, &tenant, path);
            let proof = EventBuilder::new(Kind::Custom(27235), "")
                .tags([
                    Tag::parse(["u", &url]).unwrap(),
                    Tag::parse(["method", "POST"]).unwrap(),
                    Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
                    Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
                ])
                .sign_with_keys(&agent)
                .unwrap();
            let authorization = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&proof).unwrap())
            );
            let mut request = Request::builder()
                .method("POST")
                .uri(path)
                .header("host", tenant.host())
                .header("authorization", authorization);
            if let Some(tag) = tag {
                request = request.header("x-auth-tag", tag);
            }
            let response = crate::router::build_router(state)
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            let status = response.status().as_u16();
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };
    let document = format!("rules:{}", subject.repo);
    let read = serde_json::to_vec(&serde_json::json!([{"governance_head":1,"document":document}]))
        .unwrap();
    let repo = subject.repo.parse().unwrap();
    let (pool, community, repo) = (state.db.pool().clone(), tenant.community(), &repo);
    let (from, to) = (owner.public_key(), agent.public_key());
    let give = |level: &'static str| {
        let pool = pool.clone();
        async move {
            crate::api::git::authority::test_grants::give(
                &pool,
                community,
                from.as_bytes(),
                to.as_bytes(),
                Some(repo),
                level,
                Some(600),
            )
            .await
        }
    };
    give("read").await;
    let (status, body) = post("/query", read, Some(tag.clone())).await;
    assert_eq!(status, 200, "the read is admitted: {body}");
    let command = || {
        buzz_core::governance::command_builder(
            *tenant.community().as_uuid(),
            &document.parse().unwrap(),
            &buzz_core::governance::ExpectedHead::Absent,
            RULES,
        )
        .unwrap()
        .tags([Tag::parse(serde_json::from_str::<Vec<String>>(&tag).unwrap()).unwrap()])
        .sign_with_keys(&agent)
        .unwrap()
    };
    let (status, body) = post(
        "/events",
        serde_json::to_vec(&command()).unwrap(),
        Some(tag.clone()),
    )
    .await;
    assert_eq!(status, 403, "admitted, but no grant to manage: {body}");
    give("manage").await;
    let (status, body) = post(
        "/events",
        serde_json::to_vec(&command()).unwrap(),
        Some(tag.clone()),
    )
    .await;
    assert_eq!(status, 200, "the stored grant manages: {body}");
}

/// A check producer the channel made a writer has no result admitted, even
/// as an agent whose reading owner granted it this repo: the same writer
/// rule as every read, so PR 5 adds no role ranking of its own. Only the
/// agent arm tells the rule apart; a direct writer is already no reader.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_writer_check_producer_is_refused_through_its_owners_grant() {
    let (state, tenant, owner, subject, channel) = fixture_with_channel_on(state().await).await;
    let (cid, pool) = (*tenant.community().as_uuid(), state.db.pool());
    let agent = Keys::generate();
    sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3)")
        .bind(cid)
        .bind(agent.public_key().to_bytes().to_vec())
        .bind(owner.public_key().to_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    let repo: RepoCoordinate = subject.repo.parse().unwrap();
    sqlx::query(
        "INSERT INTO git_grants (community_id, grant_event_id, owner_pubkey, agent_pubkey, \
         repo_owner, repo_id, level, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, 'read', clock_timestamp() - interval '20 seconds', \
         clock_timestamp() + interval '600 seconds')",
    )
    .bind(cid)
    .bind(Keys::generate().public_key().to_hex())
    .bind(owner.public_key().to_bytes().to_vec())
    .bind(agent.public_key().to_bytes().to_vec())
    .bind(&repo.owner)
    .bind(&repo.name)
    .execute(pool)
    .await
    .unwrap();
    let run = |run| {
        Evidence {
            body: EvidenceBody::CheckRun {
                name: "ci".into(),
                run,
                status: CheckStatus::Passed,
            },
            ..subject.clone()
        }
        .builder()
        .unwrap()
        .sign_with_keys(&agent)
        .unwrap()
    };
    // With no role of its own, the owner's grant admits the agent's result.
    ingest_event(&state, &tenant, run(1), auth(&agent))
        .await
        .unwrap();
    assert_eq!(evidence_rows(&state, &tenant).await, 1);
    sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) VALUES ($1,$2,$3,'writer')")
        .bind(cid)
        .bind(channel)
        .bind(agent.public_key().to_bytes().to_vec())
        .execute(pool)
        .await
        .unwrap();
    authority_denied(ingest_event(&state, &tenant, run(2), auth(&agent)).await);
    assert_eq!(evidence_rows(&state, &tenant).await, 1);
}
