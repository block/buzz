//! User stage rules and recovery of community progress; no SQL.
use buzz_db::entity_deletion::{EntityRequest, EntityStage};
use buzz_db::user_deletion::UserDeletionInventory as Inventory;
use buzz_db::{DbError, Result};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
pub(super) fn invalid(message: &str) -> DbError {
    DbError::DeletionSafety(message.into())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "stage", rename_all = "snake_case")]
pub(super) enum Decision {
    Stage(&'static str),
    EnterCommunities,
    CommunityComplete,
    RequestComplete,
}

pub(super) struct Rule {
    pub name: &'static str,
    pub community_scope: bool,
    pub allowed: &'static [Decision],
    pub decide: fn(&Value) -> Result<Decision>,
}

pub(super) const INITIAL_STAGE: &str = "gate_user";
const COMMUNITY_INITIAL_STAGE: &str = "purge_content";
const RULES: &[Rule] = &[
    Rule {
        name: "gate_user",
        community_scope: false,
        allowed: &[Decision::Stage("wait_for_draining")],
        decide: |_| Ok(Decision::Stage("wait_for_draining")),
    },
    Rule {
        name: "wait_for_draining",
        community_scope: false,
        allowed: &[Decision::Stage("purge_media")],
        decide: |result| match result["drained"].as_bool() {
            Some(true) => Ok(Decision::Stage("purge_media")),
            _ => Err(invalid("missing successful media drain observation")),
        },
    },
    Rule {
        name: "purge_media",
        community_scope: false,
        allowed: &[Decision::EnterCommunities],
        decide: |_| Ok(Decision::EnterCommunities),
    },
    Rule {
        name: "purge_content",
        community_scope: true,
        allowed: &[
            Decision::Stage("purge_account"),
            Decision::CommunityComplete,
        ],
        decide: after_purge_content,
    },
    Rule {
        name: "purge_account",
        community_scope: true,
        allowed: &[
            Decision::Stage("purge_profile"),
            Decision::CommunityComplete,
        ],
        decide: |_| Ok(Decision::Stage("purge_profile")),
    },
    Rule {
        name: "purge_profile",
        community_scope: true,
        allowed: &[Decision::CommunityComplete],
        decide: |_| Ok(Decision::CommunityComplete),
    },
    Rule {
        name: "delete_owned_community",
        community_scope: true,
        allowed: &[Decision::CommunityComplete],
        decide: |_| Ok(Decision::CommunityComplete),
    },
    // Deployment-wide rows: operator roles, listener registrations, feedback.
    Rule {
        name: "purge_global",
        community_scope: false,
        allowed: &[Decision::Stage("delete_account")],
        decide: |_| Ok(Decision::Stage("delete_account")),
    },
    Rule {
        name: "delete_account",
        community_scope: false,
        allowed: &[Decision::Stage("wait_for_completion")],
        decide: |_| Ok(Decision::Stage("wait_for_completion")),
    },
    Rule {
        name: "wait_for_completion",
        community_scope: false,
        allowed: &[Decision::RequestComplete],
        decide: |_| Ok(Decision::RequestComplete),
    },
    // Older requests retain their original terminal review.
    Rule {
        name: "global_cleanup",
        community_scope: false,
        allowed: &[Decision::RequestComplete],
        decide: |_| Ok(Decision::RequestComplete),
    },
];

fn after_purge_content(result: &Value) -> Result<Decision> {
    if matches!(
        result["content"]["record"].as_str(),
        Some("preview_complete" | "delete_complete")
    ) {
        return Ok(Decision::Stage("purge_account"));
    }
    Err(invalid("missing content cleanup completion record"))
}

pub(super) fn rule(name: &str) -> Result<&'static Rule> {
    RULES
        .iter()
        .find(|rule| rule.name == name)
        .ok_or_else(|| invalid("unknown workflow stage"))
}

