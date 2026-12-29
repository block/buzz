//! The index lifecycle: naming generations, creating, checking and
//! deleting an index, and its write alias.

use buzz_db::search_index::GenerationNames;
use opensearch::cat::CatIndicesParts;
use opensearch::indices::{
    IndicesCreateParts, IndicesDeleteParts, IndicesExistsParts, IndicesGetAliasParts,
    IndicesRefreshParts,
};
use serde_json::{json, Value};

use super::errors::{checked, transport_error};
use super::{IndexSettings, Mapping, SearchIndex, MAPPING_VERSION};
use crate::SearchError;

/// Where an index's write alias stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAlias {
    /// The alias points at the index, and only at it.
    Attached,
    /// The index exists without the alias.
    Detached,
    /// Neither the index nor the alias exists.
    Missing,
}

impl SearchIndex {
    /// Fail unless `index_name` is a message index under this client's
    /// prefix: a relay configured with another prefix never takes over an
    /// index recorded under the old one.
    pub fn check_prefix(&self, index_name: &str) -> Result<(), SearchError> {
        let expected = format!("{}messages-v", self.prefix);
        if index_name.starts_with(&expected) {
            return Ok(());
        }
        Err(SearchError::Engine(format!(
            "recorded search index {index_name} does not match the configured prefix {:?}; \
             restore the prefix, or delete the index and its search_index_generations rows",
            self.prefix
        )))
    }

    /// New names for generation `generation` of this mapping version. A
    /// random suffix keeps them new even when the number is handed out
    /// again, as after Postgres is restored from before a replacement while
    /// the cluster kept that replacement's index: neither name ever meant
    /// another index.
    pub fn generation_names(&self, generation: i64) -> GenerationNames {
        let mut suffix = uuid::Uuid::new_v4().simple().to_string();
        suffix.truncate(12);
        let index_name = format!(
            "{}messages-v{MAPPING_VERSION}-g{generation}-{suffix}",
            self.prefix
        );
        GenerationNames {
            write_alias: format!("{index_name}-write"),
            index_name,
        }
    }

    /// Before purging an index found by [`SearchIndex::at_index`], attach
    /// its purge alias if it is not attached yet. Does nothing for a
    /// recorded generation, which is written only through its own alias.
    pub async fn prepare_purge(&self) -> Result<(), SearchError> {
        if self.unrecorded && self.write_alias().await? == WriteAlias::Detached {
            self.attach_write_alias().await?;
        }
        Ok(())
    }

