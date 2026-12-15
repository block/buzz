//! `buzz sidebar sections` — your own channel sections, the same synced
//! preference the desktop sidebar edits (kind:30078, d=`channel-workspaces`,
//! NIP-44 encrypted to yourself; see [`super::sidebar_workspaces`]).
//!
//! Like desktop, reads merge the legacy `channel-sections` document into the
//! workspaces record while its import is open, and every write publishes only
//! `channel-workspaces`. Every write is one read of the current head followed
//! by one publish, so a multi-channel `move` lands atomically. A head this CLI
//! cannot read is never overwritten.

use serde_json::{json, Value};

use super::sidebar_doc::{self, Projection, Section};
use super::sidebar_sync::{self, channel_ids, Lane};
use super::sidebar_workspaces::{self as workspaces, Legacy, Record};
use super::{sidebar_flags, sidebar_sort};
use crate::client::BuzzClient;
use crate::error::CliError;
use crate::{SidebarCmd, SidebarSectionsCmd};

const LANE: Lane = Lane {
    d_tag: "channel-workspaces",
    label: "sidebar workspaces",
};
const LEGACY_LANE: Lane = Lane {
    d_tag: "channel-sections",
    label: "sidebar sections",
};

/// Sidebar groups other than sections that `reorder` accepts by name.
const HOME_GROUPS: [&str; 5] = ["pages", "solo", "starred", "channels", "dms"];

/// The workspaces record as desktop reads it: the head with legacy leaves
/// imported, or the legacy document alone while no head exists.
struct Loaded {
    head_created_at: u64,
    payload: Record,
    legacy: Option<Legacy>,
}

async fn read_legacy(client: &BuzzClient) -> Result<Legacy, CliError> {
    let (_, tree) = sidebar_sync::fetch_tree(client, LEGACY_LANE, &sidebar_doc::SECTIONS).await?;
    workspaces::legacy_from_projection(&sidebar_doc::project(&tree)).map_err(CliError::Other)
}

async fn load(client: &BuzzClient) -> Result<Loaded, CliError> {
    let legacy = read_legacy(client).await;
    let head =
        sidebar_sync::fetch_head(client, LANE, |json, _| Record::from_json(json).ok()).await?;
    Ok(match head.doc {
        Some(record) => {
            let legacy = if record.legacy_import_closed {
                legacy.ok()
            } else {
                Some(legacy?)
            };
            Loaded {
                head_created_at: head.created_at,
                payload: workspaces::import_fallback(record, legacy.as_ref()),
                legacy,
            }
        }
        None => {
            let legacy = legacy?;
            Loaded {
                head_created_at: 0,
                payload: workspaces::base_record(&legacy),
                legacy: Some(legacy),
            }
        }
    })
}

/// The live sections and assignments in your current sidebar.
pub(super) async fn fetch_view(client: &BuzzClient) -> Result<Projection, CliError> {
    Ok(load(client).await?.payload.projection().0)
}

/// A live section by exact id, or by exact name when that name is unique.
pub(super) fn resolve<'a>(view: &'a Projection, key: &str) -> Result<&'a Section, CliError> {
    if let Some(section) = view.sections.iter().find(|s| s.id == key) {
        return Ok(section);
    }
    let key = key.trim();
    let mut named = view.sections.iter().filter(|s| s.name == key);
    match (named.next(), named.next()) {
        (Some(section), None) => Ok(section),
        (Some(_), Some(_)) => Err(CliError::Usage(format!(
            "more than one section is named \"{key}\"; pass the section id from `buzz sidebar sections list`"
        ))),
        (None, _) => Err(CliError::NotFound(format!(
            "no section has the id or name \"{key}\""
        ))),
    }
}

fn section_name(name: &str) -> Result<String, CliError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(CliError::Usage("section name must not be empty".into()));
    }
    if name.encode_utf16().count() > 256 {
        return Err(CliError::Usage(
            "section name must be at most 256 characters".into(),
        ));
    }
    Ok(name.to_string())
}

fn section_icon(icon: Option<&str>) -> Result<Option<String>, CliError> {
    match icon.map(str::trim) {
        Some("") => Err(CliError::Usage(
            "--icon must not be empty; use --clear-icon to remove an icon".into(),
        )),
        Some(icon) if icon.encode_utf16().count() > 128 => Err(CliError::Usage(
            "--icon must be at most 128 characters".into(),
        )),
        icon => Ok(icon.map(str::to_string)),
    }
}