pub(super) fn decision(stage: &EntityStage) -> Result<Decision> {
    let rule = rule(&stage.stage)?;
    let result = stage
        .metadata_json
        .get("result")
        .ok_or_else(|| invalid("completed stage has no saved result"))?;
    if stage.stage == INITIAL_STAGE {
        if let Some(receipt) = result.get("identity_receipt") {
            let target = stage.metadata_json["inputs"]["target"]
                .as_str()
                .ok_or_else(|| invalid("missing gate target"))?;
            if !super::gate::confirmed(receipt, stage.request_id, target) {
                return Err(invalid("invalid saved identity revocation receipt"));
            }
        }
    }
    if stage.stage == "delete_account" {
        let target = stage.metadata_json["inputs"]["target"]
            .as_str()
            .ok_or_else(|| invalid("missing finalization target"))?;
        let confirmed = if target.starts_with("read-only:") {
            result["execution_mode"] == "read-only" && result["skipped"] == true
        } else {
            super::delete_account::confirmed(result, stage.request_id, target)
        };
        if !confirmed {
            return Err(invalid("invalid saved finalization result"));
        }
    }
    let next = if rule.community_scope && result["community_state"] == "tombstone" {
        Decision::CommunityComplete
    } else {
        (rule.decide)(result)?
    };
    if !rule.allowed.contains(&next) {
        return Err(invalid("stage selected a disallowed transition"));
    }
    Ok(next)
}

#[derive(Debug, PartialEq)]
pub(super) struct Step {
    pub name: &'static str,
    pub community: Option<Uuid>,
}

pub(super) struct Progress {
    pub current: Option<EntityStage>,
    pub visited_communities: HashSet<Uuid>,
    pub terminal: bool,
    legacy_cleanup: bool,
}

impl Progress {
    /// Replay saved decisions through the persisted predecessor chain. This
    /// validates chronology without relying on timestamps or UUID ordering.
    pub fn rebuild(
        request: &EntityRequest,
        inventory: &Inventory,
        history: &[EntityStage],
    ) -> Result<Self> {
        let mut progress = Self {
            current: None,
            visited_communities: HashSet::new(),
            terminal: false,
            // A rehearsal that skipped the real gate must never gain an account deletion on resume.
            legacy_cleanup: history.iter().any(|row| {
                row.stage == INITIAL_STAGE
                    && row.metadata_json.get("result").is_some_and(|result| {
                        result.get("identity_receipt").is_none()
                            && !super::gate::skips_account(result)
                            && !(request.is_user_preview() && result["skipped"] == true)
                    })
            }),
        };
        let mut successors = HashMap::new();
        for row in history {
            let predecessor: Option<Uuid> = serde_json::from_value(
                row.metadata_json
                    .get("previous_stage_id")
                    .cloned()
                    .ok_or_else(|| invalid("stage has no predecessor metadata"))?,
            )
            .map_err(|_| invalid("invalid predecessor id"))?;
            if successors.insert(predecessor, row).is_some() {
                return Err(invalid(
                    "stage history branches into multiple current positions",
                ));
            }
        }
        let mut previous = None;
        let mut expected = Some(Step {
            name: INITIAL_STAGE,
            community: None,
        });
        let mut visited = HashSet::new();
        while let Some(row) = successors.get(&previous) {
            if !visited.insert(row.id) {
                return Err(invalid("cycle in stage history"));
            }
            let step = expected
                .take()
                .ok_or_else(|| invalid("stage exists after terminal outcome"))?;
            let saved_rule = rule(&row.stage)?;
            if saved_rule.name != step.name
                || row.target_community_id != step.community
                || saved_rule.community_scope != row.target_community_id.is_some()
                || row.metadata_json["inputs"]
                    != inventory.inputs(&request.target, step.community)?
            {
                return Err(invalid(
                    "stage does not match saved workflow position or inputs",
                ));
            }
            previous = Some(row.id);
            if row.is_current {
                if row.metadata_json.get("transition").is_some()
                    || successors.contains_key(&previous)
                {
                    return Err(invalid("current stage already has a committed transition"));
                }
                progress.current = Some((*row).clone());
                break;
            }
            if row.status != "completed"
                && !(row.stage == "delete_owned_community" && row.status == "submitted")
            {
                return Err(invalid("non-current stage is not completed"));
            }
            // Older workers committed gate -> media directly. Replay only an
            // already committed edge; new transitions always enter the drain stage.
            let legacy = Decision::Stage("purge_media");
            let outcome = if row.stage == INITIAL_STAGE
                && row.metadata_json.get("result").is_some()
                && row.metadata_json["transition"] == serde_json::to_value(legacy)?
            {
                legacy
            } else {
                decision(row)?
            };
            if row.metadata_json["transition"] != serde_json::to_value(outcome)? {
                return Err(invalid("saved transition disagrees with handler result"));
            }
            expected = progress.apply(inventory, row, outcome)?;
            progress.terminal = expected.is_none();
        }
        if visited.len() != history.len() {
            return Err(invalid("disconnected stage history"));
        }
        Ok(progress)
    }

