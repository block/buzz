mod postgres_tests {
    use super::super::*;

    use buzz_core::TenantContext;

    use crate::handlers::groups::GROUP_PEOPLE_ONLY;

    async fn call(
        state: &Arc<AppState>,
        operator: &Keys,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = signed_operator_request(
            state.clone(),
            operator,
            "POST",
            path,
            Some(body.to_string()),
        )
        .await;
        let status = response.status();
        (status, read_json(response).await)
    }

    async fn get(state: &Arc<AppState>, operator: &Keys, path: &str) -> (StatusCode, Value) {
        let response = signed_operator_request(state.clone(), operator, "GET", path, None).await;
        let status = response.status();
        (status, read_json(response).await)
    }

    /// `(pubkey, role)` of each of a group's members.
    fn roster(group: &Value) -> Vec<(String, String)> {
        let mut roster: Vec<_> = group["members"]
            .as_array()
            .expect("members")
            .iter()
            .map(|m| {
                (
                    m["pubkey"].as_str().expect("pubkey").to_owned(),
                    m["role"].as_str().expect("role").to_owned(),
                )
            })
            .collect();
        roster.sort();
        roster
    }

    fn hex(keys: &Keys) -> String {
        keys.public_key().to_hex()
    }

    /// The kind:39002 member pubkeys the relay published for `group`.
    async fn published_members(
        state: &AppState,
        tenant: &TenantContext,
        group: Uuid,
    ) -> Vec<String> {
        let mut members: Vec<String> =
            crate::handlers::group_state_postgres_tests::group_state_tags(
                state, tenant, group, 39002,
            )
            .await
            .into_iter()
            .filter(|tag| tag[0] == "p")
            .map(|tag| tag[1].clone())
            .collect();
        members.sort();
        members
    }

    /// Stored `kind` events in `group`.
    async fn stored(
        state: &AppState,
        tenant: &TenantContext,
        group: Uuid,
        kind: u32,
    ) -> Vec<nostr::Event> {
        state
            .db
            .query_events(&EventQuery {
                kinds: Some(vec![kind as i32]),
                channel_id: Some(group),
                ..EventQuery::for_community(tenant.community())
            })
            .await
            .expect("query events")
            .into_iter()
            .map(|stored| stored.event)
            .collect()
    }

    /// The group routes act as the attested person through the group rules:
    /// only owners and admins add, rename or remove; agents are refused; and
    /// each change is published, announced and stored as a relay-signed
    /// command naming its actor, as the event path does.
    /// Mutation: have `command_actor` ignore the `actor` tag, drop
    /// `handle_side_effects` from create, or the `is_group` check from
    /// `load_group` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn operator_group_changes_follow_the_group_rules() {
        let operator = Keys::generate();
        let Some(state) = operator_test_state(std::slice::from_ref(&operator)).await else {
            return;
        };
        let [owner, member, agent, outsider] = std::array::from_fn(|_| Keys::generate());
        let host = format!("community-{}.example", Uuid::new_v4().simple());
        assert_eq!(
            provision_community(state.clone(), &operator, &host, &owner)
                .await
                .status(),
            StatusCode::OK
        );
        let community = state
            .db
            .lookup_community_by_host(&host)
            .await
            .expect("lookup community")
            .expect("community exists")
            .id;
        let tenant = TenantContext::resolved(community, &host);
        for keys in [&member, &agent] {
            state
                .db
                .add_relay_member(community, &hex(keys), "member", None, &state.relay_keypair)
                .await
                .map(|write| write.outcome)
                .expect("seed member");
            state
                .db
                .ensure_user(community, keys.public_key().as_bytes())
                .await
                .expect("ensure user");
        }
        state
            .db
            .ensure_user(community, owner.public_key().as_bytes())
            .await
            .expect("ensure owner");
        state
            .db
            .set_agent_owner(
                community,
                agent.public_key().as_bytes(),
                owner.public_key().as_bytes(),
            )
            .await
            .expect("set agent owner");
        let request = |actor: &Keys, fields: Value| {
            let mut body = serde_json::json!({
                "community_id": community.to_string(),
                "actor_pubkey": hex(actor),
            });
            body.as_object_mut()
                .expect("object")
                .extend(fields.as_object().expect("fields").clone());
            body
        };
        let groups_path = "/operator/communities/groups";
        let members_path = "/operator/communities/groups/members";
        let update_path = "/operator/communities/groups/update";

        // Someone outside the community can do nothing.
        let (status, json) = get(
            &state,
            &operator,
            &format!(
                "{groups_path}?community_id={community}&actor_pubkey={}",
                hex(&outsider)
            ),
        )
        .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_member"))
        );

        // A group naming an agent is refused; the creator owns a good one.
        let (status, json) = call(
            &state,
            &operator,
            groups_path,
            request(
                &owner,
                serde_json::json!({"name": "agents", "members": [hex(&agent)]}),
            ),
        )
        .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("rejected"))
        );
        assert!(
            json["error"]
                .as_str()
                .expect("error")
                .contains(GROUP_PEOPLE_ONLY),
            "{json}"
        );
        let (status, json) = call(
            &state,
            &operator,
            groups_path,
            request(
                &owner,
                serde_json::json!({"name": "design", "about": "reviewers"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let group = Uuid::parse_str(json["group"]["id"].as_str().expect("id")).expect("uuid");
        assert_eq!(
            roster(&json["group"]),
            vec![(hex(&owner), "owner".to_owned())]
        );
        assert_eq!(json["group"]["about"], "reviewers");
        // The create was announced and published as a client's would be,
        // and stored as a relay-signed kind:9007 naming its actor.
        assert_eq!(
            published_members(&state, &tenant, group).await,
            vec![hex(&owner)]
        );
        let created = stored(&state, &tenant, group, 40099).await;
        assert!(
            created
                .iter()
                .any(|e| e.content.contains("channel_created") && e.content.contains(&hex(&owner))),
            "{created:?}"
        );
        let create = stored(&state, &tenant, group, 9007).await;
        assert_eq!(create.len(), 1);
        assert_eq!(create[0].pubkey, state.relay_keypair.public_key());
        assert!(create[0]
            .tags
            .iter()
            .any(|t| t.as_slice() == ["actor", hex(&owner).as_str()]));

        // A member who is not an admin cannot add anyone.
        let (status, json) = call(
            &state,
            &operator,
            members_path,
            request(
                &member,
                serde_json::json!({"group_id": group, "add": [{"pubkey": hex(&member)}]}),
            ),
        )
        .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_admin")),
            "{json}"
        );

        // The owner adds the person; the agent is refused person by person.
        let (status, json) = call(
            &state,
            &operator,
            members_path,
            request(
                &owner,
                serde_json::json!({"group_id": group, "add": [{"pubkey": hex(&member)}, {"pubkey": hex(&agent)}]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["added"], serde_json::json!([hex(&member)]));
        assert_eq!(json["rejected"][0]["reason"], GROUP_PEOPLE_ONLY);
        assert_eq!(
            json["rejected"][0]["pubkeys"],
            serde_json::json!([hex(&agent)])
        );
        let mut expected = vec![hex(&owner), hex(&member)];
        expected.sort();
        assert_eq!(published_members(&state, &tenant, group).await, expected);
        let joined = stored(&state, &tenant, group, 40099).await;
        assert!(
            joined
                .iter()
                .any(|e| e.content.contains("member_joined") && e.content.contains(&hex(&member))),
            "{joined:?}"
        );

        // Only an owner or admin renames it.
        let rename = |actor: &Keys| {
            request(
                actor,
                serde_json::json!({"group_id": group, "name": "design-reviewers"}),
            )
        };
        let (status, json) = call(&state, &operator, update_path, rename(&member)).await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_admin")),
            "{json}"
        );
        let (status, json) = call(&state, &operator, update_path, rename(&owner)).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["group"]["name"], "design-reviewers");

        // A member cannot remove someone else; the owner can, and a second
        // removal changes nobody.
        let remove = |actor: &Keys| {
            request(
                actor,
                serde_json::json!({"group_id": group, "remove": [hex(&owner)]}),
            )
        };
        let (status, json) = call(&state, &operator, members_path, remove(&member)).await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("not_admin")),
            "{json}"
        );
        let kick = request(
            &owner,
            serde_json::json!({"group_id": group, "remove": [hex(&member)]}),
        );
        let (status, json) = call(&state, &operator, members_path, kick.clone()).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["removed"], serde_json::json!([hex(&member)]));
        assert_eq!(
            published_members(&state, &tenant, group).await,
            vec![hex(&owner)]
        );
        let (status, json) = call(&state, &operator, members_path, kick).await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("rejected")),
            "{json}"
        );
        assert_eq!(json["rejected"][0]["reason"], "not_member");

        // Only groups: another channel is not found.
        let stream = Uuid::new_v4();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", stream.to_string().as_str()]).expect("h"),
                Tag::parse(["name", "general-chat"]).expect("name"),
            ])
            .sign_with_keys(&owner)
            .expect("sign");
        let result = crate::handlers::ingest::ingest_event(
            &state,
            &tenant,
            event,
            crate::handlers::group_state_postgres_tests::http_auth(&owner),
        )
        .await
        .expect("create stream");
        assert!(result.accepted, "{}", result.message);
        let (status, json) = call(
            &state,
            &operator,
            update_path,
            request(
                &owner,
                serde_json::json!({"group_id": stream, "name": "renamed"}),
            ),
        )
        .await;
        assert_eq!(
            (status, json["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("group_not_found"))
        );

        // Everyone in the community reads the groups; the people picker
        // leaves agents out.
        let (status, json) = get(
            &state,
            &operator,
            &format!(
                "{groups_path}?community_id={community}&actor_pubkey={}",
                hex(&member)
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let groups = json["groups"].as_array().expect("groups");
        assert_eq!(groups.len(), 1, "{json}");
        assert_eq!(groups[0]["id"], group.to_string());
        let (status, json) = get(
            &state,
            &operator,
            &format!(
                "/operator/communities/members?community_id={community}&actor_pubkey={}",
                hex(&member)
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let people: Vec<&str> = json["members"]
            .as_array()
            .expect("members")
            .iter()
            .map(|m| m["pubkey"].as_str().expect("pubkey"))
            .collect();
        assert!(people.contains(&hex(&member).as_str()), "{json}");
        assert!(!people.contains(&hex(&agent).as_str()), "{json}");
    }
}
