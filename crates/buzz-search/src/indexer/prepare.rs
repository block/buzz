//! Getting the writable generations ready for a pass: recording the first
//! one on a fresh deployment, creating a recorded index, and backing off a
//! `building` generation that fails so indexing into `active` goes on.

use std::time::Duration;

use buzz_db::search_index::{self, IndexGeneration, IndexState};
use tracing::{debug, error, info, warn};

use super::{
    BuildingBackoff, Indexer, IndexerError, LeaseGuard, PassOutcome, Target, UNAVAILABLE_GAUGE,
};
use crate::opensearch::{
    supported_versions_text, supports_mapping_version, WriteAlias, MAPPING_VERSION,
};
use crate::SearchError;

/// Back off `building` generation `$generation` in `$backoff`, warn why with
/// the given extra fields and message, and evaluate to the result that skips
/// the generation for this pass so active indexing continues.
macro_rules! defer_building {
    ($backoff:expr, $generation:ident, $($fields:tt)+) => {{
        let wait = $backoff.record_failure($generation.generation);
        warn!(
            index = %$generation.index_name,
            generation = $generation.generation,
            backoff_ms = wait.as_millis() as u64,
            $($fields)+
        );
        Ok(Ok(None))
    }};
}

impl Indexer {
    /// Every recorded writable generation (`active` and `building`), for the
    /// one-shot passes tests drive directly ([`Indexer::backfill`],
    /// [`Indexer::drain`] and [`Indexer::retry_parked`]). An error while no
    /// generation is active. Never records or creates an index.
    pub(super) async fn tool_targets(&self) -> Result<Vec<Target>, IndexerError> {
        let writable = self.generations.writable().await?;
        if !writable.iter().any(|g| g.state == IndexState::Active) {
            return Err(
                SearchError::Engine("no search index generation is recorded yet".into()).into(),
            );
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
    /// made ready: recorded (the first one on a fresh deployment) and created
    /// with its write alias.
    ///
    /// Only the `active` generation is required for the pass: an `active`
    /// index this relay cannot write is an error that sets
    /// [`UNAVAILABLE_GAUGE`] and stops the pass; a ready `active` index clears
    /// it. A `building` generation that is not yet created or broken is
    /// logged and omitted from the returned targets so live indexing
    /// into `active` never pauses or stops. (`complete_for_generations`
    /// narrows `NULL` rows to any writable generation omitted here.)
    pub(super) async fn prepare(
        &self,
        lease: &LeaseGuard,
        building_backoff: &BuildingBackoff,
    ) -> Result<Result<Vec<Target>, PassOutcome>, IndexerError> {
        let generations = &self.generations;
        let mut writable = generations.writable().await?;
        building_backoff.retain_generations(&writable);
        if !writable.iter().any(|g| g.state == IndexState::Active) {
            if !lease.is_live().await {
                return Ok(Err(PassOutcome::LeaseLost));
            }
            // First setup. Any progress left from an index that went away
            // described that one.
            let reset = self.outbox.backfill_reset().await?;
            info!(
                communities = reset,
                "no search index recorded; creating the first and backfilling every community"
            );
            self.publish_backfill_progress().await;
            if !lease.is_live().await {
                return Ok(Err(PassOutcome::LeaseLost));
            }
            let active = generations
                .register_first(
                    self.index.generation_names(search_index::FIRST_GENERATION),
                    MAPPING_VERSION as i32,
                )
                .await?;
            writable.push(active);
            writable.sort_by_key(|g| g.generation);
        }

        let mut targets = Vec::with_capacity(writable.len());
        for generation in writable {
            match self
                .prepare_generation(lease, building_backoff, generation)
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
                return defer_building!(
                    building_backoff,
                    generation,
                    error = %error,
                    "building search index is not ready; deferring it so active indexing continues"
                );
            }
            // An active index of another mapping version (or bad prefix) is
            // never written.
            Err(error) => return Err(unavailable(error)),
        };

        let alias_state = match index.write_alias_state().await {
            Ok(state) => state,
            Err(error) if is_building => {
                return defer_building!(
                    building_backoff,
                    generation,
                    error = %error,
                    "failed to check building search index; deferring it so active indexing continues"
                );
            }
            Err(error) => return Err(error.into()),
        };

        let alias = match alias_state {
            Ok(alias) => alias,
            Err(targets) if is_building => {
                return defer_building!(
                    building_backoff,
                    generation,
                    targets = ?targets,
                    "building search index write alias points elsewhere; deferring it so active indexing continues"
                );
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
                        return defer_building!(
                            building_backoff,
                            generation,
                            error = %error,
                            "failed to create building search index; deferring it so active indexing continues"
                        );
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            WriteAlias::Missing if is_building => {
                return defer_building!(
                    building_backoff,
                    generation,
                    "building search index is gone; deferring it so active indexing continues"
                );
            }
            WriteAlias::Missing => {
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} is gone; rows stay queued until an operator runs \
                     `buzz-admin search-index replace --active {}`",
                    generation.index_name, generation.generation
                ))));
            }
            WriteAlias::Detached if is_building => {
                return defer_building!(
                    building_backoff,
                    generation,
                    "building search index exists without its write alias; deferring it so active indexing continues"
                );
            }
            WriteAlias::Detached if generation.created_age.is_none() => {
                // Recorded, not yet created, and something else holds the
                // name: never write an index this relay did not create.
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} exists without its write alias before it was created",
                    generation.index_name
                ))));
            }
            WriteAlias::Detached => {
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} was created again without its write alias; rows stay \
                     queued until an operator runs `buzz-admin search-index replace --active {}`",
                    generation.index_name, generation.generation
                ))));
            }
        }

        if generation.created_age.is_none() {
            // The index exists now: record that. If the generation is no
            // longer writable (e.g. `abort` retired it while
            // we were creating the index), delete the orphan index and skip it.
            let still_writable = self.generations.mark_created(generation.generation).await?;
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
