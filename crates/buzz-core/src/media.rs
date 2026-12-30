//! A shared vocabulary for local media references on reads and publications.
use nostr::Event;
use std::collections::{BTreeMap, BTreeSet};

/// Original event kinds whose latest live edit replaces attachment references.
/// Shared by clients, the effective-edit lookup and media-read authorization.
pub const EDIT_GOVERNED_KINDS: [u16; 5] = [9, 40002, 40008, 45001, 45003];

/// Source bit for a structured reference other than a link-preview snapshot.
pub const SOURCE_DIRECT: i16 = 1;
/// Source bit for an unsuppressed link-preview snapshot image or favicon.
pub const SOURCE_LINK_PREVIEW: i16 = 2;

fn strip_http_scheme(value: &str) -> Option<&str> {
    value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
}

fn valid_url_base(base: &str) -> bool {
    !base.is_empty()
        && base.len() <= 255
        && !base
            .bytes()
            .any(|b| matches!(b, b'?' | b'#') || b.is_ascii_whitespace() || b.is_ascii_control())
}

/// Parse a media URL into its exact scheme-free base and parent hash.
/// Root-relative `/media/` URLs use the empty base. This does not check tenancy.
pub fn parse_media_url(value: &str) -> Option<(&str, String)> {
    let (base, hash) = media_url_parts(value)?;
    Some((base, hash.to_owned()))
}

fn media_url_parts(value: &str) -> Option<(&str, &str)> {
    if let Some(tail) = value.strip_prefix("/media/") {
        return Some(("", media_hash(tail)?));
    }
    let (base, tail) = strip_http_scheme(value)?.rsplit_once("/media/")?;
    if !valid_url_base(base) {
        return None;
    }
    Some((base, media_hash(tail)?))
}

/// Return the exact scheme-free key for a canonical `/media` base.
/// An empty key denotes root-relative URLs. Noncanonical bases have no index key.
pub fn tenant_url_base(base: &str) -> Option<&str> {
    let base = base.strip_suffix('/').unwrap_or(base);
    if base == "/media" {
        return Some("");
    }
    let base = strip_http_scheme(base)?.strip_suffix("/media")?;
    valid_url_base(base).then_some(base)
}

/// Parse a local media URL, returning its parent hash (also for thumbnails).
/// Only the tenant's configured base and root-relative paths count.
pub fn local_hash(value: &str, base: &str) -> Option<String> {
    if let Some(tenant) = tenant_url_base(base) {
        let (url_base, hash) = media_url_parts(value)?;
        return (url_base.is_empty() || url_base == tenant).then(|| hash.to_owned());
    }

    // Preserve exact historical prefix matching for noncanonical bases. Those
    // bases have no key in the structured index, but legacy callers still use them.
    legacy_local_hash(value, base).map(str::to_owned)
}

fn legacy_local_hash<'a>(value: &'a str, base: &str) -> Option<&'a str> {
    let alternate = if let Some(rest) = base.strip_prefix("https://") {
        format!("http://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        base.to_owned()
    };
    let prefix = format!("{}/", base.trim_end_matches('/'));
    let alternate_prefix = format!("{}/", alternate.trim_end_matches('/'));
    let rest = value
        .strip_prefix("/media/")
        .or_else(|| value.strip_prefix(&prefix))
        .or_else(|| value.strip_prefix(&alternate_prefix))?;
    media_hash(rest)
}

fn media_hash(tail: &str) -> Option<&str> {
    let mut parts = tail.split('.');
    let hash = parts.next()?;
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let safe_ext = |s: &str| {
        !s.is_empty()
            && s.len() <= 8
            && s.bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    };
    match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => {}
        (Some(ext), None, None) if safe_ext(ext) => {}
        (Some("thumb"), Some("jpg" | "webp"), None) => {}
        _ => return None,
    }
    Some(hash)
}

/// Decode the desktop's animated-avatar descriptor into its poster and animation.
/// Each URL still needs its own tenant check. Malformed escapes never become URLs.
pub fn animated_avatar_urls(value: &str) -> Option<(String, String)> {
    let (poster, encoded) = value.split_once("#buzz-anim=")?;
    if encoded.is_empty() {
        return None;
    }
    let bytes = encoded.as_bytes();
    for (i, byte) in bytes.iter().enumerate() {
        if *byte == b'%'
            && (i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit())
        {
            return None;
        }
    }
    let animation = percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .ok()?
        .into_owned();
    for candidate in [poster, animation.as_str()] {
        let parsed = url::Url::parse(candidate).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return None;
        }
    }
    Some((poster.to_owned(), animation))
}

