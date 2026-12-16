//! The deleted user's own rows of the per-user indexes.
//!
//! `user_mentions` and `user_channels` are keyed by the user, so these rows are
//! deleted in transactions of that user's own (`WriteScope::User`), never
//! inside the channel- or community-keyed batches of the other tables. Rows of
//! other users that point at events this user authored are queued for cleanup
//! where those events' mention rows are deleted.

use super::*;
use buzz_core::CommunityId;

/// A per-user index whose rows account deletion removes.
#[derive(Clone, Copy)]
pub(super) enum UserIndex {
    Mentions,
    Channels,
}

impl UserIndex {
    pub(super) const ALL: [Self; 2] = [Self::Mentions, Self::Channels];

    fn table(self) -> &'static str {
        match self {
            Self::Mentions => "user_mentions",
            Self::Channels => "user_channels",
        }
    }

    async fn count(self, conn: &mut PgConnection, community: Uuid, pubkey: &str) -> Result<i64> {
        match self {
            Self::Mentions => crate::user_mentions::count_user_rows(conn, community, pubkey).await,
            Self::Channels => crate::user_channels::count_user_rows(conn, community, pubkey).await,
        }
    }

    async fn delete(self, tx: &mut crate::CommunityTx, pubkey: &str, limit: i64) -> Result<u64> {
        match self {
            Self::Mentions => crate::user_mentions::delete_user_rows(tx, pubkey, limit).await,
            Self::Channels => crate::user_channels::delete_user_rows(tx, pubkey, limit).await,
        }
    }
}

impl UserDeletionStore {
    /// Delete the target's rows, one bounded transaction at a time. Stops at
    /// the invocation's row budget and says so in the summary.
    pub(super) async fn delete_user_index(
        &self,
        index: UserIndex,
        options: &Options,
        writer: &mut impl Write,
        stage: Option<(&crate::entity_deletion::EntityLease, Uuid)>,
        summary: &mut AccountBatchSummary,
    ) -> Result<()> {
        self.delete_user_index_with(index, options, writer, stage, summary, || async {})
            .await
    }

    /// [`Self::delete_user_index`] for `user_mentions`.
    #[cfg(test)]
    pub(super) async fn delete_user_mentions(
        &self,
        options: &Options,
        writer: &mut impl Write,
        stage: Option<(&crate::entity_deletion::EntityLease, Uuid)>,
        summary: &mut AccountBatchSummary,
    ) -> Result<()> {
        self.delete_user_index(UserIndex::Mentions, options, writer, stage, summary)
            .await
    }

