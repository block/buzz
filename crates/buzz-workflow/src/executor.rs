//! Sequential workflow executor.
//!
//! Responsibilities:
//! - Template variable resolution (`{{trigger.X}}`, `{{steps.ID.output.X}}`)
//! - Condition evaluation (`if:` expressions via `evalexpr`)
//! - Sequential step dispatch
//! - Execution trace updates in DB
//!
//! Action dispatch uses placeholder implementations that log intent.
//! Real event emission is wired in WF-07/08 (relay integration).

use std::collections::HashMap;
use std::fmt::Write as _;

use buzz_core::tenant::CommunityId;
use buzz_db::workflow::RunCause;
use buzz_db::Scope;

use crate::AgentMentions;
use chrono::format::{Item, StrftimeItems};
use chrono::{DateTime, Utc};
use evalexpr::HashMapContext;
use nostr::ToBech32;
use serde_json::Value as JsonValue;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::error::WorkflowError;
use crate::schema::{ActionDef, Step, WorkflowDef};
use crate::WorkflowEngine;

/// Data extracted from the triggering event, passed to every step.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TriggerContext {
    /// Message content (message_posted trigger).
    pub text: String,
    /// Pubkey of the event author (hex string).
    pub author: String,
    /// Channel UUID as string.
    pub channel_id: String,
    /// Unix timestamp of the triggering event (as string for template use).
    pub timestamp: String,
    /// Emoji name (reaction_added trigger).
    pub emoji: String,
    /// Event ID of the triggering message (hex string).
    pub message_id: String,
    /// True when the triggering event is itself a threaded reply (carries a
    /// NIP-10 `reply`/`root` marker e-tag). Lets a `message_posted` filter
    /// select only top-level messages via `trigger_is_reply == false`.
    pub is_reply: bool,
    /// Arbitrary webhook body fields (webhook trigger).
    pub webhook_fields: HashMap<String, String>,
}

impl TriggerContext {
    /// Look up a trigger field by name.
    ///
    /// Returns `Some(&str)` for known fields; for webhook triggers, also
    /// checks `webhook_fields`. Returns `None` for unknown names.
    pub fn get_field(&self, name: &str) -> Option<&str> {
        match name {
            "text" => Some(&self.text),
            "author" => Some(&self.author),
            "channel_id" => Some(&self.channel_id),
            "timestamp" => Some(&self.timestamp),
            "emoji" => Some(&self.emoji),
            "message_id" => Some(&self.message_id),
            other => self.webhook_fields.get(other).map(|s| s.as_str()),
        }
    }
}