    /// Every index on the cluster named like a message index under this
    /// prefix (`{prefix}messages-v*`), whether or not it is recorded: what
    /// a relay from before generations, or anything else, may have created.
    /// Lists every index and filters here: OpenSearch Serverless refuses a
    /// wildcard in an index path with 403.
    pub async fn message_indexes(&self) -> Result<Vec<String>, SearchError> {
        let start = format!("{}messages-v", self.prefix);
        let response = self
            .client
            .cat()
            .indices(CatIndicesParts::None)
            .format("json")
            .h(&["index"])
            .send()
            .await
            .map_err(transport_error)?;
        let body = checked("list_indexes", response).await?;
        let rows = body
            .as_array()
            .ok_or_else(|| SearchError::Engine("index listing is not a list".into()))?;
        let mut names = Vec::new();
        for row in rows {
            let name = row["index"]
                .as_str()
                .ok_or_else(|| SearchError::Engine("index listing row has no name".into()))?;
            if name.starts_with(&start) {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    /// The index the alias `{prefix}messages` points at, from before
    /// generations were recorded, if it exists; an error if it points at
    /// several.
    pub async fn legacy_target(&self) -> Result<Option<String>, SearchError> {
        let mut targets = self.alias_targets(&stable_alias(&self.prefix)).await?;
        match targets.len() {
            0 => Ok(None),
            1 => Ok(targets.pop()),
            _ => Err(SearchError::Engine(format!(
                "alias {} points at several indexes: {targets:?}",
                stable_alias(&self.prefix)
            ))),
        }
    }

    /// The names of an index from before generations, adopted as `index_name`:
    /// written through a new alias of its own.
    pub fn adopted_names(index_name: &str) -> GenerationNames {
        GenerationNames {
            write_alias: format!("{index_name}-write"),
            index_name: index_name.to_string(),
        }
    }

    /// Whether the write alias points at this index. An alias that points
    /// anywhere else is an error: nothing but this index ever carries it.
    pub async fn write_alias(&self) -> Result<WriteAlias, SearchError> {
        self.write_alias_state().await?.map_err(|targets| {
            SearchError::Engine(format!(
                "alias {} points at {targets:?}, not {}",
                self.write_alias, self.index
            ))
        })
    }

    /// Like [`SearchIndex::write_alias`], but an alias that points anywhere
    /// else is the inner `Err`, carrying the indexes it points at, so the
    /// indexer can tell it from a failed lookup.
    pub(crate) async fn write_alias_state(
        &self,
    ) -> Result<Result<WriteAlias, Vec<String>>, SearchError> {
        let targets = self.alias_targets(&self.write_alias).await?;
        if targets.is_empty() {
            return Ok(Ok(if self.exists(&self.index).await? {
                WriteAlias::Detached
            } else {
                WriteAlias::Missing
            }));
        }
        if targets != [self.index.as_str()] {
            return Ok(Err(targets));
        }
        Ok(Ok(WriteAlias::Attached))
    }

    /// Point the write alias at this index, which exists without it, as when
    /// adopting an index from before generations.
    pub async fn attach_write_alias(&self) -> Result<(), SearchError> {
        let response = self
            .client
            .indices()
            .update_aliases()
            .body(json!({
                "actions": [{ "add": { "index": self.index, "alias": self.write_alias } }]
            }))
            .send()
            .await
            .map_err(transport_error)?;
        checked("alias_update", response).await.map(drop)
    }

    /// Verify the cluster is reachable and accepts our credentials before a
    /// destructive community deletion fences the tenant. Both an existing and
    /// a missing index pass; auth and transport errors fail.
    pub async fn preflight(&self) -> Result<(), SearchError> {
        let _ = self.missing().await?;
        Ok(())
    }

    /// Create the index with its aliases unless it exists. Returns whether
    /// this call created it. For tests and tools. A write alias pointing
    /// anywhere but this index is an error, so nothing ever writes documents
    /// of one mapping into an index of another.
    pub async fn ensure(&self) -> Result<bool, SearchError> {
        if !self.missing().await? {
            return Ok(false);
        }
        self.create().await
    }

    /// Whether the cluster answers that neither the write alias nor the
    /// index exists. Any other answer is an error, so a cluster that fails
    /// or throttles a lookup is never taken for one that lost the index.
    pub async fn missing(&self) -> Result<bool, SearchError> {
        Ok(self.write_alias().await? == WriteAlias::Missing)
    }

    /// Create the index with its write alias and `{prefix}messages`. Returns
    /// whether this call created it: false when it existed with its write
    /// alias, as when an earlier attempt's response was lost.
    pub(crate) async fn create(&self) -> Result<bool, SearchError> {
        let mapping = self.mapping()?;
        let response = self
            .client
            .indices()
            .create(IndicesCreateParts::Index(&self.index))
            .body(create_body(
                mapping,
                &self.index_settings,
                &[&self.write_alias, &stable_alias(&self.prefix)],
            ))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status_code().as_u16() == 400 {
            let body: Value = response.json().await.map_err(transport_error)?;
            if body["error"]["type"] == "resource_already_exists_exception" {
                if self.write_alias().await? == WriteAlias::Attached {
                    return Ok(false);
                }
                return Err(SearchError::Engine(
                    "index exists without its write alias".into(),
                ));
            }
            return Err(SearchError::Engine("index creation rejected".into()));
        }
        checked("create_index", response).await.map(|_| true)
    }

    /// Whether this physical index exists, wherever its write alias points.
    pub(crate) async fn index_exists(&self) -> Result<bool, SearchError> {
        self.exists(&self.index).await
    }

    /// Whether `name`, an index or alias, exists: true on 200, false on 404,
    /// an error on any other status.
    async fn exists(&self, name: &str) -> Result<bool, SearchError> {
        let response = self
            .client
            .indices()
            .exists(IndicesExistsParts::Index(&[name]))
            .send()
            .await
            .map_err(transport_error)?;
        match response.status_code().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            status => Err(SearchError::Engine(format!("index_exists: HTTP {status}"))),
        }
    }

    /// The indexes `alias` points at: none when it does not exist.
    async fn alias_targets(&self, alias: &str) -> Result<Vec<String>, SearchError> {
        let response = self
            .client
            .indices()
            .get_alias(IndicesGetAliasParts::Name(&[alias]))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status_code().as_u16() == 404 {
            return Ok(Vec::new());
        }
        let body = checked("alias_get", response).await?;
        Ok(body
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys().cloned())
            .collect())
    }

    /// Delete the index. For tests and tools.
    pub async fn delete(&self) -> Result<(), SearchError> {
        let response = self
            .client
            .indices()
            .delete(IndicesDeleteParts::Index(&[&self.index]))
            .send()
            .await
            .map_err(transport_error)?;
        if response.status_code().as_u16() == 404 {
            return Ok(());
        }
        checked("delete_index", response).await.map(drop)
    }

    /// Make every write so far visible to search, instead of waiting for the
    /// refresh interval. For tests and tools.
    pub async fn refresh(&self) -> Result<(), SearchError> {
        let response = self
            .client
            .indices()
            .refresh(IndicesRefreshParts::Index(&[&self.index]))
            .send()
            .await
            .map_err(transport_error)?;
        checked("refresh", response).await.map(drop)
    }
}

/// The alias of the index from before generations, which every index the
/// relay creates also carries; see the module docs.
pub(super) fn stable_alias(prefix: &str) -> String {
    format!("{prefix}messages")
}

/// The body of a request creating an index of `mapping` with `settings` and
/// `aliases`: the mapping's definition, which is the same in every
/// environment, plus this environment's `settings.index`.
fn create_body(mapping: Mapping, settings: &IndexSettings, aliases: &[&str]) -> Value {
    let mut body = mapping.index_definition(aliases);
    body["settings"]["index"] = settings.index_body();
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_body_carries_the_configured_index_settings() {
        let body = create_body(Mapping::V4, &IndexSettings::default(), &["a"]);
        assert_eq!(
            body["settings"]["index"],
            json!({ "refresh_interval": "30s" }),
            "unset settings keep the refresh interval and the cluster's counts"
        );
        assert!(body["settings"]["analysis"].is_object());
        assert_eq!(body["aliases"], json!({ "a": {} }));

        let settings = IndexSettings {
            shards: Some(3),
            replicas: Some(2),
            refresh_interval: "1s".into(),
        };
        let body = create_body(Mapping::V4, &settings, &["a"]);
        assert_eq!(
            body["settings"]["index"],
            json!({
                "refresh_interval": "1s",
                "number_of_shards": 3,
                "number_of_replicas": 2
            })
        );
        assert!(body["settings"]["analysis"].is_object());
    }
}