    #[cfg(test)]
    pub(super) async fn delete_user_mentions_with<F, Fut>(
        &self,
        options: &Options,
        writer: &mut impl Write,
        stage: Option<(&crate::entity_deletion::EntityLease, Uuid)>,
        summary: &mut AccountBatchSummary,
        after_checks: F,
    ) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        self.delete_user_index_with(
            UserIndex::Mentions,
            options,
            writer,
            stage,
            summary,
            after_checks,
        )
        .await
    }

    /// [`Self::delete_user_index`], running `after_checks` in each chunk's
    /// transaction after the lease and ownership checks and before the
    /// delete. Tests use it to change the world at the one point where a
    /// stale invocation could still commit.
    async fn delete_user_index_with<F, Fut>(
        &self,
        index: UserIndex,
        options: &Options,
        writer: &mut impl Write,
        stage: Option<(&crate::entity_deletion::EntityLease, Uuid)>,
        summary: &mut AccountBatchSummary,
        after_checks: F,
    ) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let Some(community) = options.community else {
            return Ok(());
        };
        let community_id = CommunityId::from_uuid(community);
        let key = nostr::PublicKey::from_hex(&options.pubkey)
            .map_err(|_| invalid("invalid mentions target"))?;
        loop {
            // The checks and the delete share one transaction, as in the
            // other batches: the lease and the agent set are checked, and the
            // agent rows stay locked, until this chunk commits. The
            // transaction is then admitted as the user's own.
            let mut tx = self.pool.begin().await?;
            timeouts(&mut tx).await?;
            if let Some((lease, id)) = stage {
                validate_stage(&mut tx, lease, id, options).await?;
            }
            crate::deletion::guard_community_write(&mut tx, community_id).await?;
            ownership::recheck(&mut tx, options, true).await?;
            let remaining = index.count(&mut tx, community, &options.pubkey).await?;
            if remaining == 0 {
                tx.commit().await?;
                return Ok(());
            }
            if summary.items == options.max_items {
                summary.supported_scope_exhausted = false;
                tx.rollback().await?;
                return Ok(());
            }
            let limit = i64::from(options.batch_size)
                .min(i64::from(options.max_items.saturating_sub(summary.items)));
            after_checks().await;
            let mut user_tx = crate::CommunityTx::admit(
                tx,
                &crate::deletion::DeletionStore::new(self.pool.clone()),
                crate::WriteScope::User(community_id, key),
            )
            .await?;
            let deleted = index.delete(&mut user_tx, &options.pubkey, limit).await?;
            if let Some((lease, id)) = stage {
                validate_stage(user_tx.conn(), lease, id, options).await?;
            }
            user_tx.commit().await?;
            if deleted == 0 {
                return Ok(());
            }
            summary.items += deleted as u32;
            summary.batches += 1;
            line(
                writer,
                &json!({"record":"batch_committed","number":summary.batches,
                "table":index.table(),"action":"delete","items":deleted}),
            )?;
        }
    }

    /// Delete the selected `event_mentions` rows of the user's personal events
    /// and queue the cleanup of their index rows, in one admitted transaction.
    /// The index rows belong to the mentioned users, so this transaction does
    /// not touch them; the worker reconciles each from the queued item.
    pub(super) async fn mutate_mentions(
        &self,
        tx: sqlx::Transaction<'static, sqlx::Postgres>,
        options: &Options,
        op: &Operation,
        keys: &[Value],
        stage: Option<(&crate::entity_deletion::EntityLease, Uuid)>,
    ) -> Result<()> {
        let community = options
            .community
            .ok_or_else(|| invalid("event mention cleanup needs a community"))?;
        let mut tx = crate::CommunityTx::admit(
            tx,
            &crate::deletion::DeletionStore::new(self.pool.clone()),
            crate::WriteScope::Community(CommunityId::from_uuid(community)),
        )
        .await?;
        let deleted = Self::delete_event_mentions(&mut tx, options, op, keys).await?;
        crate::user_mentions::stage_removed(
            &mut tx,
            &crate::user_mentions::removed_from_rows(deleted),
        )
        .await?;
        if let Some((lease, id)) = stage {
            validate_stage(tx.conn(), lease, id, options).await?;
        }
        tx.commit().await
    }

    /// Delete the one `event_mentions` row each key selects, and return them.
    async fn delete_event_mentions(
        tx: &mut crate::CommunityTx,
        options: &Options,
        op: &Operation,
        keys: &[Value],
    ) -> Result<Vec<crate::user_mentions::MentionRow>> {
        // scope-lint: manual: OPERATIONS run with community_id=$1 and the fragments come from OPERATIONS
        let sql = format!(
            "DELETE FROM event_mentions WHERE {} AND ({}) AND ({}) \
             RETURNING event_id, event_created_at, channel_id, pubkey_hex",
            options.scope_sql(),
            op.selector,
            op.identity
        );
        let mut deleted = Vec::new();
        for key in keys {
            let rows: Vec<crate::user_mentions::MentionRow> =
                sqlx::query_as(sqlx::AssertSqlSafe(sql.clone()))
                    .bind(options.community)
                    .bind(&options.pubkey)
                    .bind(key)
                    .fetch_all(tx.conn())
                    .await?;
            if rows.len() != 1 {
                return Err(invalid("selected row changed; current batch rolled back"));
            }
            deleted.extend(rows);
        }
        Ok(deleted)
    }

    /// Print what [`Self::delete_user_index`] would delete.
    pub(super) async fn preview_user_index(
        index: UserIndex,
        conn: &mut PgConnection,
        options: &Options,
        writer: &mut impl Write,
        summary: &mut AccountBatchSummary,
    ) -> Result<()> {
        let Some(community) = options.community else {
            return Ok(());
        };
        let rows = index.count(conn, community, &options.pubkey).await?;
        let budget = i64::from(options.max_items.saturating_sub(summary.items));
        let counted = rows.min(budget);
        if counted > 0 {
            summary.batches += (counted as u32).div_ceil(u32::from(options.batch_size));
            summary.items += counted as u32;
            line(
                writer,
                &json!({"record":"proposed_batch","community":community,
                "table":index.table(),"action":"delete","count":counted}),
            )?;
        }
        if rows > budget {
            summary.supported_scope_exhausted = false;
        }
        Ok(())
    }

    /// Fail if the target still has rows.
    pub(super) async fn verify_user_index(
        index: UserIndex,
        conn: &mut PgConnection,
        options: &Options,
    ) -> Result<()> {
        let Some(community) = options.community else {
            return Ok(());
        };
        if index.count(conn, community, &options.pubkey).await? != 0 {
            return Err(invalid("supported rows remain; rerun to resume"));
        }
        Ok(())
    }
}