/// Resolve `{{trigger.X}}` and `{{steps.ID.output.X}}` placeholders in a string.
///
/// Supports filters:
/// - `| truncate(N)` — truncate to N characters
/// - `| npub` — encode a hex pubkey as its full bech32 `npub` (non-pubkey
///   values pass through unchanged); `truncate_pubkey` is a legacy alias
/// - `| date` — format a Unix timestamp in seconds as UTC `YYYY-MM-DD`
/// - `| date(FMT)` — format a Unix timestamp in seconds in UTC using a
///   `strftime` format string (optional matching outer `"` or `'` quotes,
///   maximum 64 bytes)
///
/// Unknown `{{keys}}` are left as literal text (no error, no substitution).
pub fn resolve_template(
    template: &str,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<String, WorkflowError> {
    if !template.contains("{{") {
        return Ok(template.to_owned());
    }

    let mut result = String::with_capacity(template.len());
    let mut remaining = template;

    while let Some(start) = remaining.find("{{") {
        result.push_str(&remaining[..start]);
        remaining = &remaining[start + 2..];

        let end = match remaining.find("}}") {
            Some(e) => e,
            None => {
                // Unclosed `{{` — emit literally and stop.
                result.push_str("{{");
                result.push_str(remaining);
                return Ok(result);
            }
        };

        let expr = remaining[..end].trim();
        remaining = &remaining[end + 2..];

        // Split on `|` to extract filters.
        let mut parts = expr.splitn(2, '|');
        let var_path = parts.next().unwrap_or("").trim();
        let filter = parts.next().map(|s| s.trim());

        let raw_value = resolve_variable(var_path, trigger_ctx, step_outputs);

        let value = match (raw_value, filter) {
            (Some(v), Some(f)) => apply_filter(v, f)?,
            (Some(v), None) => v,
            (None, _) => {
                // Unknown variable — emit the original `{{expr}}` literally.
                result.push_str("{{");
                result.push_str(expr);
                result.push_str("}}");
                continue;
            }
        };

        result.push_str(&value);
    }

    result.push_str(remaining);
    Ok(result)
}

/// Resolve a single variable path to its string value.
fn resolve_variable(
    path: &str,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Option<String> {
    if let Some(field) = path.strip_prefix("trigger.") {
        return trigger_ctx.get_field(field).map(|s| s.to_owned());
    }

    // Pattern: `steps.STEP_ID.output.FIELD`
    if let Some(rest) = path.strip_prefix("steps.") {
        let mut parts = rest.splitn(3, '.');
        let step_id = parts.next()?;
        let middle = parts.next()?; // must be "output"
        let field = parts.next()?;

        if middle != "output" {
            return None;
        }

        let output = step_outputs.get(step_id)?;
        return json_get_str(output, field);
    }

    None
}

/// Navigate a JSON value by a single key and return it as a string.
fn json_get_str(value: &JsonValue, key: &str) -> Option<String> {
    match value {
        JsonValue::Object(map) => {
            let v = map.get(key)?;
            Some(json_to_string(v))
        }
        _ => None,
    }
}

/// Convert a JSON value to a plain string for template substitution.
fn json_to_string(v: &JsonValue) -> String {
    match v {
        JsonValue::String(s) => s.clone(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::Null => String::new(),
        other => other.to_string(),
    }
}

/// Default UTC strftime format used by the bare `| date` template filter.
const DEFAULT_DATE_FORMAT: &str = "%Y-%m-%d";

/// Maximum byte length accepted for a custom `| date(FMT)` strftime format.
const MAX_DATE_FORMAT_LEN: usize = 64;

/// Format a Unix timestamp in seconds (UTC) with a validated `strftime` format.
///
/// Error messages intentionally omit the raw input value because
/// [`WorkflowError::TemplateError`] is logged verbatim and the variable may
/// hold private channel content.
fn format_unix_timestamp(value: &str, fmt: &str) -> Result<String, WorkflowError> {
    if fmt.is_empty() {
        return Err(WorkflowError::TemplateError(
            "date() requires a non-empty format string".to_owned(),
        ));
    }
    if fmt.len() > MAX_DATE_FORMAT_LEN {
        return Err(WorkflowError::TemplateError(format!(
            "date() format exceeds maximum length of {MAX_DATE_FORMAT_LEN} bytes"
        )));
    }

    let secs: i64 = value.trim().parse().map_err(|_| {
        WorkflowError::TemplateError("date filter requires a Unix timestamp in seconds".to_owned())
    })?;
    let dt = DateTime::<Utc>::from_timestamp(secs, 0).ok_or_else(|| {
        WorkflowError::TemplateError("date filter timestamp is out of supported range".to_owned())
    })?;

    let items: Vec<Item<'_>> = StrftimeItems::new(fmt).collect();
    if items.iter().any(|item| matches!(item, Item::Error)) {
        return Err(WorkflowError::TemplateError(
            "date() contains an invalid strftime format specifier".to_owned(),
        ));
    }

    let mut formatted = String::new();
    write!(&mut formatted, "{}", dt.format_with_items(items.iter())).map_err(|_| {
        WorkflowError::TemplateError("date() failed to format timestamp".to_owned())
    })?;
    Ok(formatted)
}

/// Apply a filter expression to a resolved value.
fn apply_filter(value: String, filter: &str) -> Result<String, WorkflowError> {
    let filter = filter.trim();

    if let Some(inner) = filter
        .strip_prefix("truncate(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let n: usize = inner.trim().parse().map_err(|_| {
            WorkflowError::TemplateError(format!("truncate() requires a number, got: {inner}"))
        })?;
        let truncated: String = value.chars().take(n).collect();
        return Ok(truncated);
    }

    // `npub` (alias `truncate_pubkey`): full bech32 npub — truncated prefixes are grindable.
    if filter == "npub" || filter == "truncate_pubkey" {
        if let Ok(pk) = nostr::PublicKey::from_hex(&value) {
            return Ok(pk.to_bech32().unwrap_or(value));
        }
        return Ok(value);
    }

    if filter == "date" {
        return format_unix_timestamp(&value, DEFAULT_DATE_FORMAT);
    }

    if let Some(inner) = filter
        .strip_prefix("date(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let arg = inner.trim();
        let fmt = arg
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| arg.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(arg);
        return format_unix_timestamp(&value, fmt);
    }

    Err(WorkflowError::TemplateError(format!(
        "unknown filter: {filter}"
    )))
}

/// Build an `evalexpr::HashMapContext` from trigger context and step outputs.
///
/// Variable names use underscores (not dots) because `evalexpr` does not
/// support dotted identifiers:
///
/// | YAML reference                    | evalexpr variable         |
/// |-----------------------------------|---------------------------|
/// | `trigger.text`                    | `trigger_text`            |
/// | `trigger.author`                  | `trigger_author`          |
/// | `trigger.channel_id`              | `trigger_channel_id`      |
/// | `trigger.timestamp`               | `trigger_timestamp`       |
/// | `trigger.emoji`                   | `trigger_emoji`           |
/// | `trigger.message_id`              | `trigger_message_id`      |
/// | `trigger.is_reply`                | `trigger_is_reply` (bool) |
/// | `steps.STEP_ID.output.FIELD`      | `steps_STEP_ID_output_FIELD` |
///
/// Also registers string helper functions that the `cron` crate's `evalexpr` v11
/// does not include by default:
/// - `str_contains(haystack, needle)` → bool
/// - `str_starts_with(s, prefix)` → bool
/// - `str_ends_with(s, suffix)` → bool
/// - `str_len(s)` → int
pub fn build_eval_context(
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<HashMapContext, WorkflowError> {
    use evalexpr::*;

    let mut ctx = HashMapContext::new();

    // evalexpr v11 does not ship str_contains / str_starts_with / str_ends_with.
    // Register them as custom functions so workflow YAML can use them.

    ctx.set_function(
        "str_contains".into(),
        Function::new(|args| {
            let args = args.as_fixed_len_tuple(2)?;
            let haystack = args[0].as_string()?;
            let needle = args[1].as_string()?;
            Ok(Value::Boolean(haystack.contains(needle.as_str())))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    ctx.set_function(
        "str_starts_with".into(),
        Function::new(|args| {
            let args = args.as_fixed_len_tuple(2)?;
            let s = args[0].as_string()?;
            let prefix = args[1].as_string()?;
            Ok(Value::Boolean(s.starts_with(prefix.as_str())))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    ctx.set_function(
        "str_ends_with".into(),
        Function::new(|args| {
            let args = args.as_fixed_len_tuple(2)?;
            let s = args[0].as_string()?;
            let suffix = args[1].as_string()?;
            Ok(Value::Boolean(s.ends_with(suffix.as_str())))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    ctx.set_function(
        "str_len".into(),
        Function::new(|arg| {
            let s = arg.as_string()?;
            Ok(Value::Int(s.len() as i64))
        }),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    // Register webhook fields first as `trigger_FIELD` so that standard trigger
    // fields inserted below always take precedence and cannot be spoofed.
    for (key, val) in &trigger_ctx.webhook_fields {
        // Skip any key that would collide with a standard trigger_ or steps_ variable.
        if key.starts_with("trigger_") || key.starts_with("steps_") {
            continue;
        }
        let var_name = format!("trigger_{key}");
        ctx.set_value(var_name, Value::String(val.clone()))
            .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;
    }

    let trigger_fields = [
        ("trigger_text", trigger_ctx.text.as_str()),
        ("trigger_author", trigger_ctx.author.as_str()),
        ("trigger_channel_id", trigger_ctx.channel_id.as_str()),
        ("trigger_timestamp", trigger_ctx.timestamp.as_str()),
        ("trigger_emoji", trigger_ctx.emoji.as_str()),
        ("trigger_message_id", trigger_ctx.message_id.as_str()),
    ];

    for (name, val) in &trigger_fields {
        ctx.set_value((*name).into(), Value::String((*val).to_owned()))
            .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;
    }

    // `trigger_is_reply` is boolean (not a string field), so a filter can read
    // `trigger_is_reply == false` to fire only on top-level messages.
    ctx.set_value(
        "trigger_is_reply".into(),
        Value::Boolean(trigger_ctx.is_reply),
    )
    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;

    for (step_id, output) in step_outputs {
        if let JsonValue::Object(map) = output {
            for (field, val) in map {
                let var_name = format!("steps_{step_id}_output_{field}");
                let eval_val = json_value_to_eval(val);
                ctx.set_value(var_name, eval_val)
                    .map_err(|e| WorkflowError::ConditionError(e.to_string()))?;
            }
        }
    }

    Ok(ctx)
}

/// Convert a `serde_json::Value` to an `evalexpr::Value`.
fn json_value_to_eval(v: &JsonValue) -> evalexpr::Value {
    use evalexpr::Value as EV;
    match v {
        JsonValue::String(s) => EV::String(s.clone()),
        JsonValue::Bool(b) => EV::Boolean(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                EV::Int(i)
            } else if let Some(f) = n.as_f64() {
                EV::Float(f)
            } else {
                EV::String(n.to_string())
            }
        }
        JsonValue::Null => EV::Empty,
        other => EV::String(other.to_string()),
    }
}

/// Maximum wall-clock time allowed for a single `evalexpr` evaluation.
///
/// `evalexpr` is not designed for adversarial input — a deeply nested or
/// recursive expression can spin indefinitely. We run the evaluation on a
/// blocking thread and impose a hard timeout.
const EVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// Evaluate a boolean `if:` expression against the current execution context.
///
/// Returns `true` if the step should run, `false` if it should be skipped.
///
/// The evaluation is wrapped in a [`tokio::time::timeout`] to prevent a
/// malicious or pathological expression from blocking a Tokio worker thread.
pub async fn evaluate_condition(
    expr: &str,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<bool, WorkflowError> {
    let ctx = build_eval_context(trigger_ctx, step_outputs)?;
    let expr_owned = expr.to_owned();

    // Bound expression complexity to prevent pathological evaluation times.
    // The spawn_blocking thread cannot be cancelled by tokio::time::timeout —
    // it will run to completion even after timeout. Length-limiting the expression
    // prevents worst-case O(2^n) evaluation paths.
    const MAX_EXPR_LEN: usize = 4096;
    if expr_owned.len() > MAX_EXPR_LEN {
        return Err(WorkflowError::ConditionError(format!(
            "condition expression exceeds {} byte limit",
            MAX_EXPR_LEN
        )));
    }

    let result = tokio::time::timeout(
        EVAL_TIMEOUT,
        tokio::task::spawn_blocking(move || evalexpr::eval_boolean_with_context(&expr_owned, &ctx)),
    )
    .await
    .map_err(|_| {
        WorkflowError::ConditionError(format!(
            "'{expr}': evaluation timed out after {}ms",
            EVAL_TIMEOUT.as_millis()
        ))
    })?
    .map_err(|e| WorkflowError::ConditionError(format!("'{expr}': eval task panicked: {e}")))?
    .map_err(|e| WorkflowError::ConditionError(format!("'{expr}': {e}")))?;

    Ok(result)
}

/// Resolve all template variables in a step's action fields.
///
/// Returns a new `ActionDef` with all `{{...}}` placeholders substituted.
pub fn resolve_step_templates(
    step: &Step,
    trigger_ctx: &TriggerContext,
    step_outputs: &HashMap<String, JsonValue>,
) -> Result<ActionDef, WorkflowError> {
    use ActionDef::*;

    let t = |s: &str| resolve_template(s, trigger_ctx, step_outputs);
    let t_opt = |s: &Option<String>| -> Result<Option<String>, WorkflowError> {
        match s {
            Some(v) => Ok(Some(t(v)?)),
            None => Ok(None),
        }
    };

    match &step.action {
        SendMessage {
            text,
            channel,
            reply_in_thread,
        } => Ok(SendMessage {
            text: t(text)?,
            channel: t_opt(channel)?,
            reply_in_thread: *reply_in_thread,
        }),
        SendDm { to, text } => {
            // Recheck stored definitions too: a workflow saved before recipient
            // validation was introduced must not route from arbitrary input.
            crate::schema::validate_dm_recipient(to)?;
            Ok(SendDm {
                to: t(to)?,
                text: t(text)?,
            })
        }
        SetChannelTopic { topic } => Ok(SetChannelTopic { topic: t(topic)? }),
        AddReaction { emoji } => Ok(AddReaction { emoji: t(emoji)? }),
        CallWebhook {
            url,
            method,
            headers,
            body,
        } => {
            let resolved_headers = match headers {
                Some(h) => {
                    let mut out = std::collections::HashMap::new();
                    for (k, v) in h {
                        out.insert(k.clone(), t(v)?);
                    }
                    Some(out)
                }
                None => None,
            };
            Ok(CallWebhook {
                url: t(url)?,
                method: method.clone(),
                headers: resolved_headers,
                body: t_opt(body)?,
            })
        }
        RequestApproval {
            from,
            message,
            timeout,
        } => Ok(RequestApproval {
            from: t(from)?,
            message: t(message)?,
            timeout: timeout.clone(),
        }),
        Delay { duration } => Ok(Delay {
            duration: duration.clone(),
        }),
    }
}

/// Result of dispatching a single step action.
#[derive(Debug)]
pub enum StepResult {
    /// Step completed normally. Output is stored in `step_outputs`.
    Completed(JsonValue),
    /// Step requests suspension (approval gate). Execution must pause.
    Suspended {
        /// Token used to resume or reject this approval gate.
        approval_token: String,
    },
    /// Step was skipped due to `if:` condition being false.
    Skipped,
}

fn resolve_send_message_channel(
    explicit_channel: Option<&str>,
    trigger_channel: &str,
    workflow_channel_id: Option<Uuid>,
) -> Result<String, WorkflowError> {
    let explicit_channel = explicit_channel
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if let Some(workflow_channel_id) = workflow_channel_id {
        if let Some(explicit_channel) = explicit_channel {
            let override_channel_id = explicit_channel.parse::<Uuid>().map_err(|e| {
                WorkflowError::InvalidDefinition(format!(
                    "SendMessage: invalid channel override UUID: {e}"
                ))
            })?;
            if override_channel_id != workflow_channel_id {
                return Err(WorkflowError::InvalidDefinition(format!(
                    "SendMessage: channel override must match the workflow channel ({workflow_channel_id})"
                )));
            }
        }
        return Ok(workflow_channel_id.to_string());
    }

    if let Some(explicit_channel) = explicit_channel {
        let override_channel_id = explicit_channel.parse::<Uuid>().map_err(|e| {
            WorkflowError::InvalidDefinition(format!(
                "SendMessage: invalid channel override UUID: {e}"
            ))
        })?;
        return Ok(override_channel_id.to_string());
    }

    if trigger_channel.trim().is_empty() {
        return Err(WorkflowError::InvalidDefinition(
            "SendMessage: no channel_id available (trigger has no channel context and no channel override was specified)"
                .into(),
        ));
    }

    Ok(trigger_channel.trim().to_string())
}

/// Whether every step of `def` is an action that takes no input from outside
/// the owner's control. An allowlist: any other action, including one added
/// later, makes the definition ineligible to direct agents.
pub fn definition_may_direct_agents(def: &WorkflowDef) -> bool {
    def.steps.iter().all(|step| {
        matches!(
            step.action,
            ActionDef::SendMessage { .. } | ActionDef::Delay { .. }
        )
    })
}

/// Whether a run's recorded cause lets its messages direct the owner's agents:
/// a timer, or an event or manual trigger signed by the owner. Webhook calls
/// and runs with no recorded cause never qualify.
pub fn cause_may_direct_agents(cause: Option<&RunCause>, owner_pubkey: &[u8]) -> bool {
    match cause {
        Some(RunCause::Schedule) => true,
        Some(RunCause::Event(pubkey) | RunCause::Manual(pubkey)) => pubkey == owner_pubkey,
        Some(RunCause::Webhook) | None => false,
    }
}

/// Why a `send_message` step withholds `buzz:workflow-mention` tags, in the
/// order recorded in its trace: `cause` (not started by the owner or a timer),
/// `steps` (the definition has a step other than `send_message` or `delay`),
/// and `resumed` (the run resumed after an approval). Empty when the message
/// may direct agents, which is always the case in [`AgentMentions::Any`].
pub fn agent_mentions_withheld_reasons(
    mode: AgentMentions,
    cause_may_direct_agents: bool,
    definition_may_direct_agents: bool,
    resumed: bool,
) -> Vec<&'static str> {
    if mode == AgentMentions::Any {
        return Vec::new();
    }
    [
        (!cause_may_direct_agents, "cause"),
        (!definition_may_direct_agents, "steps"),
        (resumed, "resumed"),
    ]
    .into_iter()
    .filter_map(|(applies, reason)| applies.then_some(reason))
    .collect()
}

/// Dispatch a resolved action and return its output.
///
/// For MVP, most actions log their intent and return a success output.
/// Real event emission is wired in WF-07/08 (relay integration).
///
/// `RequestApproval` returns `StepResult::Suspended` — the caller must
/// persist state and stop the execution loop.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_action(
    step: &Step,
    action: &ActionDef,
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    trigger_ctx: &TriggerContext,
    definition_may_direct_agents: bool,
    resumed: bool,
) -> Result<StepResult, WorkflowError> {
    use ActionDef::*;

    let step_id = &step.id;

    // The workflow engine can outlive the serving request that spawned it.
    // Revalidate the durable community fence immediately before every external
    // side effect (message publish, webhook, delay/resume). A storage failure is
    // a denial, never permission to continue.
    let serving_write =
        buzz_deletion::acquire_serving_write(&engine.db, community_id, "workflow_action")
            .await
            .map_err(|error| {
                WorkflowError::WebhookError(format!(
                    "community write fence rejected workflow side effect: {error}"
                ))
            })?;

    serving_write.verify().await.map_err(|error| {
        WorkflowError::WebhookError(format!("community write lease lost: {error}"))
    })?;

    let result = serving_write
        .protect(async {
            match action {
                SendMessage {
                    text,
                    channel,
                    reply_in_thread,
                } => {
                    // Look up workflow metadata for destination validation and
                    // attribution, scoped to the run's community — the same run/workflow
                    // UUID may exist in another community, so a bare-id lookup could
                    // load the wrong row and drive a side effect under it.
                    let wf_run = engine
                        .db
                        .get_workflow_run(Scope::Community(community_id), run_id)
                        .await
                        .map_err(|e| {
                            WorkflowError::WebhookError(format!(
                                "SendMessage: failed to load workflow run {run_id}: {e}"
                            ))
                        })?;
                    let workflow = engine
                        .db
                        .get_workflow(Scope::Community(community_id), wf_run.workflow_id)
                        .await
                        .map_err(|e| {
                            WorkflowError::WebhookError(format!(
                                "SendMessage: failed to load workflow {}: {e}",
                                wf_run.workflow_id
                            ))
                        })?;
                    let channel_id = resolve_send_message_channel(
                        channel.as_deref(),
                        &trigger_ctx.channel_id,
                        workflow.channel_id,
                    )?;
                    let owner_pubkey_hex = hex::encode(&workflow.owner_pubkey);
                    let withheld_reasons = agent_mentions_withheld_reasons(
                        engine.config.agent_mentions,
                        cause_may_direct_agents(wf_run.cause.as_ref(), &workflow.owner_pubkey),
                        definition_may_direct_agents,
                        resumed,
                    );

                    // Thread the reply onto the triggering message when requested.
                    // The trigger must carry the event to reply to; schema
                    // validation already forbids `reply_in_thread` on triggers
                    // that have no message, so an empty id here is a real fault.
                    let reply_to = if *reply_in_thread {
                        if trigger_ctx.message_id.is_empty() {
                            return Err(WorkflowError::InvalidDefinition(
                                "SendMessage: reply_in_thread is set but the trigger has no message_id to reply to".into(),
                            ));
                        }
                        Some(trigger_ctx.message_id.as_str())
                    } else {
                        None
                    };

                    info!(
                        run_id = %run_id,
                        step = step_id,
                        channel = %channel_id,
                        reply_in_thread = *reply_in_thread,
                        "SendMessage → {channel_id}: {text}"
                    );

                    let authored_text = match &step.action {
                        SendMessage { text, .. } => text.as_str(),
                        _ => {
                            return Err(WorkflowError::InvalidDefinition(
                                "SendMessage: resolved action does not match its authored step"
                                    .into(),
                            ));
                        }
                    };
                    let sent = engine
                        .action_sink()?
                        .send_message(
                            community_id,
                            &channel_id,
                            text,
                            authored_text,
                            withheld_reasons.is_empty(),
                            &owner_pubkey_hex,
                            reply_to,
                        )
                        .await
                        .map_err(WorkflowError::from)?;

                    let mut output = serde_json::json!({
                        "sent": true,
                        "event_id": sent.event_id,
                    });
                    if sent.agent_mentions_withheld {
                        info!(
                            target: crate::AGENT_MENTIONS_LOG_TARGET,
                            community = %community_id,
                            workflow = %wf_run.workflow_id,
                            run_id = %run_id,
                            step = step_id,
                            reasons = ?withheld_reasons,
                            "owner-only agent mentions withheld buzz:workflow-mention tags"
                        );
                        for reason in &withheld_reasons {
                            metrics::counter!(
                                "buzz_workflow_agent_mentions_withheld_total",
                                "reason" => *reason
                            )
                            .increment(1);
                        }
                        output["agent_mentions"] = serde_json::json!({
                            "withheld": true,
                            "reasons": withheld_reasons,
                        });
                    }
                    Ok(StepResult::Completed(output))
                }

                SendDm { to, text } => {
                    let run = engine
                        .db
                        .get_workflow_run(Scope::Community(community_id), run_id)
                        .await
                        .map_err(|e| WorkflowError::WebhookError(format!(
                            "SendDm: failed to load workflow run {run_id}: {e}"
                        )))?;
                    let workflow = engine
                        .db
                        .get_workflow(Scope::Community(community_id), run.workflow_id)
                        .await
                        .map_err(|e| WorkflowError::WebhookError(format!(
                            "SendDm: failed to load workflow {}: {e}", run.workflow_id
                        )))?;
                    let withheld_reasons = agent_mentions_withheld_reasons(
                        engine.config.agent_mentions,
                        cause_may_direct_agents(run.cause.as_ref(), &workflow.owner_pubkey),
                        definition_may_direct_agents,
                        resumed,
                    );
                    let authored_text = match &step.action {
                        SendDm { text, .. } => text.as_str(),
                        _ => {
                            return Err(WorkflowError::InvalidDefinition(
                                "SendDm: resolved action does not match its authored step".into(),
                            ));
                        }
                    };
                    let sent = engine
                        .action_sink()?
                        .send_dm(
                            community_id,
                            to,
                            text,
                            authored_text,
                            withheld_reasons.is_empty(),
                            &hex::encode(&workflow.owner_pubkey),
                        )
                        .await?;
                    let mut output = serde_json::json!({
                        "sent": true,
                        "event_id": sent.event_id,
                    });
                    if sent.agent_mentions_withheld {
                        info!(
                            target: crate::AGENT_MENTIONS_LOG_TARGET,
                            community = %community_id,
                            workflow = %run.workflow_id,
                            run_id = %run_id,
                            step = step_id,
                            reasons = ?withheld_reasons,
                            "owner-only agent mentions withheld buzz:workflow-mention tags"
                        );
                        for reason in &withheld_reasons {
                            metrics::counter!(
                                "buzz_workflow_agent_mentions_withheld_total",
                                "reason" => *reason
                            ).increment(1);
                        }
                        output["agent_mentions"] = serde_json::json!({
                            "withheld": true,
                            "reasons": withheld_reasons,
                        });
                    }
                    Ok(StepResult::Completed(output))
                }

                SetChannelTopic { topic: _ } => {
                    warn!(run_id = %run_id, step = step_id, "SetChannelTopic not yet implemented");
                    // TODO (WF-07): update channel topic via DB.
                    Err(WorkflowError::NotImplemented("SetChannelTopic".into()))
                }

                AddReaction { emoji } => {
                    info!(run_id = %run_id, step = step_id, "AddReaction → :{emoji}:");
                    if trigger_ctx.message_id.is_empty() {
                        Err(WorkflowError::InvalidDefinition(
                            "AddReaction: no trigger.message_id available".into(),
                        ))
                    } else {
                        #[cfg(feature = "reqwest")]
                        {
                            let result = add_reaction_impl(&trigger_ctx.message_id, emoji).await?;
                            Ok(StepResult::Completed(result))
                        }

                        #[cfg(not(feature = "reqwest"))]
                        {
                            warn!(
                                run_id = %run_id,
                                step = step_id,
                                "AddReaction: reqwest feature not enabled, skipping HTTP call"
                            );
                            Ok(StepResult::Completed(
                                serde_json::json!({ "added": false, "skipped": true }),
                            ))
                        }
                    }
                }

                CallWebhook {
                    url,
                    method,
                    headers,
                    body,
                } => {
                    let method_str = method.as_deref().unwrap_or("POST");
                    info!(run_id = %run_id, step = step_id, "CallWebhook → {method_str} {url}");

                    #[cfg(feature = "reqwest")]
                    {
                        let result = call_webhook_impl(
                            url, method_str, headers, body, engine.config.allow_http_webhooks,
                        ).await?;
                        Ok(StepResult::Completed(result))
                    }

                    #[cfg(not(feature = "reqwest"))]
                    {
                        // reqwest not enabled — log and return placeholder.
                        warn!(
                            run_id = %run_id, step = step_id,
                            "CallWebhook: reqwest feature not enabled, skipping HTTP call"
                        );
                        let _ = (headers, body); // suppress unused warnings
                        Ok(StepResult::Completed(serde_json::json!({
                            "status": 0,
                            "body": null,
                            "skipped": true
                        })))
                    }
                }

                RequestApproval {
                    from,
                    message,
                    timeout,
                } => {
                    let timeout_str = timeout.as_deref().unwrap_or("24h");
                    info!(
                        run_id = %run_id, step = step_id,
                        "RequestApproval from={from} timeout={timeout_str}: {message}"
                    );

                    let token = generate_approval_token(run_id, step_id);

                    // TODO (WF-08): create approval record in DB, emit kind:46010.
                    // For now, return Suspended with the token so the caller can persist state.

                    Ok(StepResult::Suspended {
                        approval_token: token,
                    })
                }

                Delay { duration } => {
                    let secs = parse_duration_secs(duration)?;
                    // Cap delay at 270 seconds (4.5 minutes) — must be less than default_timeout_secs (300s)
                    // to avoid non-deterministic StepTimeout. Long delays (hours/days)
                    // should use the scheduled resume pattern (future work: WF-09).
                    const MAX_DELAY_SECS: u64 = 270;
                    if secs > MAX_DELAY_SECS {
                        return Err(WorkflowError::InvalidDefinition(format!(
                            "delay exceeds maximum of {MAX_DELAY_SECS} seconds (got {secs}s); \
                     use the scheduled resume pattern for long delays"
                        )));
                    }
                    info!(run_id = %run_id, step = step_id, "Delay {duration} ({secs}s)");
                    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                    Ok(StepResult::Completed(
                        serde_json::json!({ "slept_secs": secs }),
                    ))
                }
            }
        })
        .await
        .map_err(|error| {
            WorkflowError::WebhookError(format!("community write lease lost: {error}"))
        })?;
    let release = serving_write.finish().await.map_err(|error| {
        WorkflowError::WebhookError(format!("community write lease release failed: {error}"))
    });
    match result {
        Ok(value) => {
            release?;
            Ok(value)
        }
        Err(error) => {
            let _ = release;
            Err(error)
        }
    }
}

/// Generate a cryptographically random approval token.
///
/// Uses `Uuid::new_v4()` which draws from the OS CSPRNG (via the `getrandom`
/// crate). The `run_id` and `step_id` parameters are accepted for logging
/// context but are not mixed into the token — the UUID's own randomness is
/// sufficient and avoids the predictability of time-based entropy.
fn generate_approval_token(_run_id: Uuid, _step_id: &str) -> String {
    Uuid::new_v4().to_string()
}

/// Parse a duration string like "5m", "1h", "30s" into seconds.
///
/// Exposed as `pub(crate)` so `schema.rs` can use it for interval validation.
pub(crate) fn parse_duration_secs(duration: &str) -> Result<u64, WorkflowError> {
    let duration = duration.trim();
    if let Some(n) = duration.strip_suffix('h') {
        let hours: u64 = n.trim().parse().map_err(|_| {
            WorkflowError::InvalidDefinition(format!("invalid duration: {duration}"))
        })?;
        return hours.checked_mul(3600).ok_or_else(|| {
            WorkflowError::InvalidDefinition(format!("duration overflow: {duration}"))
        });
    }
    if let Some(n) = duration.strip_suffix('m') {
        let mins: u64 = n.trim().parse().map_err(|_| {
            WorkflowError::InvalidDefinition(format!("invalid duration: {duration}"))
        })?;
        return mins.checked_mul(60).ok_or_else(|| {
            WorkflowError::InvalidDefinition(format!("duration overflow: {duration}"))
        });
    }
    if let Some(n) = duration.strip_suffix('s') {
        let secs: u64 = n.trim().parse().map_err(|_| {
            WorkflowError::InvalidDefinition(format!("invalid duration: {duration}"))
        })?;
        return Ok(secs);
    }
    // Plain number — assume seconds.
    duration
        .parse()
        .map_err(|_| WorkflowError::InvalidDefinition(format!("invalid duration: {duration}")))
}

// is_private_ip is provided by buzz_core::network::is_private_ip

/// Resolve `host` to IP addresses and reject if any are private/reserved.
///
/// Uses the OS resolver (blocking, run on a threadpool via `spawn_blocking`).
/// Rejects the request if DNS resolution fails or returns zero addresses.
///
/// Returns the first validated IP address so the caller can pin DNS resolution
/// in the HTTP client, preventing DNS rebinding TOCTOU attacks.
#[cfg(feature = "reqwest")]
async fn check_ssrf(host: &str, port: u16) -> Result<std::net::IpAddr, WorkflowError> {
    let addr_str = format!("{host}:{port}");
    let addrs: Vec<std::net::IpAddr> = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs;
        addr_str
            .to_socket_addrs()
            .map(|iter| iter.map(|sa| sa.ip()).collect::<Vec<_>>())
    })
    .await
    .map_err(|e| WorkflowError::WebhookError(format!("SSRF check task failed: {e}")))?
    .map_err(|e| WorkflowError::WebhookError(format!("DNS resolution failed: {e}")))?;

    if addrs.is_empty() {
        return Err(WorkflowError::WebhookError(
            "DNS resolution returned no addresses".into(),
        ));
    }

    debug!("Resolved webhook host '{}' → {:?}", host, addrs);

    for ip in &addrs {
        if buzz_core::network::is_private_ip(ip) {
            return Err(WorkflowError::WebhookError(format!(
                "SSRF blocked: '{host}' resolved to private/reserved address {ip}"
            )));
        }
    }

    Ok(addrs[0])
}

/// Maximum response body size for webhook calls (1 MiB).
#[cfg(feature = "reqwest")]
const WEBHOOK_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[cfg(feature = "reqwest")]
async fn prepare_webhook_request(
    url: &str,
    method: &str,
    headers: &Option<std::collections::HashMap<String, String>>,
    body: &Option<String>,
    allow_http: bool,
) -> Result<reqwest::RequestBuilder, WorkflowError> {
    use std::time::Duration;

    let parsed_url = reqwest::Url::parse(url)
        .map_err(|e| WorkflowError::WebhookError(format!("invalid URL: {e}")))?;

    let default_port = match parsed_url.scheme() {
        "https" => 443,
        "http" if allow_http => 80,
        _ => {
            let schemes = if allow_http { "HTTP or HTTPS" } else { "HTTPS" };
            return Err(WorkflowError::WebhookError(format!(
                "webhook URL must use {schemes}"
            )));
        }
    };
    if let Some(headers) = headers {
        for name in headers.keys() {
            if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case(":authority") {
                return Err(WorkflowError::WebhookError(format!(
                    "webhook header '{name}' cannot override the destination"
                )));
            }
        }
    }

    let host = parsed_url
        .host_str()
        .ok_or_else(|| WorkflowError::WebhookError("URL has no host".into()))?;

    let port = parsed_url.port().unwrap_or(default_port);

    let safe_ip = check_ssrf(host, port).await?;

    // Client is built per-request because `resolve()` pins DNS for a specific host.
    // This disables connection pooling but is required for SSRF safety: without
    // pinning, reqwest performs its own DNS resolution which could return a
    // different address than the one validated above (DNS rebinding TOCTOU).
    let client = buzz_core::http::client_builder()
        .timeout(Duration::from_secs(10))
        // A system proxy would resolve the original hostname itself, bypassing
        // the validated and pinned address above.
        .no_proxy()
        // Disable redirects — a redirect to an internal host bypasses the SSRF check.
        .redirect(reqwest::redirect::Policy::none())
        .resolve(host, std::net::SocketAddr::new(safe_ip, port))
        .build()
        .map_err(|e| WorkflowError::WebhookError(e.to_string()))?;

    let method_parsed = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|e| WorkflowError::WebhookError(e.to_string()))?;

    let mut req = client.request(method_parsed, parsed_url);

    if let Some(hdrs) = headers {
        for (k, v) in hdrs {
            req = req.header(k, v);
        }
    }

    if let Some(b) = body {
        req = req.body(b.clone());
    }

    Ok(req)
}

#[cfg(feature = "reqwest")]
async fn call_webhook_impl(
    url: &str,
    method: &str,
    headers: &Option<std::collections::HashMap<String, String>>,
    body: &Option<String>,
    allow_http: bool,
) -> Result<JsonValue, WorkflowError> {
    let resp = prepare_webhook_request(url, method, headers, body, allow_http)
        .await?
        .send()
        .await
        .map_err(|e| WorkflowError::WebhookError(e.to_string()))?;

    let status = resp.status().as_u16();

    // Read incrementally to prevent OOM from a malicious server returning a
    // multi-GB payload. `resp.bytes()` would buffer the entire body before we
    // could check the size; chunked reading lets us abort early.
    let mut body_bytes = Vec::new();
    let mut resp = resp;
    loop {
        let chunk = resp
            .chunk()
            .await
            .map_err(|e| WorkflowError::WebhookError(format!("reading response body: {e}")))?;
        match chunk {
            Some(bytes) => {
                body_bytes.extend_from_slice(&bytes);
                if body_bytes.len() > WEBHOOK_MAX_RESPONSE_BYTES {
                    return Err(WorkflowError::WebhookError(format!(
                        "response body exceeds {} byte limit",
                        WEBHOOK_MAX_RESPONSE_BYTES
                    )));
                }
            }
            None => break,
        }
    }

    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();

    Ok(serde_json::json!({
        "status": status,
        "body": body_text,
    }))
}

/// Returns a shared `reqwest::Client` reused across all workflow HTTP calls.
/// Sharing a single client reuses the underlying connection pool.
#[cfg(feature = "reqwest")]
fn shared_http_client() -> &'static reqwest::Client {
    use std::sync::LazyLock;
    use std::time::Duration;
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        buzz_core::http::client_builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("HTTP client build must succeed")
    });
    &CLIENT
}

/// POST `{"emoji": emoji}` to `POST /api/messages/{message_id}/reactions`.
#[cfg(feature = "reqwest")]
async fn add_reaction_impl(message_id: &str, emoji: &str) -> Result<JsonValue, WorkflowError> {
    let base_url =
        std::env::var("BUZZ_RELAY_BASE_URL").unwrap_or_else(|_| "http://localhost:3000".to_owned());

    let url = format!("{base_url}/api/messages/{message_id}/reactions");

    let client = shared_http_client();

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "emoji": emoji }));

    if let Ok(token) = std::env::var("BUZZ_API_TOKEN") {
        req = req.header("Authorization", format!("Bearer {token}"));
    } else if let Ok(pubkey) = std::env::var("BUZZ_RELAY_PUBKEY") {
        req = req.header("X-Pubkey", pubkey);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| WorkflowError::WebhookError(format!("AddReaction HTTP error: {e}")))?;

    let status = resp.status();

    if !status.is_success() {
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "<unreadable>".to_owned());
        return Err(WorkflowError::WebhookError(format!(
            "AddReaction: relay returned {status} for message {message_id}: {body}"
        )));
    }

    let body_text = resp.text().await.unwrap_or_else(|_| String::new());
    let body_json: JsonValue = serde_json::from_str(&body_text)
        .unwrap_or_else(|_| serde_json::json!({ "raw": body_text }));

    Ok(serde_json::json!({
        "added": true,
        "status": status.as_u16(),
        "response": body_json,
    }))
}

