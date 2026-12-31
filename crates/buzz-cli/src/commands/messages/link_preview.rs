use super::CliError;
use nostr::Tag;
use std::collections::HashSet;

const MAX_SNAPSHOTS: usize = 8;
const MAX_TITLE: usize = 300;
const MAX_SITE: usize = 100;
const MAX_DESCRIPTION: usize = 1000;

fn valid_text(value: &str, max: usize, allow_newlines: bool) -> bool {
    value.len() <= max
        && !value
            .chars()
            .any(|character| character.is_control() && !(allow_newlines && character == '\n'))
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

fn valid_media_pair(url: &str, hash: &str, relay_base: &url::Url) -> bool {
    if url.is_empty() && hash.is_empty() {
        return true;
    }
    if url.is_empty() || !valid_sha256(hash) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if parsed.origin() != relay_base.origin()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(filename) = parsed.path().strip_prefix("/media/") else {
        return false;
    };
    let Some((path_hash, ext)) = filename.split_once('.') else {
        return false;
    };
    path_hash == hash && matches!(ext, "jpg" | "png" | "gif" | "webp")
}

/// Validate sender-provided v1 snapshots before any relay queries or uploads.
pub(super) fn parse(values: &[String], relay: &str, content: &str) -> Result<Vec<Tag>, CliError> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    if values.len() > MAX_SNAPSHOTS {
        return Err(CliError::Usage(format!(
            "at most {MAX_SNAPSHOTS} --link-preview snapshots are allowed"
        )));
    }
    let base = url::Url::parse(relay).map_err(|_| CliError::Usage("invalid relay URL".into()))?;
    let mut seen = HashSet::new();
    let mut tags = Vec::new();
    for value in values {
        let parts: [String; 11] = serde_json::from_str(value)
            .map_err(|e| CliError::Usage(format!("invalid --link-preview JSON: {e}")))?;
        let [name, kind, version, canonical, title, site, description, image, image_hash, favicon, favicon_hash] =
            &parts;
        if name != "link-preview" || kind != "snapshot" || version != "1" {
            return Err(CliError::Usage(
                "--link-preview requires a v1 snapshot tag".into(),
            ));
        }
        if !url::Url::parse(canonical).is_ok_and(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        }) || !seen.insert(canonical.clone())
            || !content.contains(canonical)
        {
            return Err(CliError::Usage(
                "--link-preview requires a unique canonical HTTPS URL in the message".into(),
            ));
        }
        if !valid_text(title, MAX_TITLE, false)
            || !valid_text(site, MAX_SITE, false)
            || !valid_text(description, MAX_DESCRIPTION, true)
        {
            return Err(CliError::Usage(
                "invalid --link-preview title, site or description".into(),
            ));
        }
        if !valid_media_pair(image, image_hash, &base)
            || !valid_media_pair(favicon, favicon_hash, &base)
        {
            return Err(CliError::Usage(
                "--link-preview media must match a relay image URL and SHA-256".into(),
            ));
        }
        tags.push(
            Tag::parse(parts)
                .map_err(|e| CliError::Usage(format!("invalid --link-preview: {e}")))?,
        );
    }
    Ok(tags)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn enforces_snapshot_count_and_metadata_limits() {
        let relay = "https://relay.example.org";
        let urls: Vec<_> = (0..9).map(|i| format!("https://example.org/{i}")).collect();
        let content = urls.join(" ");
        let mut snapshots: Vec<_> = urls
            .iter()
            .map(|url| {
                serde_json::json!([
                    "link-preview",
                    "snapshot",
                    "1",
                    url,
                    "é".repeat(150),
                    "s".repeat(100),
                    "d".repeat(1000),
                    "",
                    "",
                    "",
                    ""
                ])
                .to_string()
            })
            .collect();
        assert!(parse(&snapshots[..8], relay, &content).is_ok());
        assert!(parse(&snapshots, relay, &content).is_err());
        let mut tag: Vec<String> = serde_json::from_str(&snapshots.remove(0)).unwrap();
        for (index, invalid) in [
            (4, "é".repeat(151)),
            (5, "s".repeat(101)),
            (6, "d".repeat(1001)),
            (4, "bad\ntitle".into()),
            (6, "bad\ttext".into()),
        ] {
            let original = std::mem::replace(&mut tag[index], invalid);
            assert!(parse(&[serde_json::to_string(&tag).unwrap()], relay, &content).is_err());
            tag[index] = original;
        }
    }
}
