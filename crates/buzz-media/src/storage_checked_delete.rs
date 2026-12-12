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
    for deleted in result.deleted {
        let version = deleted
            .version_id
            .filter(|id| !id.is_empty())
            .or(deleted.delete_marker_version_id);
        let key = deleted.key;
        if version
            .and_then(|id| pending.remove(&(key.clone(), id)))
            .is_none()
        {
            return Err(MediaError::StorageError(format!(
                "unexpected delete acknowledgement for {key}"
            )));
        }
    }
    for error in result.errors {
        let detail = format!("{}: {}", error.code, error.message);
        let key = error.key;
        let index = error
            .version_id
            .and_then(|id| pending.remove(&(key.clone(), id)))
            .ok_or_else(|| {
                MediaError::StorageError(format!("unmatched delete error for {key}: {detail}"))
            })?;
        if !matches!(error.code.as_str(), "NoSuchKey" | "NoSuchVersion") {
            failures[index] = Some(detail);
        }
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
    fn xml_empty_version_uses_marker_id_and_unmatched_error_keeps_s3_reason() {
        let versions = [ObjectVersionRef {
            key: "photo".into(),
            version_id: "v2".into(),
        }];
        let parse = |xml| quick_xml::de::from_str::<DeleteObjectsResult>(xml).unwrap();
        let marker = parse("<DeleteResult><Deleted><Key>photo</Key><VersionId/><DeleteMarker>true</DeleteMarker><DeleteMarkerVersionId>v2</DeleteMarkerVersionId></Deleted></DeleteResult>");
        assert_eq!(
            checked_version_results(version_indices(&versions), marker).unwrap(),
            [None]
        );
        let denied = parse("<DeleteResult><Error><Key>photo</Key><Code>AccessDenied</Code><Message>Retained version</Message></Error></DeleteResult>");
        let error = checked_version_results(version_indices(&versions), denied).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("photo: AccessDenied: Retained version"),
            "{error}"
        );
    }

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
