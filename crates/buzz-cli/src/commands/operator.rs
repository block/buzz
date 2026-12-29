//! `buzz operator`: relay operator policy reads and the direct data
//! backfill controls.
//!
//! Every call is one NIP-98 signed request with no automatic retry.
//!
//! The base comes from `--origin` and `--api`:
//! - `--api operator` (default): `origin` is the relay's
//!   `RELAY_OPERATOR_API_ORIGIN`. Policy reads need this API.
//! - `--api admin`: `origin` is the relay's `BUZZ_ADMIN_HOST`. Backfill
//!   controls need this API.
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use url::Url;
use uuid::Uuid;

use crate::{credentials::Credentials, error::CliError};

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Relay operator policy reads and data backfill controls.
#[derive(Debug, Args)]
pub struct OperatorCmd {
    /// Base origin without a path: the relay's RELAY_OPERATOR_API_ORIGIN for
    /// `--api operator`, or its BUZZ_ADMIN_HOST (with scheme) for `--api admin`.
    #[arg(long, env = "BUZZ_OPERATOR_ORIGIN")]
    origin: String,
    /// Which API to call: the operator origin or the admin host.
    #[arg(long, value_enum, default_value = "operator")]
    api: Api,
    #[command(subcommand)]
    command: OperatorSub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Api {
    Operator,
    Admin,
}

#[derive(Debug, Subcommand)]
enum OperatorSub {
    /// Inspect and control data backfills (admin API only).
    #[command(subcommand)]
    Backfill(BackfillSub),
    /// Read NIP-FI policy state (operator API only).
    #[command(subcommand)]
    NipFiPolicy(NipFiPolicySub),
    /// Read a community's membership policy (operator API only).
    #[command(subcommand)]
    MembershipPolicy(MembershipPolicySub),
}

#[derive(Debug, Subcommand)]
enum NipFiPolicySub {
    /// Print one policy operation's receipt (exit 0 applied, 10 pending,
    /// 11 superseded, 12 unavailable), or a community's current policy.
    Status {
        /// The policy operation to read.
        #[arg(long, conflicts_with_all = ["community_id", "host"], required_unless_present = "community_id")]
        operation_id: Option<Uuid>,
        /// The community whose current policy to read; needs --host.
        #[arg(long, requires = "host")]
        community_id: Option<Uuid>,
        /// The community's canonical host, without a port.
        #[arg(long, requires = "community_id")]
        host: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum MembershipPolicySub {
    /// Print a community's stored and effective membership requirement.
    Status {
        #[arg(long)]
        community_id: Uuid,
        #[arg(long)]
        host: String,
    },
}

#[derive(Debug, Subcommand)]
enum BackfillSub {
    /// Print every backfill.
    List,
    /// Print one backfill.
    Show { id: String },
    /// Stop execution, keeping progress.
    Pause(Control),
    /// Continue a paused backfill.
    Resume(Control),
    /// Leave `blocked` or `failed` with fresh attempt accounting.
    Retry(Control),
    /// Run read-only validation and record its outcome.
    Validate(Control),
}

#[derive(Debug, Args)]
struct Control {
    /// Stable backfill ID.
    id: String,
    /// Request ID. Reuse the printed one to recover a lost response; a new
    /// one is generated when omitted.
    #[arg(long)]
    request_id: Option<Uuid>,
}

pub async fn dispatch(cmd: OperatorCmd, credentials: &Credentials) -> Result<(), CliError> {
    let api = Origin::new(&cmd.origin, cmd.api)?;
    match cmd.command {
        OperatorSub::Backfill(sub) => {
            ensure(api.api == Api::Admin, "backfill controls need --api admin")?;
            backfill(&api, credentials, sub).await
        }
        OperatorSub::NipFiPolicy(NipFiPolicySub::Status {
            operation_id,
            community_id,
            host,
        }) => {
            ensure(api.api == Api::Operator, "policy reads need --api operator")?;
            let target = match (operation_id, community_id, host) {
                (Some(id), None, None) => PolicyTarget::Operation(id),
                (None, Some(id), Some(host)) => PolicyTarget::Community(id, host),
                _ => {
                    return Err(CliError::Usage(
                        "status needs --operation-id, or --community-id and --host".into(),
                    ))
                }
            };
            let url = api.nip_fi_status(&target)?;
            let value = api.read(credentials, &url).await?;
            let code = nip_fi_status_code(&value, &target, &credentials.public_key().to_hex())?;
            print(value)?;
            exit_with(code)
        }
        OperatorSub::MembershipPolicy(MembershipPolicySub::Status { community_id, host }) => {
            ensure(api.api == Api::Operator, "policy reads need --api operator")?;
            let url = api.membership_status(community_id, &host)?;
            let value = api.read(credentials, &url).await?;
            ensure_membership_status(&value, community_id, &host)?;
            print(value)
        }
    }
}

/// What a NIP-FI status read addresses.
enum PolicyTarget {
    Operation(Uuid),
    Community(Uuid, String),
}

/// The exit code for a NIP-FI status answer, after checking it answers the
/// request: an operation receipt maps its state to 0 (applied), 10 (pending),
/// 11 (superseded) or 12 (unavailable); a current-policy read is 0.
fn nip_fi_status_code(
    value: &Value,
    target: &PolicyTarget,
    operator: &str,
) -> Result<i32, CliError> {
    let invalid = |what: &str| CliError::Protocol(format!("unconfirmed: invalid {what}"));
    match target {
        PolicyTarget::Operation(id) => {
            let receipt = &value["receipt"];
            if receipt["operation_id"].as_str() != Some(id.to_string().as_str())
                || receipt["operator_pubkey"].as_str() != Some(operator)
                || !receipt["policy_generation"].as_i64().is_some_and(|g| g > 0)
                || !receipt["requires_nip_fi"].is_boolean()
            {
                return Err(invalid("policy receipt"));
            }
            match (
                receipt["state"].as_str(),
                receipt["requires_nip_fi"].as_bool(),
            ) {
                (Some("applied"), Some(false)) => Ok(0),
                (Some("pending"), Some(true)) => Ok(10),
                (Some("superseded"), _) => Ok(11),
                (Some("unavailable"), _) => Ok(12),
                _ => Err(invalid("policy state")),
            }
        }
        PolicyTarget::Community(id, host) => {
            if value["community_id"].as_str() != Some(id.to_string().as_str())
                || value["expected_host"].as_str() != Some(host.as_str())
                || !value["expected_policy_generation"]
                    .as_i64()
                    .is_some_and(|g| g >= 0)
                || !value["expected_requires_nip_fi"].is_boolean()
            {
                return Err(invalid("current policy"));
            }
            Ok(0)
        }
    }
}

fn ensure_membership_status(value: &Value, id: Uuid, host: &str) -> Result<(), CliError> {
    if value["community_id"].as_str() == Some(id.to_string().as_str())
        && value["expected_host"].as_str() == Some(host)
        && value["require_relay_membership"].is_boolean()
        && value["effective_require_relay_membership"].is_boolean()
    {
        Ok(())
    } else {
        Err(CliError::Protocol(
            "unconfirmed: invalid membership policy response".into(),
        ))
    }
}

/// End the process with a policy state code; 0 returns normally.
fn exit_with(code: i32) -> Result<(), CliError> {
    if code != 0 {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
    Ok(())
}

async fn backfill(
    api: &Origin,
    credentials: &Credentials,
    sub: BackfillSub,
) -> Result<(), CliError> {
    let (id, action, control) = match &sub {
        BackfillSub::List => (None, None, None),
        BackfillSub::Show { id } => (Some(id), None, None),
        BackfillSub::Pause(c) => (Some(&c.id), Some("pause"), Some(c)),
        BackfillSub::Resume(c) => (Some(&c.id), Some("resume"), Some(c)),
        BackfillSub::Retry(c) => (Some(&c.id), Some("retry"), Some(c)),
        BackfillSub::Validate(c) => (Some(&c.id), Some("validate"), Some(c)),
    };
    let url = api.backfill(id.map(String::as_str), action)?;
    let request_id = control.map(|c| c.request_id.unwrap_or_else(Uuid::new_v4));
    let body = match request_id {
        Some(request_id) => {
            ensure(!request_id.is_nil(), "--request-id must not be nil")?;
            eprintln!("request_id: {request_id}");
            Some(json!({ "requestId": request_id }))
        }
        None => None,
    };
    let (status, value) = signed_exchange(credentials, &url, body)
        .await
        .map_err(|e| {
            unconfirmed(
                e,
                &match request_id {
                    Some(id) => format!("--request-id {id}"),
                    None => "read (reads are safe to retry)".into(),
                },
            )
        })?;
    let value = value.ok_or_else(|| {
        CliError::Protocol(format!("invalid JSON response (HTTP {})", status.as_u16()))
    })?;
    let (shown, concluded) = backfill_report(status, value, request_id);
    if let Some(value) = shown {
        print(value)?;
    }
    concluded
}

/// What a backfill answer prints and how the command ends. A control answer
/// whose request ID matches carries the backfill's current state, so it prints
/// on every outcome, conflicts and failed validations included.
fn backfill_report(
    status: StatusCode,
    value: Value,
    request_id: Option<Uuid>,
) -> (Option<Value>, Result<(), CliError>) {
    let concluded = conclude_backfill(status, &value, request_id);
    let shown = match &concluded {
        Ok(()) => true,
        Err(CliError::DeliveryUnknown(_)) => false,
        Err(_) => request_id.is_some(),
    };
    (shown.then_some(value), concluded)
}

/// Accept a backfill answer, or report why it is not a clean one.
fn conclude_backfill(
    status: StatusCode,
    value: &Value,
    request_id: Option<Uuid>,
) -> Result<(), CliError> {
    let code = value["error"]["code"].as_str();
    if let Some(request_id) = request_id {
        let typed = value["requestId"].as_str() == Some(request_id.to_string().as_str())
            && value["outcome"].is_string();
        if !typed {
            return Err(CliError::DeliveryUnknown(format!(
                "HTTP {} ({}); retry with --request-id {request_id}",
                status.as_u16(),
                known_backfill_code(code)
            )));
        }
        return match value["outcome"].as_str() {
            Some("applied" | "unchanged" | "success") => Ok(()),
            Some("reused") => Err(CliError::Conflict(format!(
                "request_id {request_id} belongs to another actor, action or backfill; use a new --request-id"
            ))),
            // The diagnostic is JSON-quoted, so relay text cannot drive the
            // terminal.
            Some(outcome) => Err(CliError::Conflict(match value["detail"].as_str() {
                Some(detail) => format!("outcome: {outcome}: {}", Value::from(detail)),
                None => format!("outcome: {outcome}"),
            })),
            None => unreachable!("typed above"),
        };
    }
    match (status.is_success(), code) {
        (true, None) => Ok(()),
        (_, Some("backfill_not_found")) => Err(CliError::NotFound("backfill_not_found".into())),
        _ => Err(CliError::Relay {
            status: status.as_u16(),
            body: known_backfill_code(code).into(),
        }),
    }
}

/// A machine-readable backfill error code, without echoing other text.
fn known_backfill_code(code: Option<&str>) -> &'static str {
    match code {
        Some("invalid_request") => "invalid_request",
        Some("backfill_not_found") => "backfill_not_found",
        Some("backfill_conflict") => "backfill_conflict",
        Some("request_id_reused") => "request_id_reused",
        Some("backfills_unavailable") => "backfills_unavailable",
        Some("unauthorized") => "unauthorized",
        Some("forbidden") => "forbidden",
        Some(_) => "unrecognized error code",
        None => "no error code",
    }
}

/// A validated base origin and the mount to call on it.
struct Origin {
    base: Url,
    api: Api,
}

impl Origin {
    fn new(origin: &str, api: Api) -> Result<Self, CliError> {
        let base =
            Url::parse(origin).map_err(|e| CliError::Usage(format!("invalid --origin: {e}")))?;
        ensure(
            matches!(base.scheme(), "http" | "https")
                && base.host_str().is_some()
                && base.username().is_empty()
                && base.password().is_none()
                && base.path() == "/"
                && base.query().is_none()
                && base.fragment().is_none(),
            "--origin must be an HTTP(S) origin without credentials, path, query or fragment",
        )?;
        Ok(Self { base, api })
    }

    fn backfill(&self, id: Option<&str>, action: Option<&str>) -> Result<Url, CliError> {
        if let Some(id) = id {
            backfill_id_ok(id)?;
        }
        self.join(
            ["api", "admin", "v1", "backfills"]
                .into_iter()
                .chain(id)
                .chain(action),
        )
    }

    /// `/operator/communities/nip-fi-policy` with the status query.
    fn nip_fi_status(&self, target: &PolicyTarget) -> Result<Url, CliError> {
        let mut url = self.join(["operator", "communities", "nip-fi-policy"])?;
        match target {
            PolicyTarget::Operation(id) => {
                ensure(!id.is_nil(), "--operation-id must not be nil")?;
                url.query_pairs_mut()
                    .append_pair("operation_id", &id.to_string());
            }
            PolicyTarget::Community(id, host) => {
                ensure(!id.is_nil(), "--community-id must not be nil")?;
                canonical_host(host)?;
                ensure(!host.contains(':'), "--host must not have a port")?;
                url.query_pairs_mut()
                    .append_pair("community_id", &id.to_string())
                    .append_pair("expected_host", host);
            }
        }
        Ok(url)
    }

    /// `/operator/communities/membership-policy` with the status query.
    fn membership_status(&self, id: Uuid, host: &str) -> Result<Url, CliError> {
        ensure(!id.is_nil(), "--community-id must not be nil")?;
        canonical_host(host)?;
        let mut url = self.join(["operator", "communities", "membership-policy"])?;
        url.query_pairs_mut()
            .append_pair("community_id", &id.to_string())
            .append_pair("expected_host", host);
        Ok(url)
    }

    fn join<'a>(&self, segments: impl IntoIterator<Item = &'a str>) -> Result<Url, CliError> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| CliError::Usage("invalid --origin".into()))?
            .clear()
            .extend(segments);
        Ok(url)
    }

