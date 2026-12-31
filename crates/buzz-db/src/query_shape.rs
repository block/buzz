//! Which constraints a read used, without their values.
//!
//! A shape is the text a `#[datastore_span]` records as `db.query.shape` and
//! puts on its slow-operation warning. It has to be enough to match a slow
//! read to its SQL and safe to export, so it holds only:
//!
//! - event kinds, bounded by the registry
//!   ([`buzz_core::kind::registered_kind_label`])
//! - tag names, limited to single letters and names the relay chose
//! - sizes, rounded up to a power of ten ([`Count`])
//!
//! Never a pubkey, event id, channel id, tag value, timestamp or search text.
//!
//! Each `Display` below destructures its query, so a new field does not
//! compile until someone decides whether it belongs in the shape.

use std::fmt;

use crate::event::{page_limit, EventQuery};
use crate::search::{page_bounds, ChannelScope, PageBounds, SearchQuery};

/// Kinds a shape lists before it only counts the rest.
const MAX_KINDS: usize = 8;

/// Tag names longer than one letter that the relay itself puts in a query.
const LONG_TAG_NAMES: [&str; 1] = ["buzz-channel"];

/// A size as `0`, `1`, or the power of ten it does not exceed, so reads that
/// differ only slightly in size share one shape.
pub(crate) struct Count(pub(crate) usize);

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            0 => "0",
            1 => "1",
            2..=10 => "<=10",
            11..=100 => "<=100",
            101..=1_000 => "<=1000",
            1_001..=10_000 => "<=10000",
            _ => ">10000",
        })
    }
}

fn write_kinds(f: &mut fmt::Formatter<'_>, kinds: Option<&[i32]>) -> fmt::Result {
    let Some(kinds) = kinds else {
        return f.write_str("kinds=any");
    };
    f.write_str("kinds=")?;
    for (i, kind) in kinds.iter().take(MAX_KINDS).enumerate() {
        if i > 0 {
            f.write_str(",")?;
        }
        f.write_str(&buzz_core::kind::registered_kind_label(*kind))?;
    }
    match kinds.len().saturating_sub(MAX_KINDS) {
        0 => Ok(()),
        more => write!(f, ",+{}", Count(more)),
    }
}

fn write_tag(f: &mut fmt::Formatter<'_>, name: &str, values: usize) -> fmt::Result {
    let is_letter = name.len() == 1 && name.bytes().all(|b| b.is_ascii_alphabetic());
    let name = if is_letter || LONG_TAG_NAMES.contains(&name) {
        name
    } else {
        "other"
    };
    write!(f, " #{name}={}", Count(values))
}

/// The shape of an [`EventQuery`] page read: [`EventFilterShape`], then the
/// page the SQL asks for.
pub(crate) struct EventQueryShape<'a>(pub(crate) &'a EventQuery);

impl fmt::Display for EventQueryShape<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let q = self.0;
        EventFilterShape(q).fmt(f)?;
        if q.before_id.is_some() {
            f.write_str(" before_id")?;
        }
        if let Some(offset) = q.offset.filter(|offset| *offset > 0) {
            write!(f, " offset={}", size(offset))?;
        }
        write!(f, " limit={}", size(page_limit(q)))
    }
}

fn size(value: i64) -> Count {
    Count(usize::try_from(value).unwrap_or(0))
}

/// The constraints in an [`EventQuery`]'s SQL, and the whole shape of a
/// count, which ignores the page. A filter part the caller applies after the
/// read is not in the query, so not here.
///
/// `d_tag=` is the indexed column and `#d=` a match on the JSON tags. The SQL
/// tests `reader` only when the kinds can include shared-gated or author-only
/// ones.
pub(crate) struct EventFilterShape<'a>(pub(crate) &'a EventQuery);

