//! Getting the writable generations ready for a pass: recording the first
//! one or adopting the index from before generations, creating a recorded
//! index, waiting out a new index's settle time, and backing off a
//! `building` generation that fails so indexing into `active` goes on.

use std::collections::HashSet;
use std::time::Duration;

use buzz_db::search_index::{self, IndexGeneration, IndexState};
use tracing::{debug, error, info, warn};

use super::{
    BuildingBackoff, Indexer, IndexerError, LeaseGuard, PassOutcome, Target, UNAVAILABLE_GAUGE,
};
use crate::opensearch::{
    supported_versions_text, supports_mapping_version, SearchIndex, WriteAlias, MAPPING_VERSION,
};
use crate::SearchError;

impl Indexer {
    /// Every recorded writable generation (`active` and `building`), adopting
    /// the index from before generations if none is recorded, for the public
    /// tool entry points ([`Indexer::drain`] and [`Indexer::retry_parked`]).
    /// Never creates an index or waits.
    pub(super) async fn tool_targets(&self) -> Result<Vec<Target>, IndexerError> {
        let mut writable = self.db.search_index_store().writable().await?;
        if !writable.iter().any(|g| g.state == IndexState::Active) {
            let adopted = self.adopt().await?.ok_or_else(|| {
                SearchError::Engine("no search index is recorded or found to adopt".into())
            })?;
            writable.push(adopted);
            writable.sort_by_key(|g| g.generation);
        }
        let mut targets = Vec::with_capacity(writable.len());
        for generation in writable {
            targets.push(self.tool_checked_target(generation).await?);
        }
        Ok(targets)
    }

    async fn tool_checked_target(
        &self,
        generation: IndexGeneration,
    ) -> Result<Target, IndexerError> {
        let target = self.checked(generation)?;
        if target.index.write_alias().await? != WriteAlias::Attached {
            return Err(SearchError::Engine(format!(
                "search index {} is not in place; an operator replaces it with \
                 `buzz-admin search-index replace`",
                target.generation.index_name
            ))
            .into());
        }
        Ok(target)
    }

    /// Record the index the alias from before generations points at as the
    /// first generation, if there is one, and return the active generation.
    /// Backfill progress without a generation belongs to it.
    ///
    /// The write alias is attached before the generation is recorded, so a
    /// recorded index found without it was created again by something else,
    /// such as a relay from before generations, under the reused name.
    async fn adopt(&self) -> Result<Option<IndexGeneration>, IndexerError> {
        let Some(name) = self.index.legacy_target().await? else {
            return Ok(None);
        };
        let version = mapping_version_of(&name).ok_or_else(|| {
            SearchError::Engine(format!("cannot read the mapping version of index {name}"))
        })?;
        let names = SearchIndex::adopted_names(&name);
        let adopted = self.index.at_names(&names, version);
        if adopted.write_alias().await? == WriteAlias::Detached {
            adopted.attach_write_alias().await?;
        }
        let active = self
            .db
            .search_index_store()
            .register_first(names, version, true)
            .await?;
        info!(index = %active.index_name, generation = active.generation, "recorded the search index");
        Ok(Some(active))
    }

    /// `generation` with a client aimed at it, if this relay writes its
    /// mapping version.
    fn checked(&self, generation: IndexGeneration) -> Result<Target, IndexerError> {
        self.index.check_prefix(&generation.index_name)?;
        if !supports_mapping_version(generation.mapping_version) {
            return Err(SearchError::Engine(format!(
                "search index {} has mapping version {}, this relay writes {}: \
                 run `buzz-admin search-index replace --active {}` at this version to rebuild it",
                generation.index_name,
                generation.mapping_version,
                supported_versions_text(),
                generation.generation
            ))
            .into());
        }
        Ok(Target {
            index: self.index.at(&generation),
            generation,
        })
    }