    /// One signed read: the parsed answer, or an error naming the relay's code.
    async fn read(&self, credentials: &Credentials, url: &Url) -> Result<Value, CliError> {
        let (status, value) = signed_exchange(credentials, url, None).await?;
        if status.is_success() {
            return value.ok_or_else(|| {
                CliError::Protocol(format!("invalid JSON response (HTTP {})", status.as_u16()))
            });
        }
        Err(command_error(status, value.as_ref()))
    }
}

/// Map an operator API error answer, flat `{"error":"<message>","code"}`, to a
/// CLI error with its code and message.
fn command_error(status: StatusCode, value: Option<&Value>) -> CliError {
    let detail = match value {
        Some(value) => {
            let code = value["code"].as_str().unwrap_or("no error code");
            match value["error"].as_str() {
                Some(message) => format!("{code}: {message}"),
                None => code.to_owned(),
            }
        }
        None => "non-JSON error response".into(),
    };
    match status {
        StatusCode::NOT_FOUND => CliError::NotFound(detail),
        StatusCode::CONFLICT => CliError::Conflict(detail),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => CliError::Auth(detail),
        _ => CliError::Relay {
            status: status.as_u16(),
            body: detail,
        },
    }
}

/// A transport failure after a mutation may have reached the relay.
fn unconfirmed(error: CliError, retry: &str) -> CliError {
    match error {
        CliError::Network(e) => {
            CliError::DeliveryUnknown(format!("{e}; retry with the same {retry}"))
        }
        other => other,
    }
}