/// Rich return type from `execute_run` / `execute_from_step`.
///
/// Carries enough information for the caller to:
/// - Persist the approval record when suspended at a `RequestApproval` step.
/// - Update the run's execution trace and current step in the DB.
/// - Resume execution from the correct step after approval.
#[derive(Debug)]
pub struct ExecutionResult {
    /// Set when execution suspended at a `RequestApproval` step.
    /// `None` means the run completed normally.
    pub approval_token: Option<String>,
    /// Index of the step that suspended (or the total step count on completion).
    pub step_index: usize,
    /// Accumulated step outputs at the point of suspension or completion.
    pub step_outputs: HashMap<String, JsonValue>,
    /// Execution trace: one entry per completed/skipped step.
    pub trace: Vec<JsonValue>,
}

/// Execute a workflow run sequentially.
///
/// Steps run in order. Each step:
/// 1. Evaluates `if:` condition (skip if false).
/// 2. Resolves template variables in action fields.
/// 3. Dispatches the action.
/// 4. Stores the step output for use by later steps.
///
/// On `RequestApproval`: returns `ExecutionResult` with `approval_token = Some(token)`.
/// Caller must persist the approval record and update the run status.
///
/// Returns `ExecutionResult` with `approval_token = None` on normal completion.
///
/// Enforces `engine.config.max_concurrent` via a semaphore — returns
/// [`WorkflowError::CapacityExceeded`] immediately if all permits are taken.
/// Transitions the run to `Running` after acquiring a permit.
pub async fn execute_run(
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    def: &WorkflowDef,
    trigger_ctx: &TriggerContext,
) -> Result<ExecutionResult, (WorkflowError, crate::error::PartialProgress)> {
    // Fail fast if all concurrency permits are in use — no queuing.
    let _permit = engine.run_semaphore.try_acquire().map_err(|_| {
        (
            WorkflowError::CapacityExceeded,
            crate::error::PartialProgress::default(),
        )
    })?;

    engine
        .db
        .update_workflow_run(
            Scope::Community(community_id),
            run_id,
            buzz_db::workflow::RunStatus::Running,
            0,
            &serde_json::json!([]),
            None,
        )
        .await
        .map_err(|e| {
            (
                WorkflowError::from(e),
                crate::error::PartialProgress::default(),
            )
        })?;

    execute_steps(engine, community_id, run_id, def, trigger_ctx, None).await
}

