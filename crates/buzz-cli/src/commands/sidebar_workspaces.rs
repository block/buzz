//! The unified sidebar layout (kind:30078, d=`channel-workspaces`): sections
//! ("workspaces"), the conversations filed in them, and the order of every
//! sidebar group, in one NIP-44 encrypted record.
//!
//! A port of Buzz Desktop's `sidebar-preferences.ts`, `sidebar-registers.ts`
//! (its workspace branch), `sidebar-edits.ts` and `identity.rs`
//! (`validate_sidebar_payload`). The record has no register tree: an edit
//! rebuilds it, tracks which leaves came from the legacy `channel-sections`
//! document (`removedSections`, `unfiled`, `unifiedOnly`) so an older client
//! cannot resurrect a removed leaf, and may store filings compactly
//! (`filings`, `packedUnfiled`) to fit the 128 KiB plaintext budget. Desktop
//! refuses to sign a record with any other key, so none is ever emitted.
//!
//! Where the TypeScript leaves a choice open, the TypeScript behaviour is
//! followed. The Rust below differs from it in three ways:
//! - Sections that tie on `order` sort by code unit, where desktop uses
//!   `localeCompare` when reading.
//! - The legacy Solo recipe record desktop also merges in is not read, so
//!   [`import_fallback`] imports only `channel-sections`.
//! - A record that no longer fits is never rewritten with `legacyImportClosed`
//!   (desktop's last resort): closing is only safe with every legacy head read.

use std::collections::{BTreeMap, HashSet};

use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};

use super::sidebar_doc::{Projection, Section};

pub(crate) const MAX_WORKSPACES: usize = 200;
pub(crate) const MAX_ASSIGNMENTS: usize = 2_000;
/// Plaintext budget shared with desktop's signer.
pub(crate) const MAX_PLAINTEXT_BYTES: usize = 128 * 1024;
const MAX_LEGACY_SECTIONS: usize = 100;
const MAX_LEGACY_ASSIGNMENTS: usize = 1_000;
const PAGES: &str = "pages";
/// Home groups desktop keeps in `sectionOrder`, with `pages`.
const HOME_KEYS: [&str; 5] = ["starred", "solo", "channels", "forums", "dms"];
const GROUP_PREFIX: &str = "group:";

const KEYS: [&str; 11] = [
    "version",
    "sections",
    "assignments",
    "filings",
    "sectionOrder",
    "legacyTemplates",
    "removedSections",
    "unfiled",
    "packedUnfiled",
    "unifiedOnly",
    "legacyImportClosed",
];

/// One section of the layout.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Workspace {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub order: f64,
}

/// The legacy `channel-sections` projection a first import and a catch-up read.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Legacy {
    pub sections: Vec<Workspace>,
    pub assignments: BTreeMap<String, String>,
}

/// A decoded `channel-workspaces` record, as stored (not yet projected).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Record {
    pub sections: Vec<Workspace>,
    pub assignments: BTreeMap<String, String>,
    pub section_order: Vec<String>,
    pub legacy_templates: Option<BTreeMap<String, String>>,
    pub removed_sections: Vec<String>,
    pub unfiled: Vec<String>,
    pub unified_only: Option<String>,
    pub legacy_import_closed: bool,
}

