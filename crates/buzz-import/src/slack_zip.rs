//! Streaming reader for standard Slack workspace export `.zip` archives.
//!
//! Reads `channels.json`, `users.json`, and `<channel>/YYYY-MM-DD.json` entries
//! directly from a local Slack export `.zip` without unpacking the archive to
//! disk, enforcing a per-entry decompression size cap against zip bombs.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

use thiserror::Error;
use zip::ZipArchive;

use crate::slack::{SlackChannel, SlackMessage, SlackUser};

/// Default maximum uncompressed bytes read from any single ZIP entry (64 MiB).
pub const DEFAULT_MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// Errors returned while reading a standard Slack export `.zip`.
#[derive(Debug, Error)]
pub enum SlackZipError {
    /// I/O failure opening or reading the archive.
    #[error("zip I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// ZIP container format error.
    #[error("zip archive error: {0}")]
    Zip(#[from] zip::result::ZipError),
    /// JSON parsing error for an entry inside the archive.
    #[error("invalid JSON in {entry:?}: {source}")]
    Json {
        /// Archive entry name.
        entry: String,
        /// Underlying serde error.
        source: serde_json::Error,
    },
    /// A single decompressed entry exceeded the configured byte ceiling.
    #[error("zip entry {entry:?} exceeds maximum decompressed size ({limit} bytes)")]
    EntryTooLarge {
        /// Archive entry name.
        entry: String,
        /// Byte ceiling.
        limit: u64,
    },
    /// Requested channel was not found in `channels.json` (or `groups.json`).
    #[error("slack channel {0:?} not found in export archive")]
    ChannelNotFound(String),
}

/// Resolved display-name lookup maps extracted from `users.json` and `channels.json`.
#[derive(Debug, Clone, Default)]
pub struct SlackLookupMaps {
    /// Slack user ID -> best display name.
    pub user_names: HashMap<String, String>,
    /// Slack channel ID -> channel slug.
    pub channel_names: HashMap<String, String>,
}

/// Reader over a standard Slack export `.zip` archive.
pub struct SlackExportZip<R: Read + Seek> {
    archive: ZipArchive<R>,
    max_entry_bytes: u64,
}

impl SlackExportZip<File> {
    /// Open a standard Slack export `.zip` from disk with [`DEFAULT_MAX_ZIP_ENTRY_BYTES`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SlackZipError> {
        let file = File::open(path)?;
        Self::new(file, DEFAULT_MAX_ZIP_ENTRY_BYTES)
    }
}

impl<R: Read + Seek> SlackExportZip<R> {
    /// Wrap any seekable reader with an explicit per-entry decompression byte cap.
    pub fn new(reader: R, max_entry_bytes: u64) -> Result<Self, SlackZipError> {
        Ok(Self {
            archive: ZipArchive::new(reader)?,
            max_entry_bytes,
        })
    }

    fn read_entry_bounded(&mut self, entry_name: &str) -> Result<Option<Vec<u8>>, SlackZipError> {
        let file = match self.archive.by_name(entry_name) {
            Ok(f) => f,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(e) => return Err(SlackZipError::Zip(e)),
        };
        let limit = self.max_entry_bytes;
        let mut buf = Vec::new();
        let mut limited = file.take(limit.saturating_add(1));
        limited.read_to_end(&mut buf)?;
        if (buf.len() as u64) > limit {
            return Err(SlackZipError::EntryTooLarge {
                entry: entry_name.to_string(),
                limit,
            });
        }
        Ok(Some(buf))
    }

    /// List public channels from `channels.json` (and optionally private
    /// channels from `groups.json` when `include_private_groups` is true).
    /// Never reads `dms.json` or `mpims.json`.
    pub fn list_channels(
        &mut self,
        include_private_groups: bool,
    ) -> Result<Vec<SlackChannel>, SlackZipError> {
        let mut channels = Vec::new();
        if let Some(bytes) = self.read_entry_bounded("channels.json")? {
            let parsed: Vec<SlackChannel> =
                serde_json::from_slice(&bytes).map_err(|source| SlackZipError::Json {
                    entry: "channels.json".to_string(),
                    source,
                })?;
            channels.extend(parsed);
        }
        if include_private_groups {
            if let Some(bytes) = self.read_entry_bounded("groups.json")? {
                let parsed: Vec<SlackChannel> =
                    serde_json::from_slice(&bytes).map_err(|source| SlackZipError::Json {
                        entry: "groups.json".to_string(),
                        source,
                    })?;
                channels.extend(parsed);
            }
        }
        channels.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(channels)
    }

    /// Load users from `users.json` (returns empty vector if absent).
    pub fn load_users(&mut self) -> Result<Vec<SlackUser>, SlackZipError> {
        let Some(bytes) = self.read_entry_bounded("users.json")? else {
            return Ok(Vec::new());
        };
        serde_json::from_slice(&bytes).map_err(|source| SlackZipError::Json {
            entry: "users.json".to_string(),
            source,
        })
    }

