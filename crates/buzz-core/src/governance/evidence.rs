//! Signed evidence subjects. Eligibility and trust are resolved at acceptance.
use super::{document::UniqueJson, singleton, RepoCoordinate, MAX_DOCUMENT_BYTES};
use crate::{git_perms::RefPattern, kind::KIND_GIT_EVIDENCE};
use nostr::{Event, EventBuilder, Kind, Tag};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Immutable signed subject and statement, without cached actor standing.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    /// Community bound by the signature.
    pub community: Uuid,
    /// Exact original repository coordinate.
    pub repo: String,
    /// Full ref name.
    pub git_ref: String,
    /// Candidate commit object ID.
    pub head: String,
    /// Target commit the producer observed.
    pub base: String,
    /// What a check result binds. Stored v1 rows and approvals omit it.
    #[serde(default, skip_serializing_if = "CheckContext::is_commit")]
    pub context: CheckContext,
    /// The merge result under test; present exactly in merge context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
    /// Producer's statement.
    pub body: EvidenceBody,
}

/// Which part of a proposed update a check result binds. A field is part of
/// the binding exactly when the gate judges it.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum CheckContext {
    /// The incoming commit (`head`) only; `ref` and `base` are provenance.
    #[default]
    Commit,
    /// The incoming commit at this exact ref and observed target tip.
    Target,
    /// The exact published merge (`merge`) at this ref and target tip;
    /// `head` is provenance.
    Merge,
}

impl CheckContext {
    /// The default binding, which stored rows leave implicit.
    pub fn is_commit(&self) -> bool {
        *self == Self::Commit
    }

    /// The wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Target => "target",
            Self::Merge => "merge",
        }
    }
}

/// A producer's signed status for one run.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Started, without a result yet.
    Pending,
    /// Finished and passed. Final for the run.
    Passed,
    /// Finished and failed. Final for the run.
    Failed,
}

impl CheckStatus {
    /// The wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

/// Largest signed run: the largest integer every JSON reader holds exactly.
pub const MAX_CHECK_RUN: u64 = (1 << 53) - 1;

/// Statements never carry the producer's own role or trust assertion.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvidenceBody {
    /// Approval or withdrawal for precisely this subject.
    Approval {
        /// False withdraws this producer's approval.
        approved: bool,
    },
    /// A version 1 check result. Read from stored rows only: admission
    /// refuses new ones. Each reads as its own run, ordered by audit sequence.
    Check {
        /// Name matched to the current trusted-producer policy.
        name: String,
        /// False supersedes an earlier passing result from this producer.
        passed: bool,
    },
    /// A version 2 statement about one run of a named check.
    CheckRun {
        /// Name matched to the current trusted-producer policy.
        name: String,
        /// The producer's run sequence; a higher run supersedes a lower one.
        run: u64,
        /// The run's status. A terminal status is final.
        status: CheckStatus,
    },
}