fn visit_avatar_urls(value: &str, mut visit: impl FnMut(&str)) {
    if let Some((poster, animation)) = animated_avatar_urls(value) {
        visit(&poster);
        visit(&animation);
    } else {
        visit(value);
    }
}

/// Extract counted references. imeta URL/image fields cover attachments,
/// previews and posters. Profile pictures/banners, group pictures and emoji
/// are the explicitly supported non-message references. Free text grants nothing.
pub fn reference_hashes(event: &Event, base: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    visit_reference_urls(
        event.kind.as_u16(),
        &event.tags,
        &event.content,
        |value, _| {
            out.extend(local_hash(value, base));
        },
    );
    out
}

/// Extract structured index entries keyed by `(sha256, scheme-free URL base)`.
/// Duplicate entries combine source bits. Entries include foreign bases and do
/// not grant access; callers must apply tenant and event visibility checks.
pub fn extract_reference_entries(event: &Event) -> BTreeMap<(String, String), i16> {
    extract_reference_entries_from_parts(event.kind.as_u16(), &event.tags, &event.content)
}

/// Extract the same keys from a stored event's payload without hydrating
/// fields the projection does not use (signature, author, or timestamps).
pub fn extract_reference_entries_from_parts(
    kind: u16,
    tags: &nostr::Tags,
    content: &str,
) -> BTreeMap<(String, String), i16> {
    let mut out = BTreeMap::new();
    visit_reference_urls(kind, tags, content, |value, source| {
        if let Some((base, hash)) = parse_media_url(value) {
            *out.entry((hash, base.to_owned())).or_default() |= source;
        }
    });
    out
}

fn visit_reference_urls(
    kind: u16,
    tags: &nostr::Tags,
    content: &str,
    mut visit: impl FnMut(&str, i16),
) {
    let preview_suppressed = tags
        .iter()
        .any(|tag| matches!(tag.as_slice(),[name,value] if name=="link-preview" && value=="none"));
    for tag in tags.iter() {
        let parts = tag.as_slice();
        match parts.first().map(String::as_str) {
            Some("imeta") => {
                for part in &parts[1..] {
                    if let Some(("url" | "image", value)) = part.split_once(' ') {
                        visit(value, SOURCE_DIRECT);
                    }
                }
            }
            Some("link-preview")
                if !preview_suppressed
                    && parts.len() == 11
                    && parts[1] == "snapshot"
                    && parts[2] == "1" =>
            {
                for value in [&parts[7], &parts[9]] {
                    visit(value, SOURCE_LINK_PREVIEW);
                }
            }
            Some("picture") if kind == 39000 => {
                if let Some(value) = parts.get(1) {
                    visit(value, SOURCE_DIRECT);
                }
            }
            Some("emoji") if matches!(kind, 10030 | 30030 | 30180) => {
                if let Some(value) = parts.get(2) {
                    visit(value, SOURCE_DIRECT);
                }
            }
            _ => {}
        }
    }
    if matches!(kind, 0 | 30175) {
        if let Ok(profile) = serde_json::from_str::<serde_json::Value>(content) {
            let fields = if kind == 30175 {
                [profile.get("avatar_url"), None]
            } else {
                [
                    profile.get("picture").or_else(|| profile.get("image")),
                    profile.get("banner"),
                ]
            };
            for value in fields.into_iter().flatten().filter_map(|v| v.as_str()) {
                visit_avatar_urls(value, |url| visit(url, SOURCE_DIRECT));
            }
        }
    }
}