impl fmt::Display for EventFilterShape<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let EventQuery {
            community_id: _,
            channel_id,
            kinds,
            pubkey,
            since,
            until,
            limit: _,
            offset: _,
            p_tag_hex,
            d_tag,
            d_tags,
            before_id: _,
            global_only,
            authors,
            ids,
            e_tags,
            a_tags,
            d_tag_values,
            custom_tag,
            tag_values,
            channel_ids,
            channel_ids_include_global,
            max_limit: _,
            reader,
            git_reader,
            notice_channel_types: _,
            exact_match,
        } = self.0;

        write_kinds(f, kinds.as_deref())?;
        if pubkey.is_some() {
            f.write_str(" authors=1")?;
        }
        if let Some(authors) = authors {
            write!(f, " authors={}", Count(authors.len()))?;
        }
        if let Some(ids) = ids {
            write!(f, " ids={}", Count(ids.len()))?;
        }
        if d_tag.is_some() {
            f.write_str(" d_tag=1")?;
        }
        if let (None, Some(values)) = (d_tag, d_tags) {
            write!(f, " d_tag={}", Count(values.len()))?;
        }
        if p_tag_hex.is_some() {
            write_tag(f, "p", 1)?;
        }
        for (name, values) in [("d", d_tag_values), ("e", e_tags), ("a", a_tags)] {
            if let Some(values) = values {
                write_tag(f, name, values.len())?;
            }
        }
        if let Some((name, _)) = custom_tag {
            write_tag(f, name, 1)?;
        }
        for (name, values) in tag_values {
            write_tag(f, name, values.len())?;
        }
        if channel_id.is_some() {
            f.write_str(" channel=1")?;
        } else if *global_only {
            f.write_str(" channel=global")?;
        }
        if let Some(channels) = channel_ids {
            let global = if *channel_ids_include_global {
                "+global"
            } else {
                ""
            };
            write!(f, " channels={}{global}", Count(channels.len()))?;
        }
        for (set, name) in [
            (since.is_some(), " since"),
            (until.is_some(), " until"),
            (reader.is_some(), " reader"),
            (git_reader.is_some(), " git_reader"),
            (*exact_match, " exact"),
        ] {
            if set {
                f.write_str(name)?;
            }
        }
        Ok(())
    }
}

/// The shape of a [`SearchQuery`]. The text is only counted, in words.
pub(crate) struct SearchQueryShape<'a> {
    pub(crate) query: &'a SearchQuery,
    /// Whether the SQL also tests Git visibility.
    pub(crate) git_reader: bool,
}

impl fmt::Display for SearchQueryShape<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let SearchQuery {
            community: _,
            q,
            channel_scope,
            kinds,
            authors,
            since,
            until,
            page: _,
            per_page: _,
            mode,
            sort,
            from,
            has,
        } = self.query;
        // An empty list filters nothing here; in an event read it matches nothing.
        let kinds = kinds.as_deref().filter(|kinds| !kinds.is_empty());
        let PageBounds { page, per_page, .. } = page_bounds(self.query);

        write_kinds(f, kinds)?;
        write!(f, " mode={mode:?} sort={sort:?} words={}", Words(q))?;
        if let Some(authors) = authors {
            write!(f, " authors={}", Count(authors.len()))?;
        }
        match channel_scope {
            ChannelScope::Any => {}
            ChannelScope::ChannelLessOnly => f.write_str(" channel=global")?,
            ChannelScope::Channels(ids) => write!(f, " channels={}", Count(ids.len()))?,
            ChannelScope::ChannelsOrChannelLess(ids) => {
                write!(f, " channels={}+global", Count(ids.len()))?;
            }
        }
        for (set, name) in [
            (since.is_some(), " since"),
            (until.is_some(), " until"),
            (from.is_some(), " from"),
            (!has.is_empty(), " has"),
            (self.git_reader, " git_reader"),
        ] {
            if set {
                f.write_str(name)?;
            }
        }
        write!(
            f,
            " page={} limit={}",
            Count(page as usize),
            Count(per_page as usize)
        )
    }
}

/// How many words a search text has, as a [`Count`].
pub(crate) struct Words<'a>(pub(crate) &'a str);