    pub fn apply(
        &mut self,
        inventory: &Inventory,
        row: &EntityStage,
        outcome: Decision,
    ) -> Result<Option<Step>> {
        match outcome {
            Decision::Stage(name) => {
                if rule(name)?.community_scope != row.target_community_id.is_some() {
                    return Err(invalid("transition crosses incompatible stage scopes"));
                }
                Ok(Some(Step {
                    name,
                    community: row.target_community_id,
                }))
            }
            Decision::EnterCommunities | Decision::CommunityComplete => {
                if outcome == Decision::CommunityComplete {
                    let id = row
                        .target_community_id
                        .ok_or_else(|| invalid("community outcome on request stage"))?;
                    if !self.visited_communities.insert(id) {
                        return Err(invalid("community visited twice"));
                    }
                }
                match inventory
                    .communities
                    .iter()
                    .find(|(id, _)| !self.visited_communities.contains(id))
                {
                    Some((id, attrs)) => Ok(Some(Step {
                        name: if attrs["relationship"] == "owner" {
                            "delete_owned_community"
                        } else {
                            COMMUNITY_INITIAL_STAGE
                        },
                        community: Some(*id),
                    })),
                    None => Ok(Some(Step {
                        name: if self.legacy_cleanup {
                            "global_cleanup"
                        } else if inventory.global_cleanup {
                            // Only plans approved as workflow version 4 include it.
                            "purge_global"
                        } else {
                            "delete_account"
                        },
                        community: None,
                    })),
                }
            }
            Decision::RequestComplete => {
                if self.visited_communities.len() != inventory.communities.len() {
                    return Err(invalid("request cannot finish with uncovered communities"));
                }
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_cleanup_precedes_account_cleanup() {
        let content = rule(COMMUNITY_INITIAL_STAGE).unwrap();
        for record in ["preview_complete", "delete_complete"] {
            let mut result = serde_json::json!({"content": {"record": record}});
            assert_eq!(
                (content.decide)(&result).unwrap(),
                Decision::Stage("purge_account")
            );
            // Older persisted summaries have the same completion record.
            result["account_erasure_complete"] = false.into();
            assert_eq!(
                (content.decide)(&result).unwrap(),
                Decision::Stage("purge_account")
            );
        }
        for incomplete in [
            serde_json::json!({"account_erasure_complete": false}),
            serde_json::json!({"content": {"record": "delete_start"}}),
        ] {
            assert!((content.decide)(&incomplete).is_err());
        }
    }

    #[test]
    fn global_cleanup_is_request_wide_and_precedes_account_deletion() {
        let global = rule("purge_global").unwrap();
        assert!(!global.community_scope);
        assert_eq!(
            (global.decide)(&serde_json::json!({})).unwrap(),
            Decision::Stage("delete_account")
        );
    }

    #[test]
    fn gating_always_precedes_global_media() {
        assert_eq!(INITIAL_STAGE, "gate_user");
        let gate = rule(INITIAL_STAGE).unwrap();
        assert!(!gate.community_scope);
        assert_eq!(
            (gate.decide)(&serde_json::json!({})).unwrap(),
            Decision::Stage("wait_for_draining")
        );
        let media = rule("purge_media").unwrap();
        assert!(!media.community_scope);
        assert_eq!(
            (media.decide)(&serde_json::json!({})).unwrap(),
            Decision::EnterCommunities
        );
    }
}
