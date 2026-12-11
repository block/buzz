//! Optional company-asserted directory data. Never identity or admission input.

use super::public_profile::valid_username;
use std::collections::BTreeMap;

/// Validated output-only fields, with bounded diagnostic labels (never values).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DirectoryClaim {
    /// Valid vocabulary fields. `m` is deliberately not accepted from an issuer.
    pub fields: BTreeMap<String, String>,
    /// One diagnostic per rejected field; arbitrary keys become `unknown`.
    pub rejected: Vec<&'static str>,
}

impl std::fmt::Debug for DirectoryClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectoryClaim([REDACTED])")
    }
}

impl DirectoryClaim {
    /// An invalid sibling never erases a valid field. Booleans are tolerated for remote.
    pub fn from_value(value: &serde_json::Value) -> Self {
        let mut out = Self::default();
        let Some(object) = value.as_object() else {
            out.rejected.push("claim");
            return out;
        };
        for (name, value) in object {
            let text = match value {
                serde_json::Value::String(text) => Some(text.clone()),
                serde_json::Value::Bool(b) if name == "remote" => Some(b.to_string()),
                _ => None,
            };
            if let Some(text) = text.filter(|text| valid_field(name, text)) {
                out.fields.insert(name.clone(), text);
            } else {
                out.rejected.push(field_label(name));
            }
        }
        out
    }
}

/// Whether a field may appear in an allowlist. `m` is derived from `manager`.
pub fn valid_field_name(name: &str) -> bool {
    matches!(
        name,
        "title"
            | "function"
            | "department"
            | "org_path"
            | "manager"
            | "location"
            | "remote"
            | "geo"
            | "email"
            | "start_date"
    ) || extension(name)
}

/// Bounded metric label for an arbitrary untrusted field name.
pub fn field_label(name: &str) -> &'static str {
    match name {
        "title" => "title",
        "function" => "function",
        "department" => "department",
        "org_path" => "org_path",
        "manager" => "manager",
        "location" => "location",
        "remote" => "remote",
        "geo" => "geo",
        "email" => "email",
        "start_date" => "start_date",
        _ if extension(name) => "extension",
        _ => "unknown",
    }
}

/// Shared Unicode rules, with field-specific scalar caps and formats.
pub fn valid_field(name: &str, value: &str) -> bool {
    match name {
        "title" | "department" | "location" => text(value, 128),
        "function" => text(value, 64),
        "org_path" => {
            text(value, 512) && value.split(" › ").all(|s| text(s, 512) && !s.contains('›'))
        }
        "manager" => valid_username(value),
        "remote" => matches!(value, "true" | "false"),
        "geo" => value
            .split_once(',')
            .is_some_and(|(lat, lon)| coordinate(lat, 90.0) && coordinate(lon, 180.0)),
        "email" => email(value),
        "start_date" => {
            value.len() == 10
                && value.as_bytes()[4] == b'-'
                && value.as_bytes()[7] == b'-'
                && value
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit())
                && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
                && !value.starts_with("0000")
        }
        _ if extension(name) => text(value, 128),
        _ => false,
    }
}

fn text(value: &str, cap: usize) -> bool {
    use unicode_properties::{GeneralCategory::*, UnicodeGeneralCategory};
    !value.is_empty()
        && value.chars().count() <= cap
        && value.trim() == value
        && unicode_normalization::is_nfc(value)
        && !value.chars().any(|c| {
            matches!(
                c.general_category(),
                Control
                    | Format
                    | Surrogate
                    | PrivateUse
                    | Unassigned
                    | LineSeparator
                    | ParagraphSeparator
            )
        })
}

fn extension(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("x-") else {
        return false;
    };
    let parts: Vec<_> = rest.split('-').collect();
    parts.len() >= 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn coordinate(value: &str, max: f64) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let mut parts = digits.split('.');
    let whole = parts.next().unwrap_or_default();
    !whole.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && parts
            .next()
            .is_none_or(|s| (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        && parts.next().is_none()
        && value.parse::<f64>().is_ok_and(|v| v.abs() <= max)
}

fn email(value: &str) -> bool {
    let Some((local, domain)) = value.rsplit_once('@') else {
        return false;
    };
    value.len() <= 254
        && text(value, 254)
        && (1..=64).contains(&local.len())
        && !local.contains('@')
        && !domain.is_empty()
        && !value.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn siblings_and_types_are_independent() {
        let claim = DirectoryClaim::from_value(
            &serde_json::json!({"title":"Engineer","remote":false,"email":42,"m":"a".repeat(64),"location":" bad"}),
        );
        assert_eq!(
            claim.fields,
            BTreeMap::from([
                ("title".into(), "Engineer".into()),
                ("remote".into(), "false".into())
            ])
        );
        assert_eq!(claim.rejected.len(), 3);
    }
    #[test]
    fn vocabulary_boundaries() {
        for (field, good, bad) in [
            ("geo", "-90,180.00", "90.001,0"),
            ("geo", "1.23,-4.56", "NaN,0"),
            ("geo", "0,-0", "+0,0"),
            ("geo", "1.2,0", "1e1,0"),
            ("start_date", "2024-02-29", "2023-02-29"),
            ("start_date", "2000-01-01", "2000-1-01"),
            ("manager", "alice.s_1-", "Alice"),
            ("remote", "false", "False"),
            ("email", "alice+tag@example.org", "a@b@example.org"),
            ("email", "élodie@example.org", "a b@example.org"),
            ("org_path", "Company › Engineering", "Company›Engineering"),
            ("x-example-job-level", "Staff", " Staff"),
        ] {
            assert!(valid_field(field, good), "{field} {good}");
            assert!(!valid_field(field, bad), "{field} {bad}");
        }
        for field in ["m", "p", "x--field", "x-example-field-", "x-Example-field"] {
            assert!(!valid_field_name(field));
        }
        assert!(valid_field_name("x-123-45-6"));
        for bad in [
            "a\u{0000}@example.org",
            "a\u{202e}@example.org",
            "a\u{200b}@example.org",
        ] {
            let claim =
                DirectoryClaim::from_value(&serde_json::json!({"email":bad,"title":"Engineer"}));
            assert!(!claim.fields.contains_key("email"));
            assert_eq!(
                claim.fields.get("title").map(String::as_str),
                Some("Engineer")
            );
        }
        for bad in [
            "",
            " leading",
            "trailing ",
            "E\u{301}",
            "a\u{200d}b",
            "a\u{e000}",
            "a\u{378}",
            "a\u{2028}",
        ] {
            assert!(!valid_field("title", bad));
        }
        assert!(valid_field("title", &"É".repeat(128)));
        assert!(!valid_field("title", &"É".repeat(129)));
    }
}