#[derive(Debug, Default)]
struct Origins {
    sections: HashSet<String>,
    assignments: HashSet<String>,
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn valid_text(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && utf16_len(s) <= max
}

fn text(value: &Value, max: usize) -> Result<&str, String> {
    value
        .as_str()
        .filter(|s| valid_text(s, max))
        .ok_or_else(|| "Invalid sidebar preference text".to_string())
}

fn by_code_unit(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn is_hex_conversation_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

/// `~` plus base64 of the 32 bytes of a hex conversation id; a literal leading
/// `~` is doubled.
fn pack_id(id: &str) -> String {
    if let Some(bytes) = is_hex_conversation_id(id)
        .then(|| hex::decode(id).ok())
        .flatten()
    {
        return format!("~{}", B64.encode(bytes));
    }
    if id.starts_with('~') {
        return format!("~{id}");
    }
    id.to_string()
}

fn unpack_id(id: &str) -> Result<String, String> {
    let invalid = || "Invalid compact workspace filing".to_string();
    if let Some(escaped) = id.strip_prefix("~~") {
        return Ok(format!("~{escaped}"));
    }
    if !id.starts_with('~') && !is_hex_conversation_id(id) {
        return Ok(id.to_string());
    }
    let packed = id.strip_prefix('~').ok_or_else(invalid)?;
    if packed.len() != 43 {
        return Err(invalid());
    }
    let bytes = B64.decode(packed).map_err(|_| invalid())?;
    if bytes.len() != 32 || B64.encode(&bytes) != packed {
        return Err(invalid());
    }
    Ok(hex::encode(bytes))
}

fn tombstones(value: Option<&Value>) -> Result<Vec<String>, String> {
    let invalid = || "Invalid workspace removal markers".to_string();
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let list = value.as_array().ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    list.iter()
        .map(|id| {
            let id = text(id, 256).map_err(|_| invalid())?;
            if id == "__proto__" || !seen.insert(id) {
                return Err(invalid());
            }
            Ok(id.to_string())
        })
        .collect()
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

fn valid_section_order(order: &[String]) -> bool {
    let mut seen = HashSet::new();
    order.len() <= MAX_WORKSPACES + HOME_KEYS.len() + 1
        && order.iter().all(|key| {
            seen.insert(key.as_str())
                && (key == PAGES
                    || HOME_KEYS.contains(&key.as_str())
                    || key.strip_prefix(GROUP_PREFIX).is_some_and(|id| {
                        !id.trim().is_empty() && key.encode_utf16().count() <= 262
                    }))
        })
}

/// Sidebar group keys in display order: `pages`, `solo` and `starred` lead,
/// then the sections, then the other home groups, with `order` (a saved
/// `sectionOrder`) applied and workspaces new since it was saved placed after
/// the existing ones.
fn display_order(sections: &[Workspace], saved: &[String]) -> Vec<String> {
    let mut sorted: Vec<&Workspace> = sections.iter().collect();
    sorted.sort_by(|a, b| {
        a.order
            .total_cmp(&b.order)
            .then_with(|| by_code_unit(&a.id, &b.id))
    });
    let groups = sorted.iter().map(|s| format!("{GROUP_PREFIX}{}", s.id));
    let defaults: Vec<String> = [PAGES.to_string(), "solo".into(), "starred".into()]
        .into_iter()
        .chain(groups)
        .chain(["channels".into(), "dms".into()])
        .collect();
    if saved.is_empty() {
        return defaults;
    }
    let mut available: HashSet<&str> = defaults.iter().map(String::as_str).collect();
    let mut order: Vec<String> = saved
        .iter()
        .filter(|key| available.remove(key.as_str()))
        .cloned()
        .collect();
    if available.remove("starred") {
        order.insert(0, "starred".into());
    }
    if available.remove(PAGES) {
        order.insert(0, PAGES.into());
    }
    let added: Vec<String> = defaults
        .iter()
        .filter(|key| key.starts_with(GROUP_PREFIX) && available.contains(key.as_str()))
        .cloned()
        .collect();
    let last_group = order.iter().rposition(|key| key.starts_with(GROUP_PREFIX));
    let at = match last_group {
        Some(index) => index + 1,
        None => order
            .iter()
            .position(|key| key == "starred")
            .map_or(0, |index| index + 1),
    };
    order.splice(at..at, added);
    order.extend(
        ["solo", "channels", "dms"]
            .into_iter()
            .filter(|key| available.contains(key))
            .map(String::from),
    );
    order
}

fn workspace_origin_keys(
    sections: &[Workspace],
    assignments: &BTreeMap<String, String>,
) -> (Vec<String>, Vec<String>) {
    let mut ids: Vec<String> = sections.iter().map(|s| s.id.clone()).collect();
    ids.sort_by(|a, b| by_code_unit(a, b));
    let mut keys: Vec<String> = assignments.keys().cloned().collect();
    keys.sort_by(|a, b| by_code_unit(a, b));
    (ids, keys)
}

fn fits(value: &Value) -> bool {
    serde_json::to_string(value).is_ok_and(|json| json.len() <= MAX_PLAINTEXT_BYTES)
}

impl Record {
    /// `expandWorkspaceRecord` followed by the read-time validation of
    /// `projectSidebarPreferences`, keeping the record as stored.
    pub(crate) fn from_json(value: &Value) -> Result<Record, String> {
        let invalid = || "Invalid sidebar preferences".to_string();
        let data = value.as_object().ok_or_else(invalid)?;
        if data.keys().any(|key| !KEYS.contains(&key.as_str())) {
            return Err("Unsupported sidebar groups".into());
        }
        if data.get("version").and_then(Value::as_f64) != Some(1.0) {
            return Err("Unsupported sidebar groups".into());
        }
        let raw_sections = data
            .get("sections")
            .and_then(Value::as_array)
            .filter(|sections| sections.len() <= MAX_WORKSPACES)
            .ok_or_else(|| "Unsupported sidebar groups".to_string())?;
        let mut sections = Vec::with_capacity(raw_sections.len());
        let mut ids = HashSet::new();
        for raw in raw_sections {
            let entry = raw.as_object().ok_or_else(invalid)?;
            let id = text(entry.get("id").unwrap_or(&Value::Null), 256)?;
            let order = entry
                .get("order")
                .and_then(Value::as_f64)
                .filter(|order| order.is_finite());
            let (true, Some(order)) = (ids.insert(id), order) else {
                return Err("Invalid sidebar group order".into());
            };
            let icon = match entry.get("icon") {
                None => None,
                Some(icon) => Some(text(icon, 128)?.to_string()),
            };
            sections.push(Workspace {
                id: id.to_string(),
                name: text(entry.get("name").unwrap_or(&Value::Null), 256)?.to_string(),
                icon,
                order,
            });
        }

        let mut unfiled = tombstones(data.get("unfiled"))?;
        let assignments = match data.get("filings") {
            None => {
                if data.contains_key("packedUnfiled") {
                    return Err("Invalid compact workspace removal markers".into());
                }
                let entries = data
                    .get("assignments")
                    .and_then(Value::as_object)
                    .ok_or_else(invalid)?;
                if entries.len() > MAX_ASSIGNMENTS {
                    return Err("Sidebar assignment budget exceeded".into());
                }
                entries
                    .iter()
                    .map(|(id, section)| {
                        Ok((
                            text(&json!(id), 256)?.to_string(),
                            text(section, 256)?.to_string(),
                        ))
                    })
                    .collect::<Result<BTreeMap<_, _>, String>>()?
            }
            Some(filings) => {
                if data.contains_key("assignments") {
                    return Err("Invalid compact workspace filings".into());
                }
                if let Some(packed) = data.get("packedUnfiled") {
                    if data.contains_key("unfiled") {
                        return Err("Invalid compact workspace removal markers".into());
                    }
                    let list = packed
                        .as_array()
                        .ok_or_else(|| "Invalid compact workspace removal markers".to_string())?;
                    let unpacked = list
                        .iter()
                        .map(|id| Ok(json!(unpack_id(text(id, 257)?)?)))
                        .collect::<Result<Vec<_>, String>>()?;
                    unfiled = tombstones(Some(&Value::Array(unpacked)))?;
                }
                let bad = || "Invalid compact workspace filings".to_string();
                let entries = filings.as_object().ok_or_else(bad)?;
                if entries.len() > MAX_WORKSPACES {
                    return Err(bad());
                }
                let mut assignments = BTreeMap::new();
                for (section, rows) in entries {
                    text(&json!(section), 256)?;
                    let rows = rows
                        .as_array()
                        .filter(|rows| !rows.is_empty())
                        .ok_or_else(bad)?;
                    if !ids.contains(section.as_str()) {
                        return Err(bad());
                    }
                    for row in rows {
                        let id = unpack_id(text(row, 257)?)?;
                        text(&json!(id), 256)?;
                        if id == "__proto__"
                            || assignments.contains_key(&id)
                            || assignments.len() >= MAX_ASSIGNMENTS
                        {
                            return Err(bad());
                        }
                        assignments.insert(id, section.clone());
                    }
                }
                assignments
            }
        };

        let section_order = data
            .get("sectionOrder")
            .and_then(Value::as_array)
            .and_then(|order| {
                order
                    .iter()
                    .map(|key| key.as_str().map(String::from))
                    .collect::<Option<Vec<_>>>()
            })
            .filter(|order| valid_section_order(order))
            .ok_or_else(|| "Invalid workspace section order".to_string())?;
        let removed_sections = tombstones(data.get("removedSections"))?;

        let legacy_templates = match data.get("legacyTemplates") {
            None => None,
            Some(templates) => {
                let bad = || "Invalid workspace template references".to_string();
                let templates = templates.as_object().ok_or_else(bad)?;
                let valid = |id: &String, template: &Value| {
                    !id.trim().is_empty()
                        && utf16_len(id) <= 256
                        && template.as_str().is_some_and(|template| {
                            (1..=128).contains(&template.len())
                                && template
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                        })
                };
                if templates.len() > MAX_WORKSPACES || templates.iter().any(|(id, t)| !valid(id, t))
                {
                    return Err(bad());
                }
                Some(
                    templates
                        .iter()
                        .map(|(id, template)| {
                            (
                                id.clone(),
                                template.as_str().unwrap_or_default().to_string(),
                            )
                        })
                        .collect(),
                )
            }
        };

        let legacy_import_closed = match data.get("legacyImportClosed") {
            None => false,
            Some(closed) => {
                let tombstoned = ["removedSections", "unfiled", "packedUnfiled", "unifiedOnly"]
                    .iter()
                    .any(|key| data.contains_key(*key));
                if closed.as_bool() != Some(true) || tombstoned {
                    return Err("Invalid workspace legacy import state".into());
                }
                true
            }
        };
        let unified_only = match data.get("unifiedOnly") {
            None => None,
            Some(bits) => Some(
                bits.as_str()
                    .ok_or_else(|| "Invalid workspace provenance".to_string())?
                    .to_string(),
            ),
        };
        let record = Record {
            sections,
            assignments,
            section_order,
            legacy_templates,
            removed_sections,
            unfiled,
            unified_only,
            legacy_import_closed,
        };
        record.origins()?;
        Ok(record)
    }

    /// `workspaceUnifiedOnly`: the leaves the unified sidebar is known to have
    /// created, from the provenance bitmap.
    fn origins(&self) -> Result<Origins, String> {
        let mut origins = Origins::default();
        let Some(encoded) = &self.unified_only else {
            return Ok(origins);
        };
        let invalid = || "Invalid workspace provenance".to_string();
        let (sections, assignments) = workspace_origin_keys(&self.sections, &self.assignments);
        let size = sections.len() + assignments.len();
        let byte_count = size.div_ceil(8);
        if encoded.len() != (byte_count * 4).div_ceil(3) {
            return Err(invalid());
        }
        let bytes = B64.decode(encoded).map_err(|_| invalid())?;
        if bytes.len() != byte_count
            || (size % 8 != 0 && bytes.last().is_some_and(|last| last >> (size % 8) != 0))
            || B64.encode(&bytes) != *encoded
        {
            return Err(invalid());
        }
        let has = |index: usize| bytes[index >> 3] & (1 << (index % 8)) != 0;
        for (index, id) in sections.iter().enumerate() {
            if has(index) {
                origins.sections.insert(id.clone());
            }
        }
        for (index, id) in assignments.iter().enumerate() {
            if has(sections.len() + index) {
                origins.assignments.insert(id.clone());
            }
        }
        Ok(origins)
    }

    /// `projectWorkspaceGroups`: sections by `(order, id)`, filings into live
    /// sections only, templates of live sections only.
    fn groups(&self) -> Record {
        let mut sections = self.sections.clone();
        sections.sort_by(|a, b| {
            a.order
                .total_cmp(&b.order)
                .then_with(|| by_code_unit(&a.id, &b.id))
        });
        let live: HashSet<&str> = sections.iter().map(|s| s.id.as_str()).collect();
        Record {
            assignments: self
                .assignments
                .iter()
                .filter(|(_, section)| live.contains(section.as_str()))
                .map(|(id, section)| (id.clone(), section.clone()))
                .collect(),
            legacy_templates: self.legacy_templates.as_ref().map(|templates| {
                templates
                    .iter()
                    .filter(|(id, _)| live.contains(id.as_str()))
                    .map(|(id, template)| (id.clone(), template.clone()))
                    .collect()
            }),
            section_order: self.section_order.clone(),
            sections,
            ..Record::default()
        }
    }

    /// What every client renders: sections in sidebar order, filings into them.
    pub(crate) fn projection(&self) -> (Projection, Vec<String>) {
        let groups = self.groups();
        let order = display_order(&groups.sections, &groups.section_order);
        let mut sections: Vec<Section> = order
            .iter()
            .filter_map(|key| key.strip_prefix(GROUP_PREFIX))
            .filter_map(|id| groups.sections.iter().find(|s| s.id == id))
            .enumerate()
            .map(|(order, s)| Section {
                id: s.id.clone(),
                name: s.name.clone(),
                icon: s.icon.clone(),
                order,
            })
            .collect();
        sections.truncate(MAX_WORKSPACES);
        (
            Projection {
                sections,
                assignments: groups.assignments,
            },
            order,
        )
    }

    /// `project` on a draft: desktop rejects a record over the live caps.
    pub(crate) fn within_limits(&self) -> bool {
        self.sections.len() <= MAX_WORKSPACES && self.assignments.len() <= MAX_ASSIGNMENTS
    }

    fn layout_json(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("version".into(), json!(1));
        out.insert(
            "sections".into(),
            Value::Array(
                self.sections
                    .iter()
                    .map(|s| {
                        let mut entry =
                            json!({"id": s.id, "name": s.name, "order": number(s.order)});
                        if let Some(icon) = &s.icon {
                            entry["icon"] = json!(icon);
                        }
                        entry
                    })
                    .collect(),
            ),
        );
        out.insert("sectionOrder".into(), json!(self.section_order));
        if let Some(templates) = &self.legacy_templates {
            out.insert("legacyTemplates".into(), json!(templates));
        }
        if !self.removed_sections.is_empty() {
            out.insert("removedSections".into(), json!(self.removed_sections));
        }
        if let Some(bits) = &self.unified_only {
            out.insert("unifiedOnly".into(), json!(bits));
        }
        if self.legacy_import_closed {
            out.insert("legacyImportClosed".into(), json!(true));
        }
        out
    }

    /// `compactWorkspaceRecord`: the record as is when it fits, else filings
    /// grouped by section with conversation ids packed, and finally the
    /// `unfiled` markers packed too when that is shorter.
    fn compact_json(&self) -> Value {
        let mut plain = self.layout_json();
        plain.insert("assignments".into(), json!(self.assignments));
        if !self.unfiled.is_empty() {
            plain.insert("unfiled".into(), json!(self.unfiled));
        }
        let plain = Value::Object(plain);
        if fits(&plain) {
            return plain;
        }
        let mut filings: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (id, section) in &self.assignments {
            filings.entry(section).or_default().push(pack_id(id));
        }
        let mut compact = self.layout_json();
        compact.insert("filings".into(), json!(filings));
        if self.unfiled.is_empty() {
            return Value::Object(compact);
        }
        compact.insert("unfiled".into(), json!(self.unfiled));
        if fits(&Value::Object(compact.clone())) {
            return Value::Object(compact);
        }
        let packed: Vec<String> = self.unfiled.iter().map(|id| pack_id(id)).collect();
        if json!(packed).to_string().encode_utf16().count()
            >= json!(self.unfiled).to_string().encode_utf16().count()
        {
            return Value::Object(compact);
        }
        compact.remove("unfiled");
        compact.insert("packedUnfiled".into(), json!(packed));
        Value::Object(compact)
    }
}

/// `workspaceBaseRecord`: the layout a first workspaces record starts from.
pub(crate) fn base_record(legacy: &Legacy) -> Record {
    Record {
        sections: legacy.sections.clone(),
        assignments: legacy.assignments.clone(),
        ..Record::default()
    }
    .groups()
}

/// The legacy projection as desktop admits it: bounded, with valid text.
pub(crate) fn legacy_from_projection(projection: &Projection) -> Result<Legacy, String> {
    let sections: Vec<Workspace> = projection
        .sections
        .iter()
        .map(|s| Workspace {
            id: s.id.clone(),
            name: s.name.clone(),
            icon: s.icon.clone(),
            order: s.order as f64,
        })
        .collect();
    let valid = sections.len() <= MAX_LEGACY_SECTIONS
        && projection.assignments.len() <= MAX_LEGACY_ASSIGNMENTS
        && sections.iter().all(|s| {
            valid_text(&s.id, 256)
                && valid_text(&s.name, 256)
                && s.icon.as_deref().is_none_or(|icon| valid_text(icon, 128))
        })
        && projection
            .assignments
            .iter()
            .all(|(id, section)| valid_text(id, 256) && valid_text(section, 256));
    if !valid {
        return Err("Unsupported sidebar groups".into());
    }
    Ok(Legacy {
        sections,
        assignments: projection.assignments.clone(),
    })
}

/// `importWorkspaceFallback`: catch-up of legacy leaves the unified record has
/// never seen. A closed import, or a legacy head without sections, imports
/// nothing.
pub(crate) fn import_fallback(current: Record, legacy: Option<&Legacy>) -> Record {
    let Some(legacy) = legacy.filter(|l| !l.sections.is_empty()) else {
        return current;
    };
    if current.legacy_import_closed {
        return current;
    }
    let removed: HashSet<&str> = current
        .removed_sections
        .iter()
        .map(String::as_str)
        .collect();
    let unfiled: HashSet<&str> = current.unfiled.iter().map(String::as_str).collect();
    let mut sections = current.sections.clone();
    let mut live: HashSet<String> = sections.iter().map(|s| s.id.clone()).collect();
    let mut assignments = current.assignments.clone();
    let mut order = sections.iter().map(|s| s.order).fold(-1.0, f64::max) + 1.0;
    let mut changed = false;
    for section in &legacy.sections {
        if sections.len() == MAX_WORKSPACES {
            break;
        }
        if live.contains(&section.id) || removed.contains(section.id.as_str()) {
            continue;
        }
        live.insert(section.id.clone());
        sections.push(Workspace {
            order,
            ..section.clone()
        });
        order += 1.0;
        changed = true;
    }
    for (id, workspace) in &legacy.assignments {
        if assignments.len() == MAX_ASSIGNMENTS {
            break;
        }
        if assignments.contains_key(id)
            || unfiled.contains(id.as_str())
            || !live.contains(workspace)
        {
            continue;
        }
        assignments.insert(id.clone(), workspace.clone());
        changed = true;
    }
    let mut next = Record {
        sections,
        assignments,
        legacy_templates: Some(current.legacy_templates.clone().unwrap_or_default()),
        ..current.clone()
    };
    if current.unified_only.is_none() {
        return if changed { next } else { current };
    }
    let mut origins = current.origins().unwrap_or_default();
    for section in &legacy.sections {
        changed |= origins.sections.remove(&section.id);
    }
    for id in legacy.assignments.keys() {
        changed |= origins.assignments.remove(id);
    }
    if !changed {
        return current;
    }
    next.unified_only = encode_origins(&next, &origins);
    next
}

fn encode_origins(record: &Record, origins: &Origins) -> Option<String> {
    if origins.sections.is_empty() && origins.assignments.is_empty() {
        return None;
    }
    let (sections, assignments) = workspace_origin_keys(&record.sections, &record.assignments);
    let mut bytes = vec![0u8; (sections.len() + assignments.len()).div_ceil(8)];
    let mut mark = |index: usize| bytes[index >> 3] |= 1 << (index % 8);
    for (index, id) in sections.iter().enumerate() {
        if origins.sections.contains(id) {
            mark(index);
        }
    }
    for (index, id) in assignments.iter().enumerate() {
        if origins.assignments.contains(id) {
            mark(sections.len() + index);
        }
    }
    Some(B64.encode(bytes))
}

/// `workspaceRecordForWrite`: the record to publish for `payload`, keeping a
/// removal marker only while a legacy head or an older write could still
/// resurrect what it removed.
fn record_for_write(
    payload: &Record,
    legacy: Option<&Legacy>,
    previous: &Record,
) -> Result<Record, String> {
    let groups = payload.groups();
    let live: HashSet<&str> = groups.sections.iter().map(|s| s.id.as_str()).collect();
    let layout = Record {
        section_order: groups
            .section_order
            .iter()
            .filter(|key| {
                key.strip_prefix(GROUP_PREFIX)
                    .is_none_or(|id| live.contains(id))
            })
            .cloned()
            .collect(),
        ..groups.clone()
    };
    if previous.legacy_import_closed {
        return Ok(Record {
            legacy_import_closed: true,
            ..layout
        });
    }
    let legacy_sections: Option<HashSet<&str>> =
        legacy.map(|l| l.sections.iter().map(|s| s.id.as_str()).collect());
    let previous_removals: HashSet<&str> = previous
        .removed_sections
        .iter()
        .map(String::as_str)
        .collect();
    let previous_unfiled: HashSet<&str> = previous.unfiled.iter().map(String::as_str).collect();
    let previous_sections: HashSet<&str> =
        previous.sections.iter().map(|s| s.id.as_str()).collect();
    let unified_only = previous.origins()?;
    let from_legacy_section = |id: &str| {
        previous_removals.contains(id)
            || legacy_sections.as_ref().is_some_and(|s| s.contains(id))
            || (previous_sections.contains(id) && !unified_only.sections.contains(id))
    };
    let legacy_target = |id: &str| legacy.and_then(|l| l.assignments.get(id));
    let prior_target = |id: &str| previous.assignments.get(id);

    let removed_sections: Vec<String> = payload
        .removed_sections
        .iter()
        .filter(|id| from_legacy_section(id))
        .cloned()
        .collect();
    let removed: HashSet<&str> = removed_sections.iter().map(String::as_str).collect();
    let unfiled: Vec<String> = payload
        .unfiled
        .iter()
        .filter(|id| {
            if previous_unfiled.contains(id.as_str()) {
                return true;
            }
            let prior = prior_target(id);
            let target = legacy_target(id);
            prior.is_some_and(|p| {
                !unified_only.assignments.contains(id.as_str()) && !removed.contains(p.as_str())
            }) || target.is_some_and(|t| !removed.contains(t.as_str()))
        })
        .cloned()
        .collect();
    let mut result = Record {
        removed_sections,
        unfiled,
        ..layout
    };
    let origins = Origins {
        sections: live
            .iter()
            .filter(|id| !from_legacy_section(id))
            .map(|id| id.to_string())
            .collect(),
        assignments: groups
            .assignments
            .keys()
            .filter(|id| {
                legacy_target(id).is_none()
                    && !previous_unfiled.contains(id.as_str())
                    && (prior_target(id).is_none()
                        || unified_only.assignments.contains(id.as_str()))
            })
            .cloned()
            .collect(),
    };
    result.unified_only = encode_origins(&result, &origins);
    Ok(result)
}

/// `workspacePayloadForSigning` without desktop's `legacyImportClosed`
/// fallback: the JSON to encrypt and publish, or an error when it cannot fit.
pub(crate) fn payload_for_signing(
    payload: &Record,
    legacy: Option<&Legacy>,
    previous: &Record,
) -> Result<Value, String> {
    let packed = record_for_write(payload, legacy, previous)?.compact_json();
    if fits(&packed) {
        return Ok(packed);
    }
    Err("Saved workspaces exceed the storage limit.".into())
}

enum Write {
    Name(String, String),
    Icon(String, Option<String>),
    Order(String, f64),
    Live(String, bool),
    Assign(String, Option<String>),
}

#[derive(Clone, Default)]
struct Node {
    name: Option<String>,
    icon: Option<String>,
    order: f64,
    live: bool,
}

/// `editSidebarRecord` on a workspaces record: apply only the writes that
/// change something, and keep every removal marker of `current`.
fn edit_record(current: &Record, writes: Vec<Write>) -> Record {
    let mut sections: BTreeMap<String, Node> = current
        .sections
        .iter()
        .map(|s| {
            let node = Node {
                name: Some(s.name.clone()),
                icon: s.icon.clone(),
                order: js_round(s.order),
                live: true,
            };
            (s.id.clone(), node)
        })
        .collect();
    let mut assignments: BTreeMap<String, Option<String>> = current
        .assignments
        .iter()
        .filter(|(_, section)| sections.contains_key(section.as_str()))
        .map(|(id, section)| (id.clone(), Some(section.clone())))
        .collect();
    for id in &current.removed_sections {
        sections.entry(id.clone()).or_default();
    }
    for id in &current.unfiled {
        assignments.entry(id.clone()).or_insert(None);
    }

    fn projected(
        sections: &BTreeMap<String, Node>,
        assignments: &BTreeMap<String, Option<String>>,
    ) -> (Vec<Workspace>, BTreeMap<String, String>) {
        let mut live: Vec<Workspace> = sections
            .iter()
            .filter(|(_, node)| node.live && node.name.is_some())
            .map(|(id, node)| Workspace {
                id: id.clone(),
                name: node.name.clone().unwrap_or_default(),
                icon: node.icon.clone().filter(|icon| !icon.is_empty()),
                order: node.order,
            })
            .collect();
        live.sort_by(|a, b| {
            a.order
                .total_cmp(&b.order)
                .then_with(|| by_code_unit(&a.id, &b.id))
        });
        for (order, section) in live.iter_mut().enumerate() {
            section.order = order as f64;
        }
        let ids: HashSet<&str> = live.iter().map(|s| s.id.as_str()).collect();
        let filed = assignments
            .iter()
            .filter_map(|(id, target)| {
                let target = target.as_ref()?;
                ids.contains(target.as_str())
                    .then(|| (id.clone(), target.clone()))
            })
            .collect();
        (live, filed)
    }

    let (_, filed) = projected(&sections, &assignments);
    let changed: Vec<&Write> = writes
        .iter()
        .filter(|write| match write {
            Write::Assign(id, None) if !filed.contains_key(id) => false,
            Write::Assign(id, target) => assignments.get(id) != Some(target),
            Write::Name(id, name) => sections
                .get(id)
                .is_none_or(|n| n.name.as_ref() != Some(name)),
            Write::Icon(id, icon) => sections.get(id).is_none_or(|n| n.icon != *icon),
            Write::Order(id, order) => sections.get(id).is_none_or(|n| n.order != *order),
            Write::Live(id, live) => sections.get(id).is_none_or(|n| n.live != *live),
        })
        .collect();
    if changed.is_empty() {
        return current.clone();
    }
    for write in changed {
        match write {
            Write::Assign(id, target) => {
                assignments.insert(id.clone(), target.clone());
            }
            Write::Name(id, name) => {
                sections.entry(id.clone()).or_default().name = Some(name.clone())
            }
            Write::Icon(id, icon) => sections.entry(id.clone()).or_default().icon = icon.clone(),
            Write::Order(id, order) => sections.entry(id.clone()).or_default().order = *order,
            Write::Live(id, live) => sections.entry(id.clone()).or_default().live = *live,
        }
    }
    let (live, filed) = projected(&sections, &assignments);
    Record {
        sections: live,
        assignments: filed,
        section_order: current.section_order.clone(),
        legacy_templates: current.legacy_templates.clone(),
        removed_sections: sections
            .iter()
            .filter(|(_, node)| !node.live)
            .map(|(id, _)| id.clone())
            .collect(),
        unfiled: assignments
            .iter()
            .filter(|(_, target)| target.is_none())
            .map(|(id, _)| id.clone())
            .collect(),
        unified_only: None,
        legacy_import_closed: false,
    }
}

/// A new section after the existing ones, as `createSection` with no position.
pub(crate) fn create_section(current: &Record, id: &str, name: &str, icon: Option<&str>) -> Record {
    let order = current
        .sections
        .iter()
        .map(|s| js_round(s.order))
        .fold(-1.0, f64::max)
        + 1.0;
    edit_record(
        current,
        vec![
            Write::Name(id.into(), name.into()),
            Write::Icon(id.into(), icon.map(String::from)),
            Write::Order(id.into(), order),
            Write::Live(id.into(), true),
        ],
    )
}

/// `editSidebarSectionRemoval`: tombstone the section and unfile its filings.
pub(crate) fn remove_section(current: &Record, id: &str) -> Record {
    if !current.sections.iter().any(|s| s.id == id) {
        return current.clone();
    }
    let mut writes = vec![Write::Live(id.into(), false)];
    writes.extend(
        current
            .assignments
            .iter()
            .filter(|(_, section)| section.as_str() == id)
            .map(|(channel, _)| Write::Assign(channel.clone(), None)),
    );
    edit_record(current, writes)
}

/// `editSidebarSectionRename`: only the supplied fields change. `icon` is
/// `Some(None)` to clear it.
pub(crate) fn update_section(
    current: &Record,
    id: &str,
    name: Option<&str>,
    icon: Option<Option<&str>>,
) -> Result<Record, String> {
    let section = current
        .sections
        .iter()
        .find(|s| s.id == id)
        .ok_or_else(|| "Sidebar section no longer exists".to_string())?;
    let mut writes = Vec::new();
    if let Some(name) = name.map(str::trim).filter(|name| section.name != *name) {
        writes.push(Write::Name(id.into(), name.into()));
    }
    if let Some(icon) = icon.filter(|icon| section.icon.as_deref() != *icon) {
        writes.push(Write::Icon(id.into(), icon.map(String::from)));
    }
    Ok(edit_record(current, writes))
}

/// `editSidebarAssignment`: file `channels` in section `target`, or unfile them.
pub(crate) fn assign(
    current: &Record,
    channels: &[String],
    target: Option<&str>,
) -> Result<Record, String> {
    if target.is_some_and(|id| !current.sections.iter().any(|s| s.id == id)) {
        return Err("Sidebar group no longer exists".into());
    }
    let writes = channels
        .iter()
        .map(|channel| Write::Assign(channel.clone(), target.map(String::from)))
        .collect();
    Ok(edit_record(current, writes))
}

/// `editSidebarSectionOrder`: the requested groups first, the rest after in
/// their current order.
pub(crate) fn reorder(current: &Record, keys: &[String]) -> Result<Record, String> {
    if !valid_section_order(keys) {
        return Err("Invalid workspace section order".into());
    }
    let groups = current.groups();
    let live = display_order(&groups.sections, &groups.section_order);
    let mut wanted: Vec<String> = Vec::new();
    for key in keys.iter().filter(|key| live.contains(key)) {
        if !wanted.contains(key) {
            wanted.push(key.clone());
        }
    }
    let order: Vec<String> = wanted
        .iter()
        .cloned()
        .chain(live.iter().filter(|key| !wanted.contains(key)).cloned())
        .collect();
    if order == live {
        return Ok(current.clone());
    }
    Ok(Record {
        section_order: order,
        ..current.clone()
    })
}

#[cfg(test)]
mod tests;