/// All local URLs in structured command payloads as well as counted event
/// references must be authorized before dispatch. This also covers metadata
/// commands whose accepted payload later becomes relay-signed state.
pub fn publication_hashes(event: &Event, base: &str) -> BTreeSet<String> {
    fn visit(value: &serde_json::Value, base: &str, out: &mut BTreeSet<String>) {
        match value {
            serde_json::Value::String(value) => {
                visit_avatar_urls(value, |url| out.extend(local_hash(url, base)));
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    visit(value, base, out);
                }
            }
            serde_json::Value::Object(values) => {
                for value in values.values() {
                    visit(value, base, out);
                }
            }
            _ => {}
        }
    }
    let mut out = reference_hashes(event, base);
    if let Ok(value) = serde_json::from_str(&event.content) {
        visit(&value, base, &mut out);
    }
    for tag in event.tags.iter() {
        for part in tag.as_slice().iter().skip(1) {
            out.extend(local_hash(part, base));
        }
    }
    out
}

/// First valid edit target in signed tag order, accepting all ASCII hex casing.
pub fn first_edit_target(event: &nostr::Event) -> Option<Vec<u8>> {
    event.tags.iter().find_map(|tag| {
        let parts = tag.as_slice();
        let value = parts.get(1)?;
        if parts.first().map(String::as_str) == Some("e")
            && value.len() == 64
            && value.bytes().all(|c| c.is_ascii_hexdigit())
        {
            hex::decode(value).ok()
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const TENANT: &str = "proxy.example/buzz";
    const BASE: &str = "https://proxy.example/buzz/media";

    fn event(kind: u16, content: &str, tags: &[&[&str]]) -> Event {
        EventBuilder::new(Kind::from(kind), content)
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
            )
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    fn assert_entries(event: &Event, expected: &[(&str, &str, i16)]) {
        let entries = extract_reference_entries(event);
        assert_eq!(
            entries,
            expected
                .iter()
                .map(|&(hash, base, mask)| ((hash.to_owned(), base.to_owned()), mask))
                .collect()
        );
        for (base, tenant) in [
            (BASE, TENANT),
            ("/media/", ""),
            ("https://other.example/media", "other.example"),
        ] {
            let expected_local: BTreeSet<_> = expected
                .iter()
                .filter(|(_, key, _)| key.is_empty() || *key == tenant)
                .map(|(hash, _, _)| (*hash).to_owned())
                .collect();
            assert_eq!(reference_hashes(event, base), expected_local);
            let key = tenant_url_base(base).unwrap();
            assert_eq!(
                entries
                    .keys()
                    .filter(|(_, base)| base.is_empty() || base == key)
                    .map(|(hash, _)| hash.clone())
                    .collect::<BTreeSet<_>>(),
                expected_local,
            );
        }
    }

    #[test]
    fn index_url_keys_preserve_exact_bases_and_validate_bounds() {
        let hash = "a".repeat(64);
        let max_base = "a".repeat(255);
        for (base, key) in [
            ("/media", ""),
            (BASE, TENANT),
            ("http://proxy.example/buzz/media", TENANT),
            (
                "https://proxy.example/media/buzz/media",
                "proxy.example/media/buzz",
            ),
            (&format!("https://{max_base}/media"), max_base.as_str()),
        ] {
            assert_eq!(tenant_url_base(base), Some(key));
            assert_eq!(tenant_url_base(&format!("{base}/")), Some(key));
            for suffix in ["", ".jpg", ".12345678", ".thumb.jpg", ".thumb.webp"] {
                assert_eq!(
                    parse_media_url(&format!("{base}/{hash}{suffix}")),
                    Some((key, hash.clone()))
                );
            }
        }
        for invalid in [
            "",
            "proxy.example?x",
            "proxy.example#x",
            "proxy.example/a b",
            "proxy.example/\t",
            "proxy.example/\x0b",
            "proxy.example/\x7f",
            &"a".repeat(256),
        ] {
            let base = format!("https://{invalid}/media");
            assert_eq!(tenant_url_base(&base), None, "{base:?}");
            assert_eq!(
                parse_media_url(&format!("{base}/{hash}.jpg")),
                None,
                "{base:?}"
            );
        }
        for tail in [
            hash.to_uppercase(),
            format!("{hash}."),
            format!("{hash}.JPG"),
            format!("{hash}.123456789"),
            format!("{hash}.thumb.png"),
            format!("{hash}.jpg?x"),
            format!("{hash}.jpg#x"),
        ] {
            assert_eq!(parse_media_url(&format!("{BASE}/{tail}")), None, "{tail}");
        }
    }

    #[test]
    fn custom_bases_keep_exact_legacy_matching() {
        let hash = "a".repeat(64);
        let value = format!("http://proxy.example/files/{hash}.png");
        let base = "https://proxy.example/files//";
        let event = event(9, "", &[&["imeta", &format!("url {value}")]]);
        assert_eq!(tenant_url_base(base), None);
        assert_eq!(local_hash(&value, base), Some(hash.clone()));
        assert!(extract_reference_entries(&event).is_empty());
        assert_eq!(
            reference_hashes(&event, base),
            BTreeSet::from([hash.clone()])
        );
        assert_eq!(publication_hashes(&event, base), BTreeSet::from([hash]));
        assert!(reference_hashes(&event, "https://other.example/files").is_empty());
    }

    #[test]
    fn attachment_and_snapshot_masks_merge_only_on_exact_base() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let c = "c".repeat(64);
        let d = "d".repeat(64);
        let imeta = [
            "imeta",
            &format!("url http://{TENANT}/media/{a}.jpg"),
            &format!("image /media/{b}.thumb.webp"),
            &format!("url https://other.example/media/{a}.jpg"),
            &format!("x {d}"),
        ];
        let snapshot = [
            "link-preview",
            "snapshot",
            "1",
            &format!("/media/{d}.jpg"),
            "title",
            "site",
            "description",
            &format!("{BASE}/{a}.thumb.jpg"),
            &d,
            &format!("https://other.example/media/{c}.jpg"),
            &d,
        ];
        let mut tags: Vec<&[&str]> = vec![&imeta, &snapshot, &["link-preview", "none", "extra"]];
        assert_entries(
            &event(9, "", &tags),
            &[
                (&a, TENANT, 3),
                (&a, "other.example", 1),
                (&b, "", 1),
                (&c, "other.example", 2),
            ],
        );
        tags.push(&["link-preview", "none"]);
        assert_entries(
            &event(9, "", &tags),
            &[(&a, TENANT, 1), (&a, "other.example", 1), (&b, "", 1)],
        );
        assert_entries(
            &event(
                9,
                &format!("/media/{a}.jpg"),
                &[&["imeta", &format!("x {a}")], &snapshot[..10]],
            ),
            &[],
        );
        let mut wrong_version = snapshot;
        wrong_version[2] = "2";
        assert_entries(&event(9, "", &[&wrong_version]), &[]);
    }

    #[test]
    fn metadata_reference_entries_respect_kinds_and_avatar_fields() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let c = "c".repeat(64);
        let picture = ["picture", &format!("/media/{a}.png")];
        let emoji = ["emoji", "example", &format!("{BASE}/{b}.png")];
        assert_entries(&event(39000, "", &[&picture, &emoji]), &[(&a, "", 1)]);
        for kind in [10030, 30030, 30180] {
            assert_entries(&event(kind, "", &[&picture, &emoji]), &[(&b, TENANT, 1)]);
        }
        assert_entries(&event(9, "", &[&picture, &emoji]), &[]);

        let content = format!(
            r#"{{"picture":"\/media\/{a}.jpg","image":"/media/{c}.jpg","banner":"{BASE}/{b}.jpg"}}"#
        );
        assert_entries(&event(0, &content, &[]), &[(&a, "", 1), (&b, TENANT, 1)]);
        let content = format!(r#"{{"image":"/media/{a}.jpg"}}"#);
        assert_entries(&event(0, &content, &[]), &[(&a, "", 1)]);
        assert_entries(&event(30175, &content, &[]), &[]);
        let content = format!(
            r#"{{"avatar_url":"{BASE}/{a}.jpg#buzz-anim=http%3A%2F%2Fother.example%2Fmedia%2F{b}.gif"}}"#
        );
        assert_entries(
            &event(30175, &content, &[]),
            &[(&a, TENANT, 1), (&b, "other.example", 1)],
        );
        assert_entries(&event(0, &content, &[]), &[]);
        assert_entries(
            &event(0, &format!("{{\"picture\":\"/media/{a}.jpg\""), &[]),
            &[],
        );
    }

    #[test]
    fn aliases_and_foreign_hosts() {
        let hash = "a".repeat(64);
        for suffix in ["", ".png", ".thumb.jpg", ".thumb.webp"] {
            assert_eq!(
                local_hash(&format!("/media/{hash}{suffix}"), "https://local/media"),
                Some(hash.clone())
            );
        }
        for value in [
            format!("https://foreign/media/{hash}.jpg"),
            format!("/media/{hash}0"),
            format!("/media/{hash}.png?x=1"),
        ] {
            assert_eq!(local_hash(&value, "https://local/media"), None);
        }
    }
    #[test]
    fn animated_profiles_check_each_url_and_reject_malformed_descriptors() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        for (poster, animation, expected) in [
            (
                format!("https://local/media/{a}.png"),
                format!("https://local/media/{b}.png"),
                BTreeSet::from([a.clone(), b.clone()]),
            ),
            (
                format!("https://foreign/media/{a}.png"),
                format!("https://local/media/{b}.png"),
                BTreeSet::from([b]),
            ),
            (
                format!("https://local/media/{a}.png"),
                format!("https://foreign/media/{}.png", "c".repeat(64)),
                BTreeSet::from([a.clone()]),
            ),
        ] {
            let descriptor = format!(
                "{poster}#buzz-anim={}",
                percent_encoding::utf8_percent_encode(
                    &animation,
                    percent_encoding::NON_ALPHANUMERIC
                )
            );
            let event = EventBuilder::new(
                Kind::Metadata,
                serde_json::json!({"picture":descriptor}).to_string(),
            )
            .sign_with_keys(&Keys::generate())
            .unwrap();
            assert_eq!(reference_hashes(&event, "https://local/media"), expected);
            assert_eq!(publication_hashes(&event, "https://local/media"), expected);
        }
        for value in [
            "https://local/a#buzz-anim=%xx",
            "https://local/a#buzz-anim=%ff",
            "https://local/a#buzz-anim=",
            "https://local/a#buzz-anim=javascript:foo",
        ] {
            assert!(animated_avatar_urls(value).is_none(), "{value}");
        }
    }
    #[test]
    fn snapshot_media_counts_only_image_and_favicon_urls() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let c = "c".repeat(64);
        for (image, favicon, expected) in [
            (
                format!("/media/{a}.png"),
                format!("https://local/media/{b}.png"),
                BTreeSet::from([a.clone(), b.clone()]),
            ),
            (
                format!("https://foreign/media/{a}.png"),
                String::new(),
                BTreeSet::new(),
            ),
        ] {
            let event = EventBuilder::new(Kind::Custom(9), "")
                .tags([Tag::parse([
                    "link-preview",
                    "snapshot",
                    "1",
                    &format!("https://local/media/{c}.png"),
                    "title",
                    "site",
                    "description",
                    &image,
                    &a,
                    &favicon,
                    &b,
                ])
                .unwrap()])
                .sign_with_keys(&Keys::generate())
                .unwrap();
            assert_eq!(reference_hashes(&event, "https://local/media"), expected);
        }
    }
    #[test]
    fn profile_image_fallback_matches_materialization() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        for (content, expected) in [
            (
                serde_json::json!({"image":format!("/media/{a}.png")}),
                BTreeSet::from([a.clone()]),
            ),
            (
                serde_json::json!({"picture":format!("/media/{b}.png"),"image":format!("/media/{a}.png")}),
                BTreeSet::from([b]),
            ),
            (
                serde_json::json!({"picture":null,"image":format!("/media/{a}.png")}),
                BTreeSet::new(),
            ),
        ] {
            let event = EventBuilder::new(Kind::Metadata, content.to_string())
                .sign_with_keys(&Keys::generate())
                .unwrap();
            assert_eq!(reference_hashes(&event, "https://local/media"), expected);
        }
    }
    #[test]
    fn profile_and_imeta_share_the_publication_extractor() {
        let hash = "b".repeat(64);
        let event = EventBuilder::new(
            Kind::Metadata,
            format!(r#"{{"picture":"https:\/\/local\/media\/{hash}.jpg"}}"#),
        )
        .tags([Tag::parse(["imeta", &format!("url /media/{hash}.jpg")]).unwrap()])
        .sign_with_keys(&Keys::generate())
        .unwrap();
        assert_eq!(
            reference_hashes(&event, "https://local/media"),
            BTreeSet::from([hash])
        );
        assert_eq!(
            publication_hashes(&event, "https://local/media"),
            reference_hashes(&event, "https://local/media")
        );
    }
}