/// Send one NIP-98 signed request (POST with a JSON body, else GET), with no
/// retry, and return its status and its body parsed as JSON when it is JSON.
async fn signed_exchange(
    credentials: &Credentials,
    url: &Url,
    body: Option<Value>,
) -> Result<(StatusCode, Option<Value>), CliError> {
    let body = body
        .map(|b| serde_json::to_vec(&b))
        .transpose()
        .map_err(|e| CliError::Other(format!("body serialization failed: {e}")))?;
    let (method, auth) = authorization(credentials, url, body.as_deref()).await?;
    let client = buzz_core::http::client_builder()
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut call = client
        .request(method, url.clone())
        .header("Authorization", auth);
    if let Some(body) = body {
        call = call.header("Content-Type", "application/json").body(body);
    }
    let mut response = call.send().await?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(CliError::Protocol("response exceeds size limit".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, serde_json::from_slice(&bytes).ok()))
}

/// The method and `Authorization` header value for one request.
async fn authorization(
    credentials: &Credentials,
    url: &Url,
    body: Option<&[u8]>,
) -> Result<(Method, String), CliError> {
    let method = if body.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let token = credentials
        .nip98(method.as_str(), url.as_str(), body)
        .await?;
    Ok((method, format!("Nostr {token}")))
}