/// Resume a run after its approval was granted, from a specific step index.
/// With owner-only agent mentions, messages from a resumed run never direct agents.
///
/// Acquires a concurrency permit from `engine.run_semaphore` before executing —
/// returns [`WorkflowError::CapacityExceeded`] immediately if all permits are
/// taken.
///
/// Transitions the run to `Running` after acquiring a permit, so that
/// approval-resumed runs correctly reflect their active state.
///
/// `initial_outputs` should be reconstructed from the execution trace before
/// calling this function on resume, so that steps after the resume point can
/// reference `{{steps.PREV_STEP.output.X}}` correctly.
pub async fn execute_from_step(
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    def: &WorkflowDef,
    trigger_ctx: &TriggerContext,
    start_index: usize,
    initial_outputs: Option<HashMap<String, JsonValue>>,
) -> Result<ExecutionResult, (WorkflowError, crate::error::PartialProgress)> {
    // Fail fast if all concurrency permits are in use — no queuing.
    let _permit = engine.run_semaphore.try_acquire().map_err(|_| {
        (
            WorkflowError::CapacityExceeded,
            crate::error::PartialProgress::default(),
        )
    })?;

    // Mark run as Running now that we have a permit (resume from approval).
    // Preserve the existing execution trace from pre-approval steps.
    let existing_trace = match engine
        .db
        .get_workflow_run(Scope::Community(community_id), run_id)
        .await
    {
        Ok(r) => r.execution_trace,
        Err(e) => {
            warn!(
                run_id = %run_id,
                "Failed to read existing trace for resume — pre-approval trace will be lost: {e}"
            );
            serde_json::json!([])
        }
    };
    engine
        .db
        .update_workflow_run(
            Scope::Community(community_id),
            run_id,
            buzz_db::workflow::RunStatus::Running,
            start_index as i32,
            &existing_trace,
            None,
        )
        .await
        .map_err(|e| {
            (
                WorkflowError::from(e),
                crate::error::PartialProgress::default(),
            )
        })?;

    execute_steps(
        engine,
        community_id,
        run_id,
        def,
        trigger_ctx,
        Some((start_index, initial_outputs.unwrap_or_default())),
    )
    .await
}

