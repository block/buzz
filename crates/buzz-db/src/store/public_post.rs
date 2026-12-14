use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::Row;

use super::{channel::LISTED_CHANNEL_SQL, media::edit_target};
use crate::{Db, DbError, Result, Scope};

/// The latest post in a public channel, with the text of its latest live edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicPost {
    /// Event ID.
    pub id: Vec<u8>,
    /// The post's own creation time; edits never move it.
    pub created_at: DateTime<Utc>,
    /// The text clients show for the post.
    pub content: String,
}

impl Db {
    /// Read the latest visible post in a listed public stream or forum.
    /// The channel, post and edit must qualify in the same writer snapshot.
    #[datastore_span(name = "latest_public_channel_post", system = "postgresql")]
    pub async fn latest_public_channel_post(&self, scope: Scope) -> Result<Option<PublicPost>> {
        use buzz_core::kind::{
            KIND_FORUM_POST, KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_DIFF,
            KIND_STREAM_MESSAGE_EDIT, KIND_STREAM_MESSAGE_V2,
        };

        let (community, channel) = scope.channel_key()?;
        let mut writer = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        // Select from the public channel first so an empty public channel is
        // distinguishable from a missing, unlisted or private one.
        // The latest live edit is the text clients show, read through the
        // partial `idx_events_media_edit_target`, whose predicate needs the
        // literal kind.
        // scope-lint: manual: channels and both events reads bind community_id = $1
        let sql = format!(
            "WITH public_channel AS (
                 SELECT channel_type FROM channels
                 WHERE community_id = $1 AND id = $2 AND {LISTED_CHANNEL_SQL}
             )
             SELECT post.id, post.created_at, COALESCE(edit.content, post.content) AS content
             FROM public_channel c
             LEFT JOIN LATERAL (
                 SELECT id, created_at, content FROM events
                 WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL
                   AND kind = ANY(CASE WHEN c.channel_type = 'forum' THEN $3 ELSE $4 END)
                 ORDER BY created_at DESC, id ASC LIMIT 1
             ) post ON true
             LEFT JOIN LATERAL (
                 SELECT ed.content FROM events ed
                 WHERE ed.community_id = $1 AND ed.channel_id = $2
                   AND ed.kind = {KIND_STREAM_MESSAGE_EDIT} AND ed.deleted_at IS NULL
                   AND {target} = post.id
                 ORDER BY ed.created_at DESC, ed.id DESC LIMIT 1
             ) edit ON true",
            target = edit_target("ed"),
        );
        // scope-lint: manual: LISTED_CHANNEL_SQL adds visibility and type to the scoped channel lookup
        let query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind([KIND_FORUM_POST as i32])
            .bind([
                KIND_STREAM_MESSAGE as i32,
                KIND_STREAM_MESSAGE_V2 as i32,
                KIND_STREAM_MESSAGE_DIFF as i32,
            ]);
        let rows = crate::event::fetch_with_read_deadline(
            &mut writer,
            query,
            crate::event::ReadDeadline::PerRead,
        )
        .await?;
        let row = rows.first().ok_or(DbError::ChannelNotFound(channel))?;
        let id: Option<Vec<u8>> = row.try_get("id")?;
        let created_at: Option<DateTime<Utc>> = row.try_get("created_at")?;
        let content: Option<String> = row.try_get("content")?;
        Ok(id
            .zip(created_at)
            .zip(content)
            .map(|((id, created_at), content)| PublicPost {
                id,
                created_at,
                content,
            }))
    }
}
