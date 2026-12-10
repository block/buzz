//! Correlate S3 delete results to the exact versions requested.
use super::*;

impl MediaStorage {
    /// Delete up to 1,000 exact versions. Returns one optional failure per input,
    /// in request order. Missing acknowledgements never count as success.
    pub async fn delete_checked_versions(
        &self,
        versions: &[ObjectVersionRef],
    ) -> Result<Vec<Option<String>>, MediaError> {
        if versions.len() > 1000
            || versions
                .iter()
                .any(|v| v.version_id.is_empty() || v.version_id == "null")
        {
            return Err(MediaError::StorageError(
                "invalid exact-version delete batch".into(),
            ));
        }
        let pending = version_indices(versions);
        if pending.len() != versions.len() {
            return Err(MediaError::StorageError(
                "duplicate requested object version".into(),
            ));
        }
        let result = self
            .bucket
            .delete_objects(object_version_identifiers(versions))
            .await?;
        checked_version_results(pending, result)
    }
}

fn version_indices(versions: &[ObjectVersionRef]) -> HashMap<(String, String), usize> {
    versions
        .iter()
        .enumerate()
        .map(|(i, v)| ((v.key.clone(), v.version_id.clone()), i))
        .collect()
}

fn checked_version_results(
    mut pending: HashMap<(String, String), usize>,
    result: s3::serde_types::DeleteObjectsResult,
) -> Result<Vec<Option<String>>, MediaError> {
    let mut failures = vec![None; pending.len()];
    let deleted = result
        .deleted
        .into_iter()
        .map(|v| (v.key, v.version_id.or(v.delete_marker_version_id), None));
    let errors = result.errors.into_iter().map(|e| {
        let failure = (!matches!(e.code.as_str(), "NoSuchKey" | "NoSuchVersion"))
            .then(|| format!("{}: {}", e.code, e.message));
        (e.key, e.version_id, failure)
    });
    for (key, version, failure) in deleted.chain(errors) {
        let index = version
            .and_then(|id| pending.remove(&(key.clone(), id)))
            .ok_or_else(|| {
                MediaError::StorageError(format!("unexpected delete acknowledgement for {key}"))
            })?;
        failures[index] = failure;
    }
    for index in pending.into_values() {
        failures[index] = Some("missing delete acknowledgement".to_owned());
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use s3::serde_types::{DeleteError, DeleteObjectsResult, DeletedObject};

    #[test]
    fn acknowledgements_match_exact_versions_even_for_partial_success() {
        let versions: Vec<_> = (1..=5)
            .map(|n| ObjectVersionRef {
                key: "same".into(),
                version_id: n.to_string(),
            })
            .collect();
        let deleted = |id: &str| DeletedObject {
            key: "same".into(),
            version_id: Some(id.into()),
            delete_marker: None,
            delete_marker_version_id: None,
        };
        let error = |id: &str, code: &str| DeleteError {
            key: "same".into(),
            version_id: Some(id.into()),
            code: code.into(),
            message: "test".into(),
        };
        let result = DeleteObjectsResult {
            deleted: vec![
                deleted("3"),
                DeletedObject {
                    version_id: None,
                    delete_marker: Some(true),
                    delete_marker_version_id: Some("5".into()),
                    ..deleted("5")
                },
            ],
            errors: vec![error("1", "AccessDenied"), error("4", "NoSuchVersion")],
        };
        let failures = checked_version_results(version_indices(&versions), result).unwrap();
        assert!(failures[0].as_deref().unwrap().contains("AccessDenied"));
        assert!(failures[1].as_deref().unwrap().contains("missing"));
        assert_eq!(failures[2..], [None, None, None]);
        for ids in [["1", "1"], ["1", "other"]] {
            let result = DeleteObjectsResult {
                deleted: ids.into_iter().map(deleted).collect(),
                errors: Vec::new(),
            };
            assert!(checked_version_results(version_indices(&versions), result).is_err());
        }
    }
}