    /// Every writable generation (`active` and `building`) this pass writes,
    /// made ready: recorded (adopting the index from before generations, or
    /// recording the first one), created with its write alias, and at least
    /// the settle time old unless `settled` already names it.
    ///
    /// Only the `active` generation is required for the pass: an `active`
    /// index this relay cannot write is an error that sets
    /// [`UNAVAILABLE_GAUGE`] and stops the pass; a ready `active` index clears
    /// it. A `building` generation that is not yet created, still settling, or
    /// broken is logged and omitted from the returned targets so live indexing
    /// into `active` never pauses or stops. (`complete_for_generations`
    /// narrows `NULL` rows to any writable generation omitted here.)
    pub(super) async fn prepare(
        &self,
        lease: &LeaseGuard,
        settled: &mut HashSet<i64>,
        building_backoff: &BuildingBackoff,
    ) -> Result<Result<Vec<Target>, PassOutcome>, IndexerError> {
        let generations = self.db.search_index_store();
        let mut writable = generations.writable().await?;
        building_backoff.retain_generations(&writable);
        if !writable.iter().any(|g| g.state == IndexState::Active) {
            if !lease.is_live().await {
                return Ok(Err(PassOutcome::LeaseLost));
            }
            let active = match self.adopt().await? {
                Some(generation) => generation,
                None => {
                    // First setup: no index to adopt. Any progress left
                    // from an index that went away described that one.
                    let reset = self.db.search_outbox_store().backfill_reset().await?;
                    info!(
                        communities = reset,
                        "no search index recorded; creating the first and backfilling every community"
                    );
                    self.publish_backfill_progress().await;
                    if !lease.is_live().await {
                        return Ok(Err(PassOutcome::LeaseLost));
                    }
                    generations
                        .register_first(
                            self.index.generation_names(search_index::FIRST_GENERATION),
                            MAPPING_VERSION as i32,
                            false,
                        )
                        .await?
                }
            };
            writable.push(active);
            writable.sort_by_key(|g| g.generation);
        }

        let mut targets = Vec::with_capacity(writable.len());
        for generation in writable {
            match self
                .prepare_generation(lease, settled, building_backoff, generation)
                .await?
            {
                Ok(Some(target)) => targets.push(target),
                Ok(None) => {}
                Err(outcome) => return Ok(Err(outcome)),
            }
        }
        if !lease.is_live().await {
            return Ok(Err(PassOutcome::LeaseLost));
        }
        metrics::gauge!(UNAVAILABLE_GAUGE).set(0.0);
        Ok(Ok(targets))
    }