    /// Convenience helper building `user_id -> display_name` and `channel_id -> name` maps.
    pub fn load_lookup_maps(
        &mut self,
        include_private_groups: bool,
    ) -> Result<SlackLookupMaps, SlackZipError> {
        let users = self.load_users()?;
        let channels = self.list_channels(include_private_groups)?;
        let user_names = users
            .into_iter()
            .map(|u| {
                let name = u.best_display_name();
                (u.id, name)
            })
            .collect();
        let channel_names = channels.into_iter().map(|c| (c.id, c.name)).collect();
        Ok(SlackLookupMaps {
            user_names,
            channel_names,
        })
    }

    /// Load all messages for `channel_name` by streaming its `<channel_name>/*.json`
    /// daily files in sorted filename order.
    pub fn load_channel_messages(
        &mut self,
        channel_name: &str,
    ) -> Result<Vec<SlackMessage>, SlackZipError> {
        let clean = channel_name.trim().trim_start_matches('#');
        if clean.is_empty()
            || clean.contains('/')
            || clean.contains('\\')
            || clean == "."
            || clean == ".."
        {
            return Err(SlackZipError::ChannelNotFound(channel_name.to_string()));
        }

        let prefix = format!("{clean}/");
        let mut day_entries: Vec<String> = Vec::new();
        for idx in 0..self.archive.len() {
            let entry = self.archive.by_index_raw(idx)?;
            let name = entry.name();
            if let Some(rest) = name.strip_prefix(&prefix) {
                if !rest.contains('/') && rest.ends_with(".json") {
                    day_entries.push(name.to_string());
                }
            }
        }
        day_entries.sort();

        let mut messages = Vec::new();
        for entry_name in day_entries {
            if let Some(bytes) = self.read_entry_bounded(&entry_name)? {
                let mut day_msgs: Vec<SlackMessage> =
                    serde_json::from_slice(&bytes).map_err(|source| SlackZipError::Json {
                        entry: entry_name,
                        source,
                    })?;
                messages.append(&mut day_msgs);
            }
        }
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    use super::*;
    use crate::slack::{convert_slack_messages, SlackConvertOptions};

    fn build_test_zip(entries: &[(&str, &str)]) -> Cursor<Vec<u8>> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default();
            for (name, body) in entries {
                writer.start_file(*name, opts).unwrap();
                writer.write_all(body.as_bytes()).unwrap();
            }
            writer.finish().unwrap();
        }
        buf.set_position(0);
        buf
    }

    #[test]
    fn reads_multi_day_standard_slack_export_zip_and_converts() {
        let zip_buf = build_test_zip(&[
            (
                "channels.json",
                r#"[{"id":"C1","name":"engineering","is_archived":false}]"#,
            ),
            (
                "users.json",
                r#"[{"id":"U1","name":"alice","profile":{"display_name":"Alice Example","email":"alice@example.org"}},
                    {"id":"U2","name":"bob","profile":{"display_name":"Bob Example"}}]"#,
            ),
            (
                "engineering/2026-11-01.json",
                r#"[{"type":"message","ts":"1700000100.000100","thread_ts":"1700000100.000100","user":"U1","text":"Day 1 root <@U2>"}]"#,
            ),
            (
                "engineering/2026-11-02.json",
                r#"[{"type":"message","ts":"1700086500.000200","thread_ts":"1700000100.000100","user":"U2","text":"Day 2 reply in <#C1|eng>"}]"#,
            ),
        ]);

        let mut export = SlackExportZip::new(zip_buf, DEFAULT_MAX_ZIP_ENTRY_BYTES).unwrap();
        let channels = export.list_channels(false).unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].name, "engineering");

        let maps = export.load_lookup_maps(false).unwrap();
        let raw = export.load_channel_messages("engineering").unwrap();
        assert_eq!(raw.len(), 2);

        let converted = convert_slack_messages(
            raw,
            &maps.user_names,
            &maps.channel_names,
            &SlackConvertOptions::default(),
        )
        .unwrap();
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0].content, "Day 1 root @Bob Example");
        assert_eq!(converted[1].content, "Day 2 reply in #engineering");
        assert_eq!(
            converted[1].parent_source_message_id.as_deref(),
            Some("1700000100.000100")
        );
    }

    #[test]
    fn enforces_per_entry_decompression_size_cap() {
        let big = "a".repeat(2048);
        let zip_buf = build_test_zip(&[("channels.json", &big)]);
        let mut export = SlackExportZip::new(zip_buf, 1024).unwrap();
        let err = export
            .list_channels(false)
            .expect_err("oversized entry must fail closed");
        assert!(matches!(err, SlackZipError::EntryTooLarge { .. }));
    }
}
