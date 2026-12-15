//! `messages send --mention-group`: a message mentions a group with a
//! `["g", <group id>]` tag and `@<handle>` in its text, and the relay
//! notifies the group's current members.

use uuid::Uuid;

use super::mention_render;

/// Byte ranges of `content` where `@handle` reads as a mention of one of
/// `handles`: at a mention start outside code, in any case, and not
/// continued by more of a handle.
fn group_mention_ranges(content: &str, handles: &[&str]) -> Vec<(usize, usize, usize)> {
    mention_render::mention_starts(content)
        .into_iter()
        .filter_map(|start| {
            let rest = &content[start + 1..];
            handles.iter().enumerate().find_map(|(which, handle)| {
                let len = mention_render::ci_len(rest, handle)?;
                mention_render::ends_cleanly(&rest[len..], true).then_some((
                    which,
                    start,
                    start + 1 + len,
                ))
            })
        })
        .collect()
}

/// `content` with `@handle` added at the end for each group it does not
/// mention yet, so every `g` tag shows in the text. A usage error when an
/// added handle would still not show, as at the end of an unclosed code
/// block.
pub(super) fn with_group_handles(
    content: &str,
    groups: &[(String, Uuid)],
) -> Result<String, crate::error::CliError> {
    let handles: Vec<&str> = groups.iter().map(|(handle, _)| handle.as_str()).collect();
    let shown = |text: &str| -> Vec<usize> {
        group_mention_ranges(text, &handles)
            .into_iter()
            .map(|(which, _, _)| which)
            .collect()
    };
    let already = shown(content);
    let mut out = content.to_owned();
    for (which, handle) in handles.iter().enumerate() {
        if already.contains(&which) {
            continue;
        }
        if !(out.is_empty() || out.ends_with(char::is_whitespace)) {
            out.push(' ');
        }
        out.push('@');
        out.push_str(handle);
    }
    let now = shown(&out);
    match handles.iter().enumerate().find(|(which, _)| !now.contains(which)) {
        Some((_, handle)) => Err(crate::error::CliError::Usage(format!(
            "@{handle} would not show as a mention at the end of the text; write @{handle} outside code"
        ))),
        None => Ok(out),
    }
}

/// `content` with each group mention blanked to the same byte length, for
/// reading the people it mentions: an `@handle` names the group, not a
/// member, so `@design Team` never tags a member named "Design Team".
/// Offsets stay put, and the blank is a space and then `_`: an `@` right
/// after it still follows a word character, so that `@` starts no mention.
pub(super) fn without_group_mentions(content: &str, groups: &[(String, Uuid)]) -> String {
    let handles: Vec<&str> = groups.iter().map(|(handle, _)| handle.as_str()).collect();
    let mut out = content.to_owned();
    for (_, start, end) in group_mention_ranges(content, &handles) {
        out.replace_range(start..end, &format!(" {}", "_".repeat(end - start - 1)));
    }
    out
}

/// The `g` tags for `groups`.
pub(super) fn group_mention_tags(
    groups: &[(String, Uuid)],
) -> Result<Vec<nostr::Tag>, crate::error::CliError> {
    groups
        .iter()
        .map(|(_, id)| {
            buzz_sdk::group_mention_tag(*id)
                .map_err(|e| crate::error::CliError::Other(format!("group mention tag: {e}")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(handles: &[&str]) -> Vec<(String, Uuid)> {
        handles
            .iter()
            .map(|h| (h.to_string(), Uuid::new_v4()))
            .collect()
    }

    #[test]
    fn adds_only_the_handles_the_text_lacks() {
        let g = groups(&["design", "ops"]);
        let add = |text: &str| with_group_handles(text, &g).unwrap();
        assert_eq!(add("hi @Design!"), "hi @Design! @ops");
        assert_eq!(add(""), "@design @ops");
        assert_eq!(add("ping\n"), "ping\n@design @ops");
        // Code, a longer handle and an email are not mentions.
        assert_eq!(
            add("`@design` @design-team a@ops"),
            "`@design` @design-team a@ops @design @ops"
        );
        // Added inside an unclosed code block, it would not show.
        let error = with_group_handles("```\ncode", &g).unwrap_err();
        assert!(error.to_string().contains("outside code"), "{error}");
    }

    #[test]
    fn blanks_group_mentions_keeping_offsets() {
        let g = groups(&["design"]);
        let content = "@alice and @DESIGN, not @designers or `@design`";
        let masked = without_group_mentions(content, &g);
        assert_eq!(masked.len(), content.len());
        assert_eq!(masked, "@alice and  ______, not @designers or `@design`");
        // An `@` right after the group still starts no mention, and a
        // longer name starting with the handle reads as the group.
        let masked = without_group_mentions("@design@alice @design Team", &g);
        assert_eq!(masked, " ______@alice  ______ Team");
        assert_eq!(mention_render::mention_starts(&masked), Vec::<usize>::new());
        assert_eq!(
            mention_render::mention_starts("@design@alice"),
            vec![0],
            "the original reads only the group"
        );
    }
}