/// Reads the head, applies `apply`, and publishes the result once. Returns
/// the write response, or an `unchanged` response without publishing.
async fn edit(
    client: &BuzzClient,
    apply: impl FnOnce(&Record, &Projection) -> Result<Record, CliError>,
) -> Result<Value, CliError> {
    let loaded = load(client).await?;
    let view = loaded.payload.projection().0;
    let next = apply(&loaded.payload, &view)?;
    if next == loaded.payload {
        return Ok(sidebar_sync::unchanged());
    }
    if !next.within_limits() {
        return Err(CliError::Usage(format!(
            "the sidebar supports at most {} sections and {} channel assignments",
            workspaces::MAX_WORKSPACES,
            workspaces::MAX_ASSIGNMENTS
        )));
    }
    let signed = workspaces::payload_for_signing(&next, loaded.legacy.as_ref(), &loaded.payload)
        .map_err(CliError::Usage)?;
    let plaintext = serde_json::to_string(&signed)
        .map_err(|e| CliError::Other(format!("failed to encode {}: {e}", LANE.label)))?;
    sidebar_sync::publish(client, LANE, plaintext, loaded.head_created_at).await
}

fn rejected(message: String) -> CliError {
    CliError::Usage(message)
}

async fn run(cmd: SidebarSectionsCmd, client: &BuzzClient) -> Result<Value, CliError> {
    match cmd {
        SidebarSectionsCmd::List => {
            let (view, order) = load(client).await?.payload.projection();
            let mut list = serde_json::to_value(view)
                .map_err(|e| CliError::Other(format!("failed to encode sections: {e}")))?;
            list["sectionOrder"] = json!(order);
            Ok(list)
        }
        SidebarSectionsCmd::Create { name, icon } => {
            let name = section_name(&name)?;
            let icon = section_icon(icon.as_deref())?;
            let id = uuid::Uuid::new_v4().to_string();
            let mut response = edit(client, |record, _| {
                Ok(workspaces::create_section(
                    record,
                    &id,
                    &name,
                    icon.as_deref(),
                ))
            })
            .await?;
            response["section_id"] = json!(id);
            Ok(response)
        }
        SidebarSectionsCmd::Update {
            section,
            name,
            icon,
            clear_icon,
        } => {
            if name.is_none() && icon.is_none() && !clear_icon {
                return Err(CliError::Usage(
                    "pass --name, --icon, or --clear-icon".into(),
                ));
            }
            let name = name.as_deref().map(section_name).transpose()?;
            let icon = section_icon(icon.as_deref())?;
            edit(client, |record, view| {
                let id = resolve(view, &section)?.id.clone();
                let icon = (clear_icon || icon.is_some()).then_some(icon.as_deref());
                workspaces::update_section(record, &id, name.as_deref(), icon).map_err(rejected)
            })
            .await
        }
        SidebarSectionsCmd::Delete { section } => {
            edit(client, |record, view| {
                Ok(workspaces::remove_section(
                    record,
                    &resolve(view, &section)?.id,
                ))
            })
            .await
        }
        SidebarSectionsCmd::Reorder { sections } => {
            edit(client, |record, view| {
                let keys = sections
                    .iter()
                    .map(|key| {
                        if HOME_GROUPS.contains(&key.as_str()) {
                            return Ok(key.clone());
                        }
                        Ok(format!("group:{}", resolve(view, key)?.id))
                    })
                    .collect::<Result<Vec<_>, CliError>>()?;
                workspaces::reorder(record, &keys).map_err(rejected)
            })
            .await
        }
        SidebarSectionsCmd::Move { channels, section } => {
            let channels = channel_ids(&channels)?;
            edit(client, |record, view| {
                let id = resolve(view, &section)?.id.clone();
                workspaces::assign(record, &channels, Some(&id)).map_err(rejected)
            })
            .await
        }
        SidebarSectionsCmd::Unassign { channels } => {
            let channels = channel_ids(&channels)?;
            edit(client, |record, _| {
                workspaces::assign(record, &channels, None).map_err(rejected)
            })
            .await
        }
    }
}