impl EvidenceBody {
    /// The check a result names, if it is one.
    pub fn check_name(&self) -> Option<&str> {
        match self {
            Self::Approval { .. } => None,
            Self::Check { name, .. } | Self::CheckRun { name, .. } => Some(name),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Content {
    version: u32,
    body: EvidenceBody,
}

impl Evidence {
    /// Validate a subject independently of authorization.
    pub fn validate(&self) -> Result<(), String> {
        self.repo.parse::<RepoCoordinate>()?;
        if self.git_ref.contains('*') {
            return Err("evidence requires an exact ref".into());
        }
        RefPattern::parse(&self.git_ref).map_err(|e| e.to_string())?;
        let oid = |s: &str| {
            matches!(s.len(), 40 | 64)
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        if !oid(&self.head) || !oid(&self.base) || self.head.len() != self.base.len() {
            return Err("invalid evidence commit subject".into());
        }
        match (&self.context, &self.merge) {
            (CheckContext::Merge, Some(m)) if oid(m) && m.len() == self.head.len() => {}
            (CheckContext::Commit | CheckContext::Target, None) => {}
            _ => return Err("invalid evidence context".into()),
        }
        match &self.body {
            EvidenceBody::CheckRun { run, .. } if !(1..=MAX_CHECK_RUN).contains(run) => {
                return Err("invalid check run".into())
            }
            // A check judges a commit or merge that exists. Only base may be
            // all zeros, for a ref the update creates.
            EvidenceBody::CheckRun { .. }
                if [Some(&self.head), self.merge.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|o| o.bytes().all(|b| b == b'0')) =>
            {
                return Err("invalid evidence commit subject".into())
            }
            EvidenceBody::CheckRun { .. } => {}
            _ if !self.context.is_commit() => return Err("invalid evidence context".into()),
            _ => {}
        }
        if let Some(name) = self.body.check_name() {
            if name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
            {
                return Err("invalid check name".into());
            }
        }
        Ok(())
    }

    /// Verify the producer signature and exact, unambiguous subject binding.
    pub fn parse(event: &Event) -> Result<Self, String> {
        if event.kind.as_u16() as u32 != KIND_GIT_EVIDENCE {
            return Err("wrong evidence kind".into());
        }
        event.verify().map_err(|_| "invalid evidence signature")?;
        if event.content.len() > MAX_DOCUMENT_BYTES {
            return Err("evidence too large".into());
        }
        let mut decoder = serde_json::Deserializer::from_str(&event.content);
        UniqueJson::deserialize(&mut decoder).map_err(|e| e.to_string())?;
        decoder.end().map_err(|e| e.to_string())?;
        let content: Content = serde_json::from_str(&event.content).map_err(|e| e.to_string())?;
        // Version 1 carries approvals; version 2 carries check runs. A new
        // version 1 check result is refused: it has no run to order it by.
        let v2 = match (content.version, &content.body) {
            (1, EvidenceBody::Approval { .. }) => false,
            (2, EvidenceBody::CheckRun { .. }) => true,
            _ => return Err("unsupported evidence version".into()),
        };
        for tag in event.tags.iter() {
            match tag.as_slice().first().map(String::as_str) {
                Some("community" | "a" | "ref" | "head" | "base" | "auth") => {}
                Some("context" | "merge") if v2 => {}
                _ => return Err("unsupported evidence tag".into()),
            }
        }
        let (context, merge) = if v2 {
            let context = match singleton(event, "context")? {
                "commit" => CheckContext::Commit,
                "target" => CheckContext::Target,
                "merge" => CheckContext::Merge,
                _ => return Err("invalid evidence context".into()),
            };
            let merge = event
                .tags
                .iter()
                .any(|t| t.as_slice().first().is_some_and(|v| v == "merge"))
                .then(|| singleton(event, "merge").map(String::from))
                .transpose()?;
            (context, merge)
        } else {
            (CheckContext::Commit, None)
        };
        let result = Self {
            community: singleton(event, "community")?
                .parse()
                .map_err(|_| "invalid community")?,
            repo: singleton(event, "a")?.into(),
            git_ref: singleton(event, "ref")?.into(),
            head: singleton(event, "head")?.into(),
            base: singleton(event, "base")?.into(),
            context,
            merge,
            body: content.body,
        };
        result.validate()?;
        Ok(result)
    }

    /// Construct the event for signing by the actual producer.
    pub fn builder(&self) -> Result<EventBuilder, String> {
        self.validate()?;
        let version = match self.body {
            EvidenceBody::Approval { .. } => 1,
            EvidenceBody::CheckRun { .. } => 2,
            EvidenceBody::Check { .. } => return Err("unsupported evidence version".into()),
        };
        let mut tags = vec![
            ("community", self.community.to_string()),
            ("a", self.repo.clone()),
            ("ref", self.git_ref.clone()),
            ("head", self.head.clone()),
            ("base", self.base.clone()),
        ];
        if version == 2 {
            tags.push(("context", self.context.as_str().into()));
        }
        if let Some(merge) = &self.merge {
            tags.push(("merge", merge.clone()));
        }
        let tags = tags
            .into_iter()
            .map(|(k, v)| Tag::parse([k.to_string(), v]).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let content = serde_json::to_string(&Content {
            version,
            body: self.body.clone(),
        })
        .map_err(|e| e.to_string())?;
        Ok(EventBuilder::new(Kind::Custom(KIND_GIT_EVIDENCE as u16), content).tags(tags))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    fn subject() -> Evidence {
        Evidence {
            community: Uuid::new_v4(),
            repo: format!("30617:{}:repo", Keys::generate().public_key().to_hex()),
            git_ref: "refs/heads/main".into(),
            head: "a".repeat(40),
            base: "b".repeat(40),
            context: CheckContext::Commit,
            merge: None,
            body: EvidenceBody::Approval { approved: true },
        }
    }

    fn run(context: CheckContext, run: u64, status: CheckStatus) -> Evidence {
        Evidence {
            context,
            merge: (context == CheckContext::Merge).then(|| "c".repeat(40)),
            body: EvidenceBody::CheckRun {
                name: "ci/test".into(),
                run,
                status,
            },
            ..subject()
        }
    }

    #[test]
    fn evidence_signed_subject_is_complete_and_unambiguous() {
        let keys = Keys::generate();
        let subject = subject();
        let event = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
        assert_eq!(Evidence::parse(&event).unwrap(), subject);
        for name in ["community", "a", "ref", "head", "base"] {
            let original: Vec<Tag> = event.tags.iter().cloned().collect();
            let missing = original
                .iter()
                .filter(|t| t.as_slice()[0] != name)
                .cloned()
                .collect::<Vec<_>>();
            let mut duplicate = original.clone();
            duplicate.push(
                original
                    .iter()
                    .find(|t| t.as_slice()[0] == name)
                    .unwrap()
                    .clone(),
            );
            for tags in [missing, duplicate] {
                let changed = EventBuilder::new(event.kind, event.content.clone())
                    .tags(tags)
                    .sign_with_keys(&keys)
                    .unwrap();
                assert!(Evidence::parse(&changed).is_err(), "{name}");
            }
        }
        let mut tampered = event;
        tampered.content = tampered.content.replace("true", "false");
        assert!(Evidence::parse(&tampered).is_err());
    }

    #[test]
    fn evidence_rejects_ambiguous_json_and_wildcard_subjects() {
        let keys = Keys::generate();
        let mut subject = subject();
        let event = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
        for content in [
            r#"{"version":1,"version":1,"body":{"type":"approval","approved":true}}"#,
            r#"{"version":2,"body":{"type":"approval","approved":true}}"#,
            r#"{"version":1,"body":{"type":"approval","approved":true,"standing":"admin"}}"#,
            r#"{"version":1,"body":{"type":"approval","approved":true,"approved":false}}"#,
        ] {
            let changed = EventBuilder::new(event.kind, content)
                .tags(event.tags.iter().cloned())
                .sign_with_keys(&keys)
                .unwrap();
            assert!(Evidence::parse(&changed).is_err());
        }
        subject.git_ref = "refs/heads/*".into();
        assert!(subject.builder().is_err());
    }

    #[test]
    fn evidence_preserves_withdrawals_and_check_runs() {
        let keys = Keys::generate();
        let withdrawal = Evidence {
            body: EvidenceBody::Approval { approved: false },
            ..subject()
        };
        let mut subjects = vec![withdrawal];
        for context in [
            CheckContext::Commit,
            CheckContext::Target,
            CheckContext::Merge,
        ] {
            for status in [
                CheckStatus::Pending,
                CheckStatus::Passed,
                CheckStatus::Failed,
            ] {
                // The SQL compares wire names, so they track serde.
                assert_eq!(serde_json::json!(status), status.as_str());
                assert_eq!(serde_json::json!(context), context.as_str());
                subjects.push(run(context, 1, status));
            }
        }
        subjects.push(run(CheckContext::Merge, MAX_CHECK_RUN, CheckStatus::Passed));
        for subject in subjects {
            let event = subject.builder().unwrap().sign_with_keys(&keys).unwrap();
            assert_eq!(Evidence::parse(&event).unwrap(), subject);
        }
    }

    #[test]
    fn check_runs_bind_exactly_one_context() {
        let keys = Keys::generate();
        // A new version 1 check result has no run, so it is refused.
        let legacy = Evidence {
            body: EvidenceBody::Check {
                name: "ci/test".into(),
                passed: true,
            },
            ..subject()
        };
        assert!(legacy.builder().is_err());
        let approval = subject().builder().unwrap().sign_with_keys(&keys).unwrap();
        let signed = |content: &str, extra: &[[&str; 2]]| {
            let tags = approval.tags.iter().cloned().chain(
                extra
                    .iter()
                    .map(|[k, v]| Tag::parse([k.to_string(), v.to_string()]).unwrap()),
            );
            EventBuilder::new(approval.kind, content)
                .tags(tags)
                .sign_with_keys(&keys)
                .unwrap()
        };
        let body = r#""body":{"type":"check_run","name":"ci/test","run":1,"status":"passed"}"#;
        let v2 = format!("{{\"version\":2,{body}}}");
        let merge = "c".repeat(40);
        assert!(Evidence::parse(&signed(&v2, &[["context", "target"]])).is_ok());
        for (content, extra) in [
            (
                r#"{"version":1,"body":{"type":"check","name":"ci/test","passed":true}}"#
                    .to_string(),
                vec![],
            ),
            (
                v2.replace("\"version\":2", "\"version\":1"),
                vec![["context", "commit"]],
            ),
            (v2.clone(), vec![]),
            (v2.clone(), vec![["context", "branch"]]),
            (
                v2.clone(),
                vec![["context", "commit"], ["context", "commit"]],
            ),
            (v2.clone(), vec![["context", "merge"]]),
            (
                v2.clone(),
                vec![["context", "target"], ["merge", merge.as_str()]],
            ),
            (
                v2.clone(),
                vec![["context", "merge"], ["merge", &merge[..39]]],
            ),
            (
                v2.clone(),
                vec![
                    ["context", "merge"],
                    ["merge", merge.as_str()],
                    ["merge", merge.as_str()],
                ],
            ),
            (
                v2.replace("\"run\":1", "\"run\":0"),
                vec![["context", "commit"]],
            ),
            (
                v2.replace("\"run\":1", "\"run\":9007199254740992"),
                vec![["context", "commit"]],
            ),
            (v2.replace("passed", "skipped"), vec![["context", "commit"]]),
            (
                r#"{"version":2,"body":{"type":"approval","approved":true}}"#.to_string(),
                vec![["context", "commit"]],
            ),
        ] {
            let extra: Vec<[&str; 2]> = extra;
            assert!(
                Evidence::parse(&signed(&content, &extra)).is_err(),
                "{content} {extra:?}"
            );
        }
        // An approval never carries a check binding.
        let tagged = signed(
            r#"{"version":1,"body":{"type":"approval","approved":true}}"#,
            &[["context", "commit"]],
        );
        assert!(Evidence::parse(&tagged).is_err());
    }

    #[test]
    fn check_runs_judge_an_existing_object() {
        let zero = "0".repeat(40);
        let created = Evidence {
            base: zero.clone(),
            ..run(CheckContext::Target, 1, CheckStatus::Passed)
        };
        assert!(created.builder().is_ok(), "a created ref has a zero base");
        for (head, merge) in [(&zero, None), (&"a".repeat(40), Some(&zero))] {
            let context = merge.map_or(CheckContext::Commit, |_| CheckContext::Merge);
            let bad = Evidence {
                head: head.clone(),
                merge: merge.cloned(),
                ..run(context, 1, CheckStatus::Passed)
            };
            assert!(bad.builder().is_err(), "{head} {merge:?}");
        }
    }

    #[test]
    fn stored_version_1_rows_decode_verbatim() {
        // `detail.evidence` exactly as the base relay stored it.
        let community = Uuid::new_v4();
        let repo = format!("30617:{}:repo", "e".repeat(64));
        let stored = serde_json::json!({
            "community": community, "repo": repo, "git_ref": "refs/heads/main",
            "head": "a".repeat(40), "base": "b".repeat(40),
            "body": {"type": "check", "name": "ci/test", "passed": false},
        });
        let evidence: Evidence = serde_json::from_value(stored.clone()).unwrap();
        evidence.validate().unwrap();
        assert_eq!(evidence.context, CheckContext::Commit);
        assert_eq!(evidence.merge, None);
        assert!(matches!(
            evidence.body,
            EvidenceBody::Check { passed: false, .. }
        ));
        // A re-serialized version 1 row is byte-for-byte what was stored.
        assert_eq!(serde_json::to_value(&evidence).unwrap(), stored);
        let approval = Evidence {
            community,
            repo,
            ..subject()
        };
        let json = serde_json::to_value(&approval).unwrap();
        assert!(json.get("context").is_none() && json.get("merge").is_none());
    }
}