/// Internal: execute workflow steps from the start, or from `resume`'s step
/// index with its restored outputs, without
/// acquiring the semaphore. Called by both [`execute_run`] and
/// [`execute_from_step`] after they have already acquired a permit.
///
/// On error, returns `(WorkflowError, PartialProgress)` so callers can persist
/// the trace of steps completed before the failure.
async fn execute_steps(
    engine: &WorkflowEngine,
    community_id: CommunityId,
    run_id: Uuid,
    def: &WorkflowDef,
    trigger_ctx: &TriggerContext,
    resume: Option<(usize, HashMap<String, JsonValue>)>,
) -> Result<ExecutionResult, (WorkflowError, crate::error::PartialProgress)> {
    // A resumed run continues on restored outputs and on a definition that
    // may have changed since the approval, so it never directs agents.
    let resumed = resume.is_some();
    let definition_may_direct_agents = definition_may_direct_agents(def);
    let (start_index, mut step_outputs) = resume.unwrap_or_default();
    let mut trace: Vec<JsonValue> = Vec::new();

    for (i, step) in def.steps.iter().enumerate() {
        if i < start_index {
            debug!(run_id = %run_id, step = %step.id, "Skipping already-executed step");
            continue;
        }

        if let Some(expr) = &step.if_expr {
            match evaluate_condition(expr, trigger_ctx, &step_outputs).await {
                Ok(true) => {
                    debug!(run_id = %run_id, step = %step.id, "Condition true — running step");
                }
                Ok(false) => {
                    info!(run_id = %run_id, step = %step.id, "Condition false — skipping step");
                    trace.push(serde_json::json!({
                        "step_id": step.id,
                        "status": "skipped",
                    }));
                    continue;
                }
                Err(e) => {
                    warn!(
                        run_id = %run_id,
                        step = %step.id,
                        error_kind = e.code(),
                        "Condition error"
                    );
                    let progress = crate::error::PartialProgress {
                        step_index: i,
                        trace,
                    };
                    return Err((e, progress));
                }
            }
        }

        let resolved_action = match resolve_step_templates(step, trigger_ctx, &step_outputs) {
            Ok(a) => a,
            Err(e) => {
                let progress = crate::error::PartialProgress {
                    step_index: i,
                    trace,
                };
                return Err((e, progress));
            }
        };

        let timeout_secs = step
            .timeout_secs
            .unwrap_or(engine.config.default_timeout_secs);
        let dispatch_result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_secs),
            dispatch_action(
                step,
                &resolved_action,
                engine,
                community_id,
                run_id,
                trigger_ctx,
                definition_may_direct_agents,
                resumed,
            ),
        )
        .await;

        let result = match dispatch_result {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let progress = crate::error::PartialProgress {
                    step_index: i,
                    trace,
                };
                return Err((e, progress));
            }
            Err(_timeout) => {
                let progress = crate::error::PartialProgress {
                    step_index: i,
                    trace,
                };
                return Err((
                    WorkflowError::StepTimeout {
                        step_id: step.id.clone(),
                        timeout_secs,
                    },
                    progress,
                ));
            }
        };

        match result {
            StepResult::Completed(output) => {
                debug!(run_id = %run_id, step = %step.id, "Step completed");
                trace.push(serde_json::json!({
                    "step_id": step.id,
                    "status": "completed",
                    "output": output,
                }));
                step_outputs.insert(step.id.clone(), output);
            }
            StepResult::Suspended { approval_token } => {
                info!(
                    run_id = %run_id, step = %step.id,
                    "Step suspended — awaiting approval (token: <redacted>)"
                );
                // Return the token and current state so the caller can persist the
                // approval record and update the run's execution trace.
                return Ok(ExecutionResult {
                    approval_token: Some(approval_token),
                    step_index: i,
                    step_outputs,
                    trace,
                });
            }
            StepResult::Skipped => {
                debug!(run_id = %run_id, step = %step.id, "Step skipped");
                trace.push(serde_json::json!({
                    "step_id": step.id,
                    "status": "skipped",
                }));
            }
        }
    }

    info!(run_id = %run_id, "Workflow run completed");
    Ok(ExecutionResult {
        approval_token: None,
        step_index: def.steps.len(),
        step_outputs,
        trace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn webhook_rejects_disallowed_destinations_at_execution() {
        for (allow_http, url, header, expected) in [
            (
                false,
                "http://example.invalid",
                None,
                "webhook URL must use HTTPS",
            ),
            (
                false,
                "ftp://example.invalid",
                None,
                "webhook URL must use HTTPS",
            ),
            (
                false,
                "https://example.invalid",
                Some("hOsT"),
                "cannot override the destination",
            ),
            (
                false,
                "https://example.invalid",
                Some(":AuThOrItY"),
                "cannot override the destination",
            ),
            (false, "https://127.0.0.1", None, "SSRF blocked"),
            (
                true,
                "ftp://example.invalid",
                None,
                "webhook URL must use HTTP or HTTPS",
            ),
            (true, "http://127.0.0.1", None, "SSRF blocked"),
            (
                true,
                "http://example.invalid",
                Some("Host"),
                "cannot override the destination",
            ),
            (
                true,
                "http://example.invalid",
                Some(":authority"),
                "cannot override the destination",
            ),
        ] {
            let headers =
                header.map(|name| HashMap::from([(name.to_owned(), "unused".to_owned())]));
            let err = call_webhook_impl(url, "POST", &headers, &None, allow_http)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn webhook_allows_public_http_when_enabled() {
        let url = "http://1.1.1.1/notify";
        let request = prepare_webhook_request(url, "POST", &None, &None, true)
            .await
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.url().as_str(), url);
    }

    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn webhook_preserves_https_destination_credentials_and_body() {
        // A public IP literal lets us build the actual outbound request without network I/O.
        let url = "https://1.1.1.1:8443/notify";
        let headers = HashMap::from([("Authorization".to_owned(), "Bearer example".to_owned())]);
        let request =
            prepare_webhook_request(url, "PUT", &Some(headers), &Some("ready".into()), false)
                .await
                .unwrap()
                .build()
                .unwrap();

        assert_eq!(request.url().as_str(), url);
        assert_eq!(request.method(), reqwest::Method::PUT);
        assert_eq!(request.headers()["authorization"], "Bearer example");
        assert!(!request.headers().contains_key("host"));
        assert_eq!(
            request.body().unwrap().as_bytes(),
            Some(b"ready".as_slice())
        );
    }

    fn make_trigger() -> TriggerContext {
        TriggerContext {
            text: "P1 incident in production".to_owned(),
            author: "abc123def456".to_owned(),
            channel_id: "channel-uuid-here".to_owned(),
            timestamp: "1700000000".to_owned(),
            emoji: "fire".to_owned(),
            message_id: "event-id-hex".to_owned(),
            is_reply: false,
            webhook_fields: HashMap::new(),
        }
    }

    #[test]
    fn resolve_trigger_text() {
        let ctx = make_trigger();
        let out = resolve_template("Alert: {{trigger.text}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "Alert: P1 incident in production");
    }

    #[test]
    fn resolve_trigger_author() {
        let ctx = make_trigger();
        let out = resolve_template("By {{trigger.author}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "By abc123def456");
    }

    #[test]
    fn resolve_step_output() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("ask".to_owned(), json!({ "replied": "yes" }));
        let out = resolve_template("Reply: {{steps.ask.output.replied}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Reply: yes");
    }

    #[test]
    fn resolve_unknown_variable_left_literal() {
        let ctx = make_trigger();
        let out = resolve_template("{{unknown.var}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "{{unknown.var}}");
    }

    #[test]
    fn resolve_truncate_filter() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{trigger.text | truncate(5)}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "P1 in");
        assert_eq!(out.chars().count(), 5);
    }

    #[test]
    fn resolve_npub_filter_encodes_hex_pubkey() {
        let mut ctx = make_trigger();
        ctx.author = "e17e5abf7b1dbd363f0ed6fbda2455609727b2555428dea251388c542cd2f03f".to_owned();
        let out = resolve_template("{{trigger.author | npub}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(
            out,
            "npub1u9l940mmrk7nv0cw6maa5fz4vztj0vj42s5dagj38zx9gtxj7qls94fpux"
        );
    }

    #[test]
    fn resolve_truncate_pubkey_is_alias_for_npub() {
        let mut ctx = make_trigger();
        ctx.author = "e17e5abf7b1dbd363f0ed6fbda2455609727b2555428dea251388c542cd2f03f".to_owned();
        let out = resolve_template(
            "{{trigger.author | truncate_pubkey}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            out,
            "npub1u9l940mmrk7nv0cw6maa5fz4vztj0vj42s5dagj38zx9gtxj7qls94fpux"
        );
    }

    #[test]
    fn resolve_no_templates_fast_path() {
        let ctx = make_trigger();
        let out = resolve_template("no templates here", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "no templates here");
    }

    #[test]
    fn resolve_multiple_templates_in_one_string() {
        let ctx = make_trigger();
        let out = resolve_template(
            "{{trigger.author}} said: {{trigger.text}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(out, "abc123def456 said: P1 incident in production");
    }

    #[test]
    fn resolve_webhook_field() {
        let mut ctx = make_trigger();
        ctx.webhook_fields
            .insert("service".to_owned(), "api-gateway".to_owned());
        let out = resolve_template("Service: {{trigger.service}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "Service: api-gateway");
    }

    #[tokio::test]
    async fn condition_true_when_text_contains_p1() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result =
            evaluate_condition("str_contains(trigger_text, \"P1\")", &ctx, &HashMap::new())
                .await
                .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_false_when_text_does_not_contain_p1() {
        let mut ctx = make_trigger();
        ctx.text = "normal message".to_owned();
        let result =
            evaluate_condition("str_contains(trigger_text, \"P1\")", &ctx, &HashMap::new())
                .await
                .unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn condition_trigger_is_reply_selects_top_level_only() {
        // The top-level-only filter from the feature's use case.
        let mut ctx = make_trigger();

        ctx.is_reply = false;
        assert!(
            evaluate_condition("trigger_is_reply == false", &ctx, &HashMap::new())
                .await
                .unwrap(),
            "top-level message should pass the filter"
        );

        ctx.is_reply = true;
        assert!(
            !evaluate_condition("trigger_is_reply == false", &ctx, &HashMap::new())
                .await
                .unwrap(),
            "threaded reply should be filtered out"
        );
    }

    #[test]
    fn resolve_step_templates_carries_reply_in_thread() {
        let ctx = make_trigger();
        let step = Step {
            id: "reply".to_owned(),
            name: None,
            if_expr: None,
            timeout_secs: None,
            action: ActionDef::SendMessage {
                text: "hi {{trigger.author}}".to_owned(),
                channel: None,
                reply_in_thread: true,
            },
        };
        let resolved = resolve_step_templates(&step, &ctx, &HashMap::new()).unwrap();
        match resolved {
            ActionDef::SendMessage {
                text,
                reply_in_thread,
                ..
            } => {
                assert_eq!(text, "hi abc123def456");
                assert!(reply_in_thread, "reply_in_thread must survive resolution");
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[tokio::test]
    async fn condition_or_expression() {
        let ctx = make_trigger(); // text contains "P1"
        let result = evaluate_condition(
            "str_contains(trigger_text, \"P1\") || str_contains(trigger_text, \"SEV1\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_bool() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("request".to_owned(), json!({ "approved": true }));
        let result = evaluate_condition("steps_request_output_approved == true", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_bool_false() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("request".to_owned(), json!({ "approved": false }));
        let result = evaluate_condition("steps_request_output_approved == false", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_invalid_expression_returns_error() {
        let ctx = make_trigger();
        let err = evaluate_condition("this is not valid evalexpr @@@@", &ctx, &HashMap::new())
            .await
            .unwrap_err();
        assert!(matches!(err, WorkflowError::ConditionError(_)));
    }

    #[tokio::test]
    async fn condition_exceeding_max_expr_len_is_rejected() {
        let ctx = make_trigger();
        // Construct an expression that exceeds MAX_EXPR_LEN (4096 bytes).
        let long_expr = "true || ".repeat(625); // 8 * 625 = 5000 bytes
        let err = evaluate_condition(&long_expr, &ctx, &HashMap::new())
            .await
            .unwrap_err();
        match &err {
            WorkflowError::ConditionError(msg) => {
                assert!(
                    msg.contains("exceeds") || msg.contains("limit"),
                    "expected 'exceeds' or 'limit' in error message, got: {msg}"
                );
            }
            other => panic!("expected ConditionError, got: {other:?}"),
        }
    }

    #[test]
    fn parse_duration_hours() {
        assert_eq!(parse_duration_secs("1h").unwrap(), 3600);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
    }

    #[test]
    fn parse_duration_minutes() {
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("30m").unwrap(), 1800);
    }

    #[test]
    fn parse_duration_seconds() {
        assert_eq!(parse_duration_secs("10s").unwrap(), 10);
        assert_eq!(parse_duration_secs("60s").unwrap(), 60);
    }

    #[test]
    fn parse_duration_plain_number() {
        assert_eq!(parse_duration_secs("42").unwrap(), 42);
    }

    #[test]
    fn parse_duration_invalid() {
        assert!(parse_duration_secs("not-a-duration").is_err());
    }

    #[test]
    fn resolve_unclosed_template_emits_literally() {
        // An unclosed `{{` should be emitted literally without panicking.
        let ctx = make_trigger();
        let out = resolve_template("Hello {{trigger.text", &ctx, &HashMap::new()).unwrap();
        // The unclosed `{{` and remaining text are emitted as-is.
        assert!(
            out.contains("{{"),
            "unclosed {{ should appear literally in output"
        );
    }

    #[test]
    fn resolve_empty_template_string() {
        let ctx = make_trigger();
        let out = resolve_template("", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn resolve_template_with_only_literal_text() {
        let ctx = make_trigger();
        let out = resolve_template("no placeholders at all", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "no placeholders at all");
    }

    #[test]
    fn resolve_multiple_different_trigger_fields() {
        let ctx = make_trigger();
        let out = resolve_template(
            "channel={{trigger.channel_id}} ts={{trigger.timestamp}} emoji={{trigger.emoji}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(out, "channel=channel-uuid-here ts=1700000000 emoji=fire");
    }

    #[test]
    fn resolve_trigger_message_id() {
        let ctx = make_trigger();
        let out = resolve_template("msg={{trigger.message_id}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "msg=event-id-hex");
    }

    #[test]
    fn resolve_step_output_boolean_value() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("gate".to_owned(), json!({ "approved": true }));
        let out =
            resolve_template("Approved: {{steps.gate.output.approved}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Approved: true");
    }

    #[test]
    fn resolve_step_output_number_value() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("count".to_owned(), json!({ "total": 42 }));
        let out = resolve_template("Total: {{steps.count.output.total}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Total: 42");
    }

    #[test]
    fn resolve_step_output_null_value_is_empty_string() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("step".to_owned(), json!({ "val": null }));
        let out = resolve_template("Val: {{steps.step.output.val}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "Val: ");
    }

    #[test]
    fn resolve_unknown_step_id_left_literal() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{steps.nonexistent.output.field}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "{{steps.nonexistent.output.field}}");
    }

    #[test]
    fn resolve_step_output_missing_field_left_literal() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("step".to_owned(), json!({ "other": "value" }));
        let out = resolve_template("{{steps.step.output.missing}}", &ctx, &outputs).unwrap();
        assert_eq!(out, "{{steps.step.output.missing}}");
    }

    #[test]
    fn resolve_truncate_zero_chars() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{trigger.text | truncate(0)}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn resolve_truncate_longer_than_string() {
        let ctx = make_trigger(); // text = "P1 incident in production" (25 chars)
        let out =
            resolve_template("{{trigger.text | truncate(1000)}}", &ctx, &HashMap::new()).unwrap();
        // Truncating to more than the string length returns the full string.
        assert_eq!(out, "P1 incident in production");
    }

    #[test]
    fn resolve_pubkey_filter_non_pubkey_passes_through() {
        // Values that are not valid hex pubkeys are returned unchanged.
        let mut ctx = make_trigger();
        ctx.author = "short".to_owned();
        let out = resolve_template(
            "{{trigger.author | truncate_pubkey}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(out, "short");
    }

    #[test]
    fn resolve_npub_filter_passes_npub_through() {
        // Already-encoded npubs are not valid hex, so they pass through intact.
        let mut ctx = make_trigger();
        ctx.author = "npub1u9l940mmrk7nv0cw6maa5fz4vztj0vj42s5dagj38zx9gtxj7qls94fpux".to_owned();
        let out = resolve_template("{{trigger.author | npub}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, ctx.author);
    }

    #[test]
    fn resolve_unknown_filter_returns_error() {
        let ctx = make_trigger();
        let err = resolve_template(
            "{{trigger.text | nonexistent_filter}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(matches!(err, WorkflowError::TemplateError(_)));
    }

    #[test]
    fn resolve_truncate_invalid_number_returns_error() {
        let ctx = make_trigger();
        let err = resolve_template("{{trigger.text | truncate(abc)}}", &ctx, &HashMap::new())
            .unwrap_err();
        assert!(matches!(err, WorkflowError::TemplateError(_)));
    }

    #[test]
    fn resolve_date_filter_defaults_to_utc_iso_date() {
        let ctx = make_trigger(); // timestamp = 1700000000 (2023-11-14T22:13:20Z)
        let out = resolve_template(
            "Daily thread — {{trigger.timestamp | date}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(out, "Daily thread — 2023-11-14");
    }

    #[test]
    fn resolve_date_filter_supports_custom_unquoted_and_quoted_formats() {
        // 2024-01-05T12:00:00Z (Friday, single-digit day tests %-d)
        let mut ctx = make_trigger();
        ctx.timestamp = "1704456000".to_owned();

        let unquoted = resolve_template(
            "{{trigger.timestamp | date(%B %-d, %Y)}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(unquoted, "January 5, 2024");

        let double_quoted = resolve_template(
            "{{trigger.timestamp | date(\"%a, %b %-d, %Y\")}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(double_quoted, "Fri, Jan 5, 2024");

        let single_quoted = resolve_template(
            "{{trigger.timestamp | date('%Y-%m-%d %H:%M UTC')}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(single_quoted, "2024-01-05 12:00 UTC");

        // Pipe characters inside the format string must be preserved because
        // template expressions split only on the first `|`.
        let with_pipe = resolve_template(
            "{{trigger.timestamp | date(\"%Y-%m-%d | %H:%M UTC\")}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(with_pipe, "2024-01-05 | 12:00 UTC");

        // Parentheses inside the format string and compact spacing around `|` work too.
        let with_parens = resolve_template(
            "{{trigger.timestamp|date(\"%Y-%m-%d (%a)\")}}",
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(with_parens, "2024-01-05 (Fri)");
    }

    #[test]
    fn resolve_date_filter_handles_epoch_negative_whitespace_and_other_variables() {
        let mut ctx = make_trigger();
        ctx.timestamp = "0".to_owned();
        assert_eq!(
            resolve_template("{{trigger.timestamp | date}}", &ctx, &HashMap::new()).unwrap(),
            "1970-01-01"
        );

        ctx.timestamp = "-86400".to_owned();
        assert_eq!(
            resolve_template("{{trigger.timestamp | date}}", &ctx, &HashMap::new()).unwrap(),
            "1969-12-31"
        );

        ctx.timestamp = " 1700000000 ".to_owned();
        assert_eq!(
            resolve_template("{{trigger.timestamp | date}}", &ctx, &HashMap::new()).unwrap(),
            "2023-11-14"
        );

        ctx.webhook_fields
            .insert("deployed_at".to_owned(), "1704456000".to_owned());
        let mut outputs = HashMap::new();
        outputs.insert("fetch".to_owned(), json!({ "created_at": 1700000000 }));
        let out = resolve_template(
            "deploy={{trigger.deployed_at | date}} fetch={{steps.fetch.output.created_at | date}}",
            &ctx,
            &outputs,
        )
        .unwrap();
        assert_eq!(out, "deploy=2024-01-05 fetch=2023-11-14");
    }

    #[test]
    fn resolve_date_filter_rejects_invalid_timestamps_without_leaking_value() {
        let mut ctx = make_trigger();
        ctx.text = "top-secret-channel-message".to_owned();

        let err = resolve_template("{{trigger.text | date}}", &ctx, &HashMap::new()).unwrap_err();
        assert!(matches!(err, WorkflowError::TemplateError(_)));
        assert!(
            !err.to_string().contains("top-secret-channel-message"),
            "error display must not echo raw variable value: {err}"
        );
        assert!(
            !err.log_text().contains("top-secret-channel-message"),
            "error log_text must not echo raw variable value: {}",
            err.log_text()
        );

        ctx.timestamp = String::new();
        let empty_err =
            resolve_template("{{trigger.timestamp | date}}", &ctx, &HashMap::new()).unwrap_err();
        assert!(matches!(empty_err, WorkflowError::TemplateError(_)));

        ctx.timestamp = i64::MAX.to_string();
        let range_err =
            resolve_template("{{trigger.timestamp | date}}", &ctx, &HashMap::new()).unwrap_err();
        assert!(matches!(range_err, WorkflowError::TemplateError(_)));
        assert!(!range_err.log_text().contains(&i64::MAX.to_string()));
    }

    #[test]
    fn resolve_date_filter_validates_format_string_without_panicking() {
        let ctx = make_trigger();

        for invalid in [
            "{{trigger.timestamp | date()}}",
            "{{trigger.timestamp | date(   )}}",
            "{{trigger.timestamp | date(\"\")}}",
            "{{trigger.timestamp | date('')}}",
            "{{trigger.timestamp | date(%Q)}}",
            "{{trigger.timestamp | date(%Y-%m-%)}}",
        ] {
            let err = resolve_template(invalid, &ctx, &HashMap::new()).unwrap_err();
            assert!(
                matches!(err, WorkflowError::TemplateError(_)),
                "expected TemplateError for {invalid}, got {err:?}"
            );
        }

        // Exact boundary of MAX_DATE_FORMAT_LEN succeeds; one byte over fails.
        let max_fmt = "a".repeat(MAX_DATE_FORMAT_LEN);
        let ok = resolve_template(
            &format!("{{{{trigger.timestamp | date({max_fmt})}}}}"),
            &ctx,
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(ok, max_fmt);

        let too_long_fmt = "a".repeat(MAX_DATE_FORMAT_LEN + 1);
        let err = resolve_template(
            &format!("{{{{trigger.timestamp | date({too_long_fmt})}}}}"),
            &ctx,
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(matches!(err, WorkflowError::TemplateError(_)));
    }

    #[test]
    fn scheduled_workflow_step_resolves_date_template_end_to_end() {
        let yaml = r#"
name: Daily Standup
trigger:
  on: schedule
  cron: "0 9 * * Mon-Fri"
steps:
  - id: post
    action: send_message
    text: "Daily Standup ({{trigger.timestamp | date}}) — {{trigger.timestamp | date('%A, %B %-d')}}"
"#;
        let (def, _) = crate::WorkflowEngine::parse_yaml(yaml).expect("parse scheduled workflow");
        let trigger = TriggerContext {
            channel_id: "00000000-0000-0000-0000-000000000001".to_owned(),
            timestamp: "1704456000".to_owned(), // 2024-01-05T12:00:00Z
            ..Default::default()
        };
        let resolved = resolve_step_templates(&def.steps[0], &trigger, &HashMap::new())
            .expect("resolve date filter in scheduled workflow step");
        match resolved {
            ActionDef::SendMessage { text, .. } => {
                assert_eq!(text, "Daily Standup (2024-01-05) — Friday, January 5");
            }
            other => panic!("expected SendMessage, got {other:?}"),
        }
    }

    #[test]
    fn resolve_adjacent_templates_no_separator() {
        let ctx = make_trigger();
        let out =
            resolve_template("{{trigger.author}}{{trigger.emoji}}", &ctx, &HashMap::new()).unwrap();
        assert_eq!(out, "abc123def456fire");
    }

    #[tokio::test]
    async fn condition_and_expression_both_true() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_contains(trigger_text, \"P1\") && str_contains(trigger_text, \"production\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_and_expression_one_false() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_contains(trigger_text, \"P1\") && str_contains(trigger_text, \"staging\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn condition_not_expression() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result =
            evaluate_condition("!str_contains(trigger_text, \"P2\")", &ctx, &HashMap::new())
                .await
                .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_starts_with() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_starts_with(trigger_text, \"P1\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_ends_with() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "str_ends_with(trigger_text, \"production\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_len() {
        let ctx = make_trigger(); // text = "P1 incident in production" (25 chars)
        let result = evaluate_condition("str_len(trigger_text) > 10", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_str_len_exact() {
        let mut ctx = make_trigger();
        ctx.text = "hello".to_owned(); // exactly 5 chars
        let result = evaluate_condition("str_len(trigger_text) == 5", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_emoji_field() {
        let ctx = make_trigger(); // emoji = "fire"
        let result = evaluate_condition("trigger_emoji == \"fire\"", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_author_field() {
        let ctx = make_trigger(); // author = "abc123def456"
        let result = evaluate_condition(
            "str_starts_with(trigger_author, \"abc\")",
            &ctx,
            &HashMap::new(),
        )
        .await
        .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_webhook_field_registered() {
        let mut ctx = make_trigger();
        ctx.webhook_fields
            .insert("severity".to_owned(), "critical".to_owned());
        let result = evaluate_condition("trigger_severity == \"critical\"", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_string_comparison() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("fetch".to_owned(), json!({ "status": "ok" }));
        let result = evaluate_condition("steps_fetch_output_status == \"ok\"", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_step_output_integer_comparison() {
        let ctx = make_trigger();
        let mut outputs = HashMap::new();
        outputs.insert("count".to_owned(), json!({ "n": 5 }));
        let result = evaluate_condition("steps_count_output_n >= 5", &ctx, &outputs)
            .await
            .unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_complex_nested_boolean() {
        let ctx = make_trigger(); // text = "P1 incident in production"
        let result = evaluate_condition(
            "(str_contains(trigger_text, \"P1\") || str_contains(trigger_text, \"P2\")) && str_contains(trigger_text, \"production\")",
            &ctx,
            &HashMap::new(),
        )
        .await.unwrap();
        assert!(result);
    }

    #[tokio::test]
    async fn condition_false_literal() {
        let ctx = make_trigger();
        let result = evaluate_condition("false", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(!result);
    }

    #[tokio::test]
    async fn condition_true_literal() {
        let ctx = make_trigger();
        let result = evaluate_condition("true", &ctx, &HashMap::new())
            .await
            .unwrap();
        assert!(result);
    }

    #[test]
    fn trigger_context_get_field_known_fields() {
        let ctx = make_trigger();
        assert_eq!(ctx.get_field("text"), Some("P1 incident in production"));
        assert_eq!(ctx.get_field("author"), Some("abc123def456"));
        assert_eq!(ctx.get_field("channel_id"), Some("channel-uuid-here"));
        assert_eq!(ctx.get_field("timestamp"), Some("1700000000"));
        assert_eq!(ctx.get_field("emoji"), Some("fire"));
        assert_eq!(ctx.get_field("message_id"), Some("event-id-hex"));
    }

    #[test]
    fn trigger_context_get_field_unknown_returns_none() {
        let ctx = make_trigger();
        assert!(ctx.get_field("nonexistent").is_none());
        assert!(ctx.get_field("").is_none());
    }

    #[test]
    fn trigger_context_get_field_webhook_field() {
        let mut ctx = make_trigger();
        ctx.webhook_fields
            .insert("repo".to_owned(), "buzz".to_owned());
        assert_eq!(ctx.get_field("repo"), Some("buzz"));
    }

    #[test]
    fn trigger_context_default_has_empty_fields() {
        let ctx = TriggerContext::default();
        assert_eq!(ctx.text, "");
        assert_eq!(ctx.author, "");
        assert_eq!(ctx.channel_id, "");
        assert_eq!(ctx.timestamp, "");
        assert_eq!(ctx.emoji, "");
        assert_eq!(ctx.message_id, "");
        assert!(ctx.webhook_fields.is_empty());
    }

    #[test]
    fn send_message_uses_bound_workflow_channel_by_default() {
        let workflow_channel_id = Uuid::new_v4();
        let resolved = resolve_send_message_channel(None, "", Some(workflow_channel_id))
            .expect("bound channel should be used");
        assert_eq!(resolved, workflow_channel_id.to_string());
    }

    #[test]
    fn send_message_rejects_cross_channel_override_for_bound_workflow() {
        let workflow_channel_id = Uuid::new_v4();
        let other_channel_id = Uuid::new_v4();
        let err = resolve_send_message_channel(
            Some(&other_channel_id.to_string()),
            "",
            Some(workflow_channel_id),
        )
        .unwrap_err();
        assert!(matches!(err, WorkflowError::InvalidDefinition(_)));
        assert!(
            err.to_string().contains("channel override must match"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn send_message_canonicalizes_valid_explicit_override_for_global_workflow() {
        let override_channel_id = Uuid::new_v4();
        let resolved =
            resolve_send_message_channel(Some(&override_channel_id.to_string()), "", None)
                .expect("override should be accepted");
        assert_eq!(resolved, override_channel_id.to_string());
    }
    fn def_with_steps(steps: &str) -> WorkflowDef {
        crate::WorkflowEngine::parse_yaml(&format!(
            "name: eligibility\ntrigger:\n  on: message_posted\nsteps:\n{steps}"
        ))
        .expect("parse definition")
        .0
    }

    #[test]
    fn only_send_message_and_delay_definitions_may_direct_agents() {
        let send = "  - id: send\n    action: send_message\n    text: '@Agent go'\n";
        let delay = "  - id: wait\n    action: delay\n    duration: 1m\n";
        assert!(definition_may_direct_agents(&def_with_steps(&format!(
            "{send}{delay}"
        ))));

        // A webhook response can choose fixed text through `if:` without
        // contributing any rendered characters; the whole definition is out.
        let webhook_selects_text = format!(
            "  - id: hook\n    action: call_webhook\n    url: https://example.com/x\n\
             {send}    if: steps.hook.output.status == 200\n"
        );
        assert!(!definition_may_direct_agents(&def_with_steps(
            &webhook_selects_text
        )));

        for other in [
            "  - id: approve\n    action: request_approval\n    from: '@manager'\n    message: ok?\n",
            "  - id: react\n    action: add_reaction\n    emoji: eyes\n",
            "  - id: dm\n    action: send_dm\n    to: '{{trigger.author}}'\n    text: hi\n",
            "  - id: topic\n    action: set_channel_topic\n    topic: hi\n",
        ] {
            assert!(
                !definition_may_direct_agents(&def_with_steps(&format!("{send}{other}"))),
                "{other}"
            );
        }
    }

    #[test]
    fn owner_mode_lists_every_withheld_reason_in_order() {
        use AgentMentions::{Any, Owner};
        assert!(agent_mentions_withheld_reasons(Any, false, false, true).is_empty());
        assert!(agent_mentions_withheld_reasons(Owner, true, true, false).is_empty());
        assert_eq!(
            agent_mentions_withheld_reasons(Owner, false, true, false),
            ["cause"]
        );
        assert_eq!(
            agent_mentions_withheld_reasons(Owner, true, false, false),
            ["steps"]
        );
        assert_eq!(
            agent_mentions_withheld_reasons(Owner, true, true, true),
            ["resumed"]
        );
        assert_eq!(
            agent_mentions_withheld_reasons(Owner, false, false, true),
            ["cause", "steps", "resumed"]
        );
    }

    #[test]
    fn only_owner_and_timer_causes_may_direct_agents() {
        let owner = vec![1u8; 32];
        let other = vec![2u8; 32];
        assert!(cause_may_direct_agents(Some(&RunCause::Schedule), &owner));
        assert!(cause_may_direct_agents(
            Some(&RunCause::Event(owner.clone())),
            &owner
        ));
        assert!(cause_may_direct_agents(
            Some(&RunCause::Manual(owner.clone())),
            &owner
        ));
        assert!(!cause_may_direct_agents(
            Some(&RunCause::Event(other.clone())),
            &owner
        ));
        assert!(!cause_may_direct_agents(
            Some(&RunCause::Manual(other)),
            &owner
        ));
        assert!(!cause_may_direct_agents(Some(&RunCause::Webhook), &owner));
        assert!(
            !cause_may_direct_agents(None, &owner),
            "legacy runs have no cause"
        );
    }
}