    async fn prepare_generation(
        &self,
        lease: &LeaseGuard,
        settled: &mut HashSet<i64>,
        building_backoff: &BuildingBackoff,
        mut generation: IndexGeneration,
    ) -> Result<Result<Option<Target>, PassOutcome>, IndexerError> {
        let is_building = generation.state == IndexState::Building;
        if is_building && building_backoff.is_deferred(generation.generation) {
            debug!(
                index = %generation.index_name,
                generation = generation.generation,
                "building search index is backed off; skipping it this pass so active indexing continues"
            );
            return Ok(Ok(None));
        }
        let index = match self.checked(generation.clone()) {
            Ok(target) => target.index,
            Err(error) if is_building => {
                let wait = building_backoff.record_failure(generation.generation);
                warn!(
                    index = %generation.index_name,
                    generation = generation.generation,
                    backoff_ms = wait.as_millis() as u64,
                    error = %error,
                    "building search index is not ready; deferring it so active indexing continues"
                );
                return Ok(Ok(None));
            }
            // An active index of another mapping version (or bad prefix) is
            // never written.
            Err(error) => return Err(unavailable(error)),
        };

        let alias_state = match index.write_alias_state().await {
            Ok(state) => state,
            Err(error) if is_building => {
                let wait = building_backoff.record_failure(generation.generation);
                warn!(
                    index = %generation.index_name,
                    generation = generation.generation,
                    backoff_ms = wait.as_millis() as u64,
                    error = %error,
                    "failed to check building search index; deferring it so active indexing continues"
                );
                return Ok(Ok(None));
            }
            Err(error) => return Err(error.into()),
        };

        let alias = match alias_state {
            Ok(alias) => alias,
            Err(targets) if is_building => {
                let wait = building_backoff.record_failure(generation.generation);
                warn!(
                    index = %generation.index_name,
                    generation = generation.generation,
                    backoff_ms = wait.as_millis() as u64,
                    targets = ?targets,
                    "building search index write alias points elsewhere; deferring it so active indexing continues"
                );
                return Ok(Ok(None));
            }
            Err(targets) => {
                return Err(unavailable(SearchError::Engine(format!(
                    "the write alias of search index {} points at {targets:?}; rows stay queued \
                     until an operator points it back or runs \
                     `buzz-admin search-index replace --active {}`",
                    generation.index_name, generation.generation
                ))));
            }
        };

        match alias {
            WriteAlias::Attached => {}
            WriteAlias::Missing if generation.created_age.is_none() => {
                // Recorded, not yet created (or the create's answer was lost,
                // which `create` tells apart). Nothing is backfilled into it
                // yet.
                self.publish_backfill_progress().await;
                if !lease.is_live().await {
                    return Ok(Err(PassOutcome::LeaseLost));
                }
                match index.create().await {
                    Ok(true) => {
                        info!(
                            index = %generation.index_name,
                            generation = generation.generation,
                            "created the search index"
                        );
                    }
                    Ok(false) => {}
                    Err(error) if is_building => {
                        let wait = building_backoff.record_failure(generation.generation);
                        warn!(
                            index = %generation.index_name,
                            generation = generation.generation,
                            backoff_ms = wait.as_millis() as u64,
                            error = %error,
                            "failed to create building search index; deferring it so active indexing continues"
                        );
                        return Ok(Ok(None));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            WriteAlias::Missing if is_building => {
                let wait = building_backoff.record_failure(generation.generation);
                warn!(
                    index = %generation.index_name,
                    generation = generation.generation,
                    backoff_ms = wait.as_millis() as u64,
                    "building search index is gone; deferring it so active indexing continues"
                );
                return Ok(Ok(None));
            }
            WriteAlias::Missing => {
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} is gone; rows stay queued until an operator runs \
                     `buzz-admin search-index replace --active {}`",
                    generation.index_name, generation.generation
                ))));
            }
            WriteAlias::Detached if is_building => {
                let wait = building_backoff.record_failure(generation.generation);
                warn!(
                    index = %generation.index_name,
                    generation = generation.generation,
                    backoff_ms = wait.as_millis() as u64,
                    "building search index exists without its write alias; deferring it so active indexing continues"
                );
                return Ok(Ok(None));
            }
            WriteAlias::Detached if generation.created_age.is_none() => {
                // Recorded, not yet created, and something else holds the
                // name: never adopt an index this relay did not create.
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} exists without its write alias before it was created",
                    generation.index_name
                ))));
            }
            WriteAlias::Detached => {
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} was created again without its write alias, as by a relay \
                     from before index generations; upgrade every relay, then run \
                     `buzz-admin search-index replace --active {}`",
                    generation.index_name, generation.generation
                ))));
            }
        }

        if generation.created_age.is_none() {
            // The index exists now: its settle time starts here. If the
            // generation is no longer writable (e.g. `abort` retired it while
            // we were creating the index), delete the orphan index and skip it.
            let still_writable = self
                .db
                .search_index_store()
                .mark_created(generation.generation)
                .await?;
            if !still_writable {
                warn!(
                    index = %generation.index_name,
                    generation = generation.generation,
                    "search index generation is no longer writable after index creation; deleting orphan index"
                );
                if let Err(err) = self.index.at(&generation).delete().await {
                    error!(
                        index = %generation.index_name,
                        generation = generation.generation,
                        error = %err,
                        "failed to delete orphan search index; delete it manually"
                    );
                }
                return Ok(Ok(None));
            }
            generation.created_age = Some(Duration::ZERO);
        }

        if !settled.contains(&generation.generation) {
            let age = generation.created_age.unwrap_or_default();
            if is_building {
                // Never pause live writes to `active` while a newly created
                // `building` generation settles: omit it until its age reaches
                // the settle time.
                if age < self.new_index_settle {
                    debug!(
                        index = %generation.index_name,
                        generation = generation.generation,
                        remaining_ms = self.new_index_settle.saturating_sub(age).as_millis() as u64,
                        "building search index is still settling; deferring writes to it"
                    );
                    return Ok(Ok(None));
                }
                settled.insert(generation.generation);
            } else {
                // Another relay may have created the active index and lost the
                // lease before its wait ended.
                tokio::time::sleep(self.new_index_settle.saturating_sub(age)).await;
                settled.insert(generation.generation);
            }
        }

        Ok(Ok(Some(Target { generation, index })))
    }
}

/// `error`, after reporting that the active index cannot be written.
fn unavailable(error: impl Into<IndexerError>) -> IndexerError {
    let error = error.into();
    metrics::gauge!(UNAVAILABLE_GAUGE).set(1.0);
    error!(%error, "search index unavailable; rows stay queued");
    error
}

/// The mapping version an index name carries: `...messages-v{N}`, possibly
/// followed by `-g{generation}-{suffix}`.
fn mapping_version_of(index_name: &str) -> Option<i32> {
    let (_, rest) = index_name.rsplit_once("messages-v")?;
    let digits = rest.split('-').next()?;
    digits.parse().ok().filter(|version| *version > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_names_carry_their_mapping_version() {
        assert_eq!(mapping_version_of("buzz-messages-v3"), Some(3));
        assert_eq!(mapping_version_of("test-x-messages-v12-g4"), Some(12));
        assert_eq!(mapping_version_of("buzz-messages"), None);
        assert_eq!(mapping_version_of("buzz-messages-v0"), None);
    }
}