impl fmt::Display for Words<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Count(self.0.split_whitespace().count()).fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{SearchMode, SearchSort};
    use buzz_core::CommunityId;
    use uuid::Uuid;

    fn community() -> CommunityId {
        CommunityId::from_uuid(Uuid::from_u128(0xfeed))
    }

    fn shape(edit: impl FnOnce(&mut EventQuery)) -> String {
        let mut q = EventQuery::for_community(community());
        edit(&mut q);
        EventQueryShape(&q).to_string()
    }

    #[test]
    fn event_shape_names_the_artifact_lookup() {
        let shape = shape(|q| {
            q.kinds = Some(vec![45010]);
            q.pubkey = Some(vec![7; 32]);
            q.d_tag_values = Some(vec![Uuid::from_u128(1).to_string()]);
            q.channel_ids = Some(vec![Uuid::from_u128(2); 10_001]);
            q.limit = Some(1);
        });
        assert_eq!(
            shape,
            "kinds=45010 authors=1 #d=1 channels=>10000+global limit=1"
        );
    }

    /// Every constraint shows, and none of its values do.
    #[test]
    fn event_shape_shows_each_constraint_and_no_value() {
        const SECRET: &str = "secret";
        let secrets = |n: usize| Some(vec![SECRET.to_owned(); n]);
        let at = chrono::DateTime::from_timestamp(1_234_567_890, 0);
        let shape = shape(|q| {
            q.kinds = Some(vec![9, 1_234_567]);
            q.authors = Some(vec![SECRET.into(); 2]);
            q.ids = Some(vec![SECRET.into(); 20]);
            q.d_tags = secrets(200);
            q.p_tag_hex = Some(SECRET.into());
            q.d_tag_values = secrets(3);
            q.e_tags = secrets(1);
            q.a_tags = secrets(0);
            q.custom_tag = Some(("buzz-channel".into(), SECRET.into()));
            q.tag_values = vec![
                ("P".into(), vec![SECRET.into()]),
                (SECRET.into(), vec![SECRET.into(); 2]),
            ];
            q.channel_id = Some(Uuid::from_u128(0xabc));
            q.channel_ids = Some(vec![Uuid::from_u128(0xabc)]);
            q.channel_ids_include_global = false;
            q.since = at;
            q.until = at;
            q.before_id = Some(SECRET.into());
            q.reader = Some(SECRET.into());
            q.exact_match = true;
            q.offset = Some(5_000);
            q.limit = Some(5);
        });
        assert_eq!(
            shape,
            "kinds=9,other authors=<=10 ids=<=100 d_tag=<=1000 #p=1 #d=<=10 #e=1 #a=0 \
             #buzz-channel=1 #P=1 #other=<=10 channel=1 channels=1 since until reader exact \
             before_id offset=<=10000 limit=<=10"
        );
    }

    #[test]
    fn long_kind_lists_are_cut() {
        assert_eq!(
            shape(|q| q.kinds = Some(vec![1; 12])),
            "kinds=1,1,1,1,1,1,1,1,+<=10 limit=<=100"
        );
    }

    /// A shape shows the page the SQL asks for, which the relay defaults and
    /// caps, and a count has none.
    #[test]
    fn event_shape_shows_the_page_that_runs() {
        assert_eq!(shape(|_| {}), "kinds=any limit=<=100");
        assert_eq!(
            shape(|q| (q.limit, q.max_limit, q.offset) = (Some(500), Some(10), Some(0))),
            "kinds=any limit=<=10"
        );
        let mut q = EventQuery::for_community(community());
        q.until = chrono::DateTime::from_timestamp(1, 0);
        q.before_id = Some(vec![7; 32]);
        (q.limit, q.offset) = (Some(5), Some(5));
        assert_eq!(EventFilterShape(&q).to_string(), "kinds=any until");
    }

    #[test]
    fn event_shape_shows_the_git_visibility_test() {
        assert_eq!(
            shape(|q| {
                q.git_reader = Some(crate::git_visibility::Reader {
                    pubkey: [7; 32],
                    channel_ids: Some(vec![Uuid::from_u128(1)]),
                });
            }),
            "kinds=any git_reader limit=<=100"
        );
    }

    /// Where the SQL uses only one of two fields, so does the shape.
    #[test]
    fn event_shape_follows_the_sql_precedence() {
        assert_eq!(
            shape(|q| {
                q.d_tag = Some("a".into());
                q.d_tags = Some(vec!["b".into(); 20]);
                q.channel_id = Some(Uuid::from_u128(1));
                q.global_only = true;
            }),
            "kinds=any d_tag=1 channel=1 limit=<=100"
        );
        assert_eq!(
            shape(|q| q.global_only = true),
            "kinds=any channel=global limit=<=100"
        );
    }

    #[test]
    fn search_shape_counts_the_text() {
        let mut query = SearchQuery {
            community: community(),
            q: "quarterly secret plan".into(),
            channel_scope: ChannelScope::ChannelsOrChannelLess(vec![Uuid::from_u128(1); 50]),
            kinds: Some(vec![9]),
            authors: Some(vec![vec![7; 32]]),
            since: Some(1_234_567_890),
            until: None,
            page: 1,
            per_page: 20,
            mode: SearchMode::FullText,
            sort: SearchSort::Relevance,
            from: None,
            has: Vec::new(),
        };
        let shape =
            |query: &SearchQuery, git_reader| SearchQueryShape { query, git_reader }.to_string();
        assert_eq!(
            shape(&query, false),
            "kinds=9 mode=FullText sort=Relevance words=<=10 authors=1 channels=<=100+global \
             since page=1 limit=<=100"
        );
        assert!(shape(&query, true).contains(" since git_reader page=1 "));

        query.kinds = Some(Vec::new());
        assert!(shape(&query, false).starts_with("kinds=any mode="));

        // The page the SQL asks for, not the one the caller sent.
        (query.page, query.per_page) = (0, 0);
        assert!(shape(&query, false).ends_with(" page=1 limit=<=100"));
        query.per_page = u32::MAX;
        assert!(shape(&query, false).ends_with(" page=1 limit=<=1000"));
    }
}