pub async fn dispatch(cmd: SidebarCmd, client: &BuzzClient) -> Result<(), CliError> {
    let output = match cmd {
        SidebarCmd::Sections(cmd) => run(cmd, client).await?,
        SidebarCmd::Sort(cmd) => sidebar_sort::run(cmd, client).await?,
        SidebarCmd::Stars(cmd) => {
            sidebar_flags::run(&sidebar_flags::STARS, cmd.into(), client).await?
        }
        SidebarCmd::Mutes(cmd) => {
            sidebar_flags::run(&sidebar_flags::MUTES, cmd.into(), client).await?
        }
        SidebarCmd::Projects(cmd) => {
            sidebar_flags::run(&sidebar_flags::PROJECTS, cmd.into(), client).await?
        }
    };
    println!("{output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::sidebar_doc::{Edit, Stamp, Tree};
    use super::super::sidebar_sync::now;
    use super::super::sidebar_sync::test_support::{self, Shared};
    use super::*;
    use crate::credentials::Credentials;
    use nostr::Keys;

    async fn setup() -> (BuzzClient, Shared) {
        test_support::setup().await
    }

    fn seed_at(client: &BuzzClient, relay: &Shared, plaintext: &str, created_at: u64) -> Value {
        test_support::seed_at(client, relay, LANE, plaintext, created_at)
    }

    fn seed(client: &BuzzClient, relay: &Shared, plaintext: &str) {
        seed_at(client, relay, plaintext, now().as_secs());
    }

    fn workspaces_doc(sections: &[(&str, &str)], assignments: Value) -> String {
        let sections: Vec<Value> = sections
            .iter()
            .enumerate()
            .map(|(order, (id, name))| json!({"id": id, "name": name, "order": order}))
            .collect();
        json!({"version": 1, "sections": sections, "assignments": assignments, "sectionOrder": []})
            .to_string()
    }

    fn seed_legacy(client: &BuzzClient, relay: &Shared, names: &[&str], at: u64) {
        let mut tree = Tree::new();
        let stamp = Stamp {
            now_ms: 1,
            dev: "0123456789abcdef".into(),
        };
        let mut edit = Edit::new(&mut tree, &stamp);
        for name in names {
            edit.create_section(&format!("id-{name}"), name, None);
        }
        let plaintext = sidebar_doc::encode(&sidebar_doc::SECTIONS, &tree).to_string();
        test_support::seed_at(client, relay, LEGACY_LANE, &plaintext, at);
    }

    use test_support::{published, published_count};

    const C1: &str = "11111111-1111-4111-8111-111111111111";
    const C2: &str = "22222222-2222-4222-8222-222222222222";
    const C3: &str = "abcdef01-2345-4678-89ab-cdef01234567";

    fn mv(channels: &[&str], section: &str) -> SidebarSectionsCmd {
        SidebarSectionsCmd::Move {
            channels: channels.iter().map(|c| c.to_string()).collect(),
            section: section.into(),
        }
    }

    #[tokio::test]
    async fn sets_up_a_sidebar_in_one_pass_and_syncs_desktop_format() {
        let (client, relay) = setup().await;
        let list = run(SidebarSectionsCmd::List, &client).await.unwrap();
        assert_eq!(
            list,
            json!({
                "sections": [],
                "assignments": {},
                "sectionOrder": ["pages", "solo", "starred", "channels", "dms"],
            })
        );

        let eng = run(
            SidebarSectionsCmd::Create {
                name: "  Engineering ".into(),
                icon: Some("🛠".into()),
            },
            &client,
        )
        .await
        .unwrap();
        let eng_id = eng["section_id"].as_str().unwrap().to_string();
        run(
            SidebarSectionsCmd::Create {
                name: "Design".into(),
                icon: None,
            },
            &client,
        )
        .await
        .unwrap();

        let before = published_count(&relay);
        run(mv(&[C1, C2], "Engineering"), &client).await.unwrap();
        assert_eq!(published_count(&relay), before + 1);

        let (event, doc) = published(&client, &relay);
        assert_eq!(event.kind.as_u16(), 30078);
        assert!(event.tags.iter().any(|t| t.as_slice() == ["d", LANE.d_tag]));
        assert!(event.tags.iter().any(|t| t.as_slice() == ["t", LANE.d_tag]));
        assert_eq!(doc["version"], json!(1));
        assert_eq!(doc["assignments"][C1], json!(eng_id));
        assert_eq!(doc["sections"][0]["icon"], json!("🛠"));
        assert_eq!(doc["sections"][0]["name"], json!("Engineering"));
        assert!(doc.get("meta").is_none());

        let again = run(mv(&[C1, C2], &eng_id), &client).await.unwrap();
        assert_eq!(again["message"], json!("unchanged"));
        assert_eq!(published_count(&relay), before + 1);

        let err = run(mv(&[C1, "not-a-uuid"], "Design"), &client)
            .await
            .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)), "{err:?}");
        let err = run(mv(&[C1], "Nope"), &client).await.unwrap_err();
        assert!(matches!(err, CliError::NotFound(_)), "{err:?}");
        assert_eq!(published_count(&relay), before + 1);

        run(
            SidebarSectionsCmd::Reorder {
                sections: vec!["Design".into(), "starred".into()],
            },
            &client,
        )
        .await
        .unwrap();
        run(
            SidebarSectionsCmd::Update {
                section: eng_id.clone(),
                name: Some("Eng".into()),
                icon: None,
                clear_icon: true,
            },
            &client,
        )
        .await
        .unwrap();
        run(
            SidebarSectionsCmd::Unassign {
                channels: vec![C2.into()],
            },
            &client,
        )
        .await
        .unwrap();
        run(
            SidebarSectionsCmd::Delete {
                section: "Design".into(),
            },
            &client,
        )
        .await
        .unwrap();

        let list = run(SidebarSectionsCmd::List, &client).await.unwrap();
        assert_eq!(
            list["sections"],
            json!([{"id": eng_id, "name": "Eng", "order": 0}])
        );
        assert_eq!(list["assignments"], json!({C1: eng_id}));
        let (_, doc) = published(&client, &relay);
        assert_eq!(doc["sections"], list["sections"]);
        assert!(doc.get("unfiled").is_none());
        for event in relay.lock().unwrap().events.iter() {
            assert!(event["tags"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == &json!(["d", "channel-workspaces"])));
        }
    }

    #[tokio::test]
    async fn merges_the_legacy_document_and_never_writes_it() {
        let (client, relay) = setup().await;
        seed_legacy(&client, &relay, &["Mobile"], 5);
        let list = run(SidebarSectionsCmd::List, &client).await.unwrap();
        assert_eq!(list["sections"][0]["name"], json!("Mobile"));

        run(mv(&[C1], "Mobile"), &client).await.unwrap();
        let (event, doc) = published(&client, &relay);
        assert!(event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["d", "channel-workspaces"]));
        assert_eq!(doc["assignments"][C1], json!("id-Mobile"));
        assert_eq!(published_count(&relay), 2);

        // A legacy section made after the head was written is imported.
        seed_legacy(&client, &relay, &["Mobile", "Late"], 6);
        let list = run(SidebarSectionsCmd::List, &client).await.unwrap();
        let names: Vec<_> = list["sections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].clone())
            .collect();
        assert_eq!(names, [json!("Mobile"), json!("Late")]);
    }

    #[tokio::test]
    async fn never_overwrites_an_unreadable_head() {
        let (client, relay) = setup().await;
        seed(
            &client,
            &relay,
            &workspaces_doc(&[("m1", "Mobile")], json!({})),
        );
        run(mv(&[C1], "m1"), &client).await.unwrap();

        seed_at(
            &client,
            &relay,
            r#"{"version":1,"sections":[],"assignments":{},"sectionOrder":[],"future":1}"#,
            now().as_secs() + 100,
        );
        let count = published_count(&relay);
        assert!(run(SidebarSectionsCmd::List, &client).await.is_err());
        assert!(run(mv(&[C2], "m1"), &client).await.is_err());
        assert_eq!(published_count(&relay), count);
    }

    #[tokio::test]
    async fn picks_the_newest_head_and_publishes_after_it() {
        let (client, relay) = setup().await;
        let future = now().as_secs() + 1_000;
        let doc = |name| workspaces_doc(&[(name, name)], json!({}));
        seed_at(&client, &relay, &doc("Old"), future - 1);
        let a = seed_at(&client, &relay, &doc("A"), future);
        let b = seed_at(&client, &relay, &doc("B"), future);
        let winner = if a["id"].as_str() < b["id"].as_str() {
            "A"
        } else {
            "B"
        };
        let list = run(SidebarSectionsCmd::List, &client).await.unwrap();
        assert_eq!(list["sections"][0]["name"], json!(winner));

        let other =
            BuzzClient::new(String::new(), Credentials::from_keys(Keys::generate())).unwrap();
        seed_at(&other, &relay, &doc("Theirs"), future + 5);

        run(mv(&[&C3.to_uppercase()], winner), &client)
            .await
            .unwrap();
        let (event, doc) = published(&client, &relay);
        assert_eq!(event.created_at.as_secs(), future + 1);
        assert_eq!(doc["assignments"][C3], json!(winner));
    }

    #[tokio::test]
    async fn refuses_a_tampered_head_and_oversized_documents() {
        let (client, relay) = setup().await;
        let mut head = seed_at(
            &client,
            &relay,
            &workspaces_doc(&[("a", "A")], json!({})),
            10,
        );
        head["content"] = json!("tampered");
        relay.lock().unwrap().events = vec![head];
        let err = run(mv(&[C1], "A"), &client).await.unwrap_err();
        assert!(matches!(err, CliError::Other(_)), "{err:?}");
        assert_eq!(published_count(&relay), 1);

        let ids: Vec<String> = (0..workspaces::MAX_WORKSPACES)
            .map(|i| i.to_string())
            .collect();
        let pairs: Vec<(&str, &str)> = ids.iter().map(|i| (i.as_str(), i.as_str())).collect();
        relay.lock().unwrap().events.clear();
        seed(&client, &relay, &workspaces_doc(&pairs, json!({})));
        let err = run(
            SidebarSectionsCmd::Create {
                name: "one too many".into(),
                icon: None,
            },
            &client,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)), "{err:?}");

        relay.lock().unwrap().events.clear();
        seed(&client, &relay, &workspaces_doc(&[("0", "0")], json!({})));
        let rename = |len: usize| SidebarSectionsCmd::Update {
            section: "0".into(),
            name: Some("x".repeat(len)),
            icon: None,
            clear_icon: false,
        };
        let err = run(rename(257), &client).await.unwrap_err();
        assert!(matches!(err, CliError::Usage(_)), "{err:?}");
        assert_eq!(published_count(&relay), 1);

        let err = run(
            SidebarSectionsCmd::Update {
                section: "0".into(),
                name: None,
                icon: Some("  ".into()),
                clear_icon: false,
            },
            &client,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Usage(_)), "{err:?}");
    }

    #[tokio::test]
    async fn an_unreadable_legacy_record_fails_an_open_import() {
        let (client, relay) = setup().await;
        seed(
            &client,
            &relay,
            &workspaces_doc(&[("w", "W")], json!({ C1: "w" })),
        );
        test_support::seed_at(&client, &relay, LEGACY_LANE, "not json", now().as_secs());
        let before = published_count(&relay);
        let err = run(
            SidebarSectionsCmd::Unassign {
                channels: vec![C1.into()],
            },
            &client,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unreadable"), "{err}");
        assert_eq!(published_count(&relay), before);
    }

    #[tokio::test]
    async fn an_unreadable_legacy_record_is_ignored_once_import_closed() {
        let (client, relay) = setup().await;
        let mut doc: Value =
            serde_json::from_str(&workspaces_doc(&[("w", "W")], json!({ C1: "w" }))).unwrap();
        doc["legacyImportClosed"] = json!(true);
        seed(&client, &relay, &doc.to_string());
        test_support::seed_at(&client, &relay, LEGACY_LANE, "not json", now().as_secs());
        let list = run(SidebarSectionsCmd::List, &client).await.unwrap();
        assert_eq!(list["assignments"], json!({ C1: "w" }));
    }

    #[tokio::test]
    async fn publishes_a_record_past_the_short_nip44_limit() {
        let (client, relay) = setup().await;
        let assignments: serde_json::Map<String, Value> = (0..1_000)
            .map(|i| (format!("{i:064x}"), json!("w")))
            .collect();
        seed(
            &client,
            &relay,
            &workspaces_doc(&[("w", "W")], Value::Object(assignments)),
        );
        let long = "n".repeat(256);
        run(
            SidebarSectionsCmd::Update {
                section: "w".into(),
                name: Some(long.clone()),
                icon: None,
                clear_icon: false,
            },
            &client,
        )
        .await
        .unwrap();
        let (event, doc) = published(&client, &relay);
        assert!(event.content.len() > 65_535, "{}", event.content.len());
        assert_eq!(doc["sections"][0]["name"], json!(long));
        let list = run(SidebarSectionsCmd::List, &client).await.unwrap();
        assert_eq!(list["assignments"].as_object().unwrap().len(), 1_000);
    }

    #[tokio::test]
    async fn a_dominated_write_is_a_conflict() {
        let (client, relay) = setup().await;
        seed_at(
            &client,
            &relay,
            &workspaces_doc(&[("t", "Theirs")], json!({})),
            now().as_secs() + 3_600,
        );
        relay.lock().unwrap().duplicate = true;
        let err = run(
            SidebarSectionsCmd::Create {
                name: "Late".into(),
                icon: None,
            },
            &client,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CliError::Conflict(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_retry_of_a_stored_write_is_success() {
        let (client, relay) = setup().await;
        relay.lock().unwrap().stored_duplicate = true;
        let out = run(
            SidebarSectionsCmd::Create {
                name: "Once".into(),
                icon: None,
            },
            &client,
        )
        .await
        .unwrap();
        let (event, _) = published(&client, &relay);
        assert_eq!(out["event_id"], json!(event.id.to_hex()));
        assert_eq!(out["message"], json!(""));
        assert_eq!(published_count(&relay), 1);
    }
}
