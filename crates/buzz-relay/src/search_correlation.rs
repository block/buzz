//! Bounded, untrusted search-filter correlation metadata for opt-in access logs.
//!
//! Capture before `nostr::Filter` discards unknown keys. Never retain search
//! text, treat IDs as authority, or change query matching/admission.
use serde_json::Value;
use uuid::Uuid;

/// One search filter's optional client-generated join identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchCorrelation {
    filter: usize,
    query_id: Uuid,
    attempt: Option<u32>,
}

/// Ignore malformed metadata without rejecting an otherwise valid read. The
/// wire parser already limits REQ to ten filters; HTTP gets the same log cap.
pub(crate) fn parse(filters: &[Value]) -> Vec<SearchCorrelation> {
    filters
        .iter()
        .take(10)
        .enumerate()
        .filter_map(|(filter, value)| {
            if !value
                .get("search")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                return None;
            }
            let raw_id = value.get("query_id")?.as_str()?;
            if raw_id.len() != 36 {
                return None;
            }
            let query_id = Uuid::parse_str(raw_id).ok()?;
            let attempt = match value.get("attempt") {
                None => None,
                Some(raw) => Some(
                    u32::try_from(raw.as_u64()?)
                        .ok()
                        .filter(|n| (1..=10_000).contains(n))?,
                ),
            };
            Some(SearchCorrelation {
                filter,
                query_id,
                attempt,
            })
        })
        .collect()
}

pub(crate) fn encode(enabled: bool, values: &[SearchCorrelation]) -> Option<String> {
    if !enabled || values.is_empty() {
        return None;
    }
    let entries: Vec<String> = values
        .iter()
        .take(10)
        .map(|value| {
            let attempt = value
                .attempt
                .map(|n| format!(",\"attempt\":{n}"))
                .unwrap_or_default();
            format!(
                "{{\"filter\":{},\"query_id\":\"{}\"{attempt}}}",
                value.filter, value.query_id
            )
        })
        .collect();
    Some(format!("[{}]", entries.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const ID: &str = "11111111-2222-4333-8444-555555555555";
    #[test]
    fn bounded_optional_metadata_ignores_nonsearch_and_malformed_fields() {
        let good = json!({"search":"private text", "query_id": ID, "attempt":2});
        let mut filters = vec![
            good.clone(),
            json!({"kinds":[9],"query_id":ID}),
            json!({"search":" ","query_id":ID}),
        ];
        for attempt in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!(10_001),
            json!("private text"),
            Value::Null,
        ] {
            filters.push(json!({"search":"private text","query_id":ID,"attempt":attempt}));
        }
        filters.push(json!({"search":"private text","query_id":"private text"}));
        assert_eq!(parse(&filters), parse(std::slice::from_ref(&good)));
        assert_eq!(parse(&vec![good; 100]).len(), 10);
        assert!(encode(false, &parse(&filters)).is_none());
        let encoded = encode(true, &parse(&filters)).unwrap();
        assert!(!encoded.contains("private text"));
        assert_eq!(
            serde_json::from_str::<Value>(&encoded).unwrap(),
            json!([{"filter":0,"query_id":ID,"attempt":2}])
        );
        let aligned = parse(&[
            json!({"kinds":[9]}),
            json!({"search":"x", "query_id":ID}),
            json!({"search":"y", "query_id":ID, "attempt":3}),
        ]);
        assert_eq!(
            serde_json::from_str::<Value>(&encode(true, &aligned).unwrap()).unwrap(),
            json!([{"filter":1,"query_id":ID}, {"filter":2,"query_id":ID,"attempt":3}])
        );
        let no_attempt = parse(&[json!({"search":"x", "query_id": ID})]);
        assert_eq!(
            serde_json::from_str::<Value>(&encode(true, &no_attempt).unwrap()).unwrap(),
            json!([{"filter":0,"query_id":ID}])
        );
    }
}