fn print(value: Value) -> Result<(), CliError> {
    println!(
        "{}",
        serde_json::to_string_pretty(&value).map_err(|e| CliError::Other(e.to_string()))?
    );
    Ok(())
}

fn ensure(condition: bool, message: &str) -> Result<(), CliError> {
    if condition {
        Ok(())
    } else {
        Err(CliError::Usage(message.into()))
    }
}

/// A backfill ID is one lowercase path segment that cannot be a dot segment.
fn backfill_id_ok(id: &str) -> Result<(), CliError> {
    ensure(
        !id.is_empty()
            && id != "."
            && id != ".."
            && id
                .bytes()
                .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-')),
        "invalid backfill id",
    )
}

/// A canonical lowercase host authority: optional non-default port, no
/// trailing dot, as the relay stores it.
fn canonical_host(host: &str) -> Result<(), CliError> {
    let bare =
        !host.contains(['/', '?', '#', '@']) && buzz_core::tenant::normalize_host(host) == host;
    let parsed = bare
        .then(|| Url::parse(&format!("http://{host}/")).ok())
        .flatten();
    let canonical = parsed.and_then(|url| {
        let host_str = url.host_str()?.to_owned();
        Some(match url.port() {
            Some(port) => format!("{host_str}:{port}"),
            None => host_str,
        })
    });
    ensure(
        canonical.as_deref() == Some(host),
        "host must be a canonical lowercase authority",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use clap::Parser;
    use nostr::Keys;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        cmd: OperatorCmd,
    }

    #[test]
    fn origins_must_be_bare_http_origins() {
        for origin in [
            "https://user:password@example.org",
            "https://example.org/wrong",
            "https://example.org/?q=x",
            "https://example.org/#fragment",
            "file:///tmp/key",
        ] {
            assert!(
                Origin::new(origin, Api::Operator).is_err(),
                "accepted {origin}"
            );
        }
    }

    #[test]
    fn policy_status_reads_build_their_operator_queries() {
        let origin = Origin::new("https://ops.example", Api::Operator).unwrap();
        let id = Uuid::new_v4();
        assert_eq!(
            origin
                .nip_fi_status(&PolicyTarget::Operation(id))
                .unwrap()
                .as_str(),
            format!("https://ops.example/operator/communities/nip-fi-policy?operation_id={id}")
        );
        assert_eq!(
            origin
                .nip_fi_status(&PolicyTarget::Community(id, "team.example.org".into()))
                .unwrap()
                .as_str(),
            format!("https://ops.example/operator/communities/nip-fi-policy?community_id={id}&expected_host=team.example.org")
        );
        assert_eq!(
            origin.membership_status(id, "team.example.org").unwrap().as_str(),
            format!("https://ops.example/operator/communities/membership-policy?community_id={id}&expected_host=team.example.org")
        );
        for host in ["TEAM.example.org", "team.example.org:8443", "a/b"] {
            assert!(
                origin
                    .nip_fi_status(&PolicyTarget::Community(id, host.into()))
                    .is_err(),
                "{host}"
            );
        }
        assert!(origin
            .nip_fi_status(&PolicyTarget::Operation(Uuid::nil()))
            .is_err());
        assert!(origin
            .membership_status(Uuid::nil(), "team.example.org")
            .is_err());
        assert!(origin.membership_status(id, "Team.example.org").is_err());
    }

    #[test]
    fn policy_status_flags_need_one_target() {
        let id = Uuid::new_v4().to_string();
        let base = [
            "buzz",
            "--origin",
            "https://ops.example",
            "nip-fi-policy",
            "status",
        ];
        let parse = |extra: &[&str]| TestCli::try_parse_from(base.iter().chain(extra)).is_ok();
        assert!(parse(&["--operation-id", &id]));
        assert!(parse(&[
            "--community-id",
            &id,
            "--host",
            "team.example.org"
        ]));
        assert!(!parse(&[]));
        assert!(!parse(&["--community-id", &id]));
        assert!(!parse(&[
            "--operation-id",
            &id,
            "--community-id",
            &id,
            "--host",
            "h.org"
        ]));
    }

    #[test]
    fn nip_fi_receipt_states_map_to_exit_codes() {
        let id = Uuid::new_v4();
        let me = "a".repeat(64);
        let receipt = |state: &str, requires: bool| {
            json!({ "receipt": {
                "operation_id": id, "operator_pubkey": me, "policy_generation": 1,
                "requires_nip_fi": requires, "state": state,
            }})
        };
        let target = PolicyTarget::Operation(id);
        for (state, requires, code) in [
            ("applied", false, 0),
            ("pending", true, 10),
            ("superseded", true, 11),
            ("unavailable", false, 12),
        ] {
            assert_eq!(
                nip_fi_status_code(&receipt(state, requires), &target, &me).unwrap(),
                code
            );
        }
        for bad in [
            receipt("applied", true),
            receipt("pending", false),
            receipt("odd", true),
        ] {
            assert!(nip_fi_status_code(&bad, &target, &me).is_err());
        }
        assert!(nip_fi_status_code(&receipt("applied", false), &target, &"b".repeat(64)).is_err());
        assert!(nip_fi_status_code(
            &receipt("applied", false),
            &PolicyTarget::Operation(Uuid::new_v4()),
            &me
        )
        .is_err());

        let community = PolicyTarget::Community(id, "team.example.org".into());
        let current = json!({
            "community_id": id, "expected_host": "team.example.org",
            "expected_policy_generation": 0, "expected_requires_nip_fi": false,
        });
        assert_eq!(nip_fi_status_code(&current, &community, &me).unwrap(), 0);
        let mut other = current.clone();
        other["expected_host"] = "other.example.org".into();
        assert!(nip_fi_status_code(&other, &community, &me).is_err());
    }

    #[test]
    fn membership_status_must_answer_the_request() {
        let id = Uuid::new_v4();
        let value = json!({
            "community_id": id, "expected_host": "team.example.org",
            "require_relay_membership": true, "effective_require_relay_membership": true,
        });
        assert!(ensure_membership_status(&value, id, "team.example.org").is_ok());
        assert!(ensure_membership_status(&value, Uuid::new_v4(), "team.example.org").is_err());
        assert!(ensure_membership_status(&json!({}), id, "team.example.org").is_err());
    }

    #[test]
    fn each_backfill_command_names_its_admin_route() {
        let origin = Origin::new("https://admin.example", Api::Admin).unwrap();
        for (id, action, url) in [
            (None, None, "https://admin.example/api/admin/v1/backfills"),
            (
                Some("example.backfill"),
                None,
                "https://admin.example/api/admin/v1/backfills/example.backfill",
            ),
            (
                Some("example.backfill"),
                Some("pause"),
                "https://admin.example/api/admin/v1/backfills/example.backfill/pause",
            ),
        ] {
            assert_eq!(origin.backfill(id, action).unwrap().as_str(), url);
        }
        for id in [".", "..", "../operators", "Example"] {
            assert!(origin.backfill(Some(id), None).is_err(), "{id}");
        }
    }

    #[test]
    fn a_refused_or_failed_control_prints_the_current_state_and_exits_nonzero() {
        let id = Uuid::new_v4();
        let conflict = json!({
            "requestId": id,
            "outcome": "conflict",
            "backfill": { "id": "example.backfill", "state": "completed" },
        });
        let failed = json!({
            "requestId": id,
            "outcome": "failed",
            "detail": "row count mismatch",
            "backfill": { "id": "example.backfill", "validation": { "outcome": "failed" } },
        });
        for (status, value) in [(StatusCode::CONFLICT, conflict), (StatusCode::OK, failed)] {
            let (shown, concluded) = backfill_report(status, value.clone(), Some(id));
            assert_eq!(shown, Some(value));
            assert_eq!(crate::error::exit_code(&concluded.unwrap_err()), 5);
        }
        let other = json!({ "requestId": Uuid::new_v4(), "outcome": "conflict" });
        let (shown, concluded) = backfill_report(StatusCode::CONFLICT, other, Some(id));
        assert_eq!(shown, None);
        assert_eq!(crate::error::exit_code(&concluded.unwrap_err()), 2);
        let applied = json!({ "requestId": id, "outcome": "applied" });
        let (shown, concluded) = backfill_report(StatusCode::OK, applied.clone(), Some(id));
        assert_eq!(shown, Some(applied));
        assert!(concluded.is_ok());
    }

    #[test]
    fn backfill_answers_exit_cleanly_only_for_clean_outcomes() {
        let id = Uuid::new_v4();
        for (outcome, ok) in [
            ("applied", true),
            ("unchanged", true),
            ("success", true),
            ("conflict", false),
            ("failed", false),
            ("reused", false),
        ] {
            let value = json!({ "requestId": id, "outcome": outcome });
            assert_eq!(
                conclude_backfill(StatusCode::OK, &value, Some(id)).is_ok(),
                ok,
                "{outcome}"
            );
        }
        let other = json!({ "requestId": Uuid::new_v4(), "outcome": "applied" });
        assert!(matches!(
            conclude_backfill(StatusCode::OK, &other, Some(id)),
            Err(CliError::DeliveryUnknown(_))
        ));
        let not_found = json!({ "error": { "code": "backfill_not_found" } });
        assert!(matches!(
            conclude_backfill(StatusCode::NOT_FOUND, &not_found, None),
            Err(CliError::NotFound(_))
        ));
        assert!(conclude_backfill(StatusCode::OK, &json!({ "backfills": [] }), None).is_ok());
        assert_eq!(
            known_backfill_code(Some("<script>")),
            "unrecognized error code"
        );
    }

    #[test]
    fn command_errors_keep_the_contract_code() {
        let wrong = json!({ "error": "host does not match", "code": "host_mismatch" });
        assert!(matches!(
            command_error(StatusCode::CONFLICT, Some(&wrong)),
            CliError::Conflict(m) if m == "host_mismatch: host does not match"
        ));
        assert!(matches!(
            command_error(StatusCode::NOT_FOUND, Some(&json!({ "code": "not_found" }))),
            CliError::NotFound(m) if m == "not_found"
        ));
        assert!(matches!(
            command_error(StatusCode::BAD_GATEWAY, None),
            CliError::Relay { status: 502, .. }
        ));
    }

    #[tokio::test]
    async fn authorization_is_a_valid_nip98_header_bound_to_the_body() {
        let keys = Keys::generate();
        let credentials = Credentials::from_keys(keys.clone());
        let url = Url::parse("https://admin.example/api/admin/v1/backfills/example.backfill/pause")
            .unwrap();
        let body = br#"{"requestId":"00000000-0000-4000-8000-000000000001"}"#;
        let (method, header) = authorization(&credentials, &url, Some(body)).await.unwrap();
        assert_eq!(method, Method::POST);
        let event = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(header.strip_prefix("Nostr ").unwrap())
                .unwrap(),
        )
        .unwrap();
        let signer =
            buzz_auth::verify_nip98_event(&event, url.as_str(), "POST", Some(body)).unwrap();
        assert_eq!(signer, keys.public_key());
        assert!(
            buzz_auth::verify_nip98_event(&event, url.as_str(), "POST", Some(b"changed")).is_err()
        );
        let (method, header) = authorization(&credentials, &url, None).await.unwrap();
        assert_eq!(method, Method::GET);
        let event = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(header.strip_prefix("Nostr ").unwrap())
                .unwrap(),
        )
        .unwrap();
        buzz_auth::verify_nip98_event(&event, url.as_str(), "GET", None).unwrap();
    }
}
