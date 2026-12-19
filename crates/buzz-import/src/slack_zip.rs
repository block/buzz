//! Streaming reader for standard Slack workspace export `.zip` archives.
//!
//! Reads `channels.json`, `users.json`, and `<channel>/YYYY-MM-DD.json` entries
//! directly from a local Slack export `.zip` without unpacking the archive to
//! disk, enforcing per-entry, aggregate decompressed byte, entry-count, and
//! channel message-count ceilings against zip bombs and OOM exhaustion.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

use thiserror::Error;
use zip::ZipArchive;

use crate::slack::{SlackChannel, SlackMessage, SlackUser};

/// Default maximum uncompressed bytes read from any single ZIP entry (64 MiB).
pub const DEFAULT_MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum cumulative uncompressed bytes read across an archive (256 MiB).
pub const DEFAULT_MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
/// Default maximum entries permitted in the ZIP central directory (accommodates
/// large enterprise exports spanning thousands of channels and hundreds of days).
pub const DEFAULT_MAX_ZIP_ENTRIES: usize = 2_000_000;
/// Default maximum daily JSON files loaded for one selected channel (~27 years).
pub const DEFAULT_MAX_CHANNEL_DAY_FILES: usize = 10_000;
/// Default maximum raw Slack messages loaded for a single channel.
pub const DEFAULT_MAX_CHANNEL_MESSAGES: usize = 250_000;

/// Resource limits applied when reading a Slack export `.zip`.
#[derive(Debug, Clone, Copy)]
pub struct SlackZipLimits {
    /// Maximum decompressed bytes per individual ZIP entry.
    pub max_entry_bytes: u64,
    /// Maximum cumulative decompressed bytes across all entries read.
    pub max_total_bytes: u64,
    /// Maximum total entries allowed in the ZIP central directory.
    pub max_entries: usize,
    /// Maximum daily JSON files read for the single selected channel.
    pub max_channel_day_files: usize,
    /// Maximum decoded Slack messages loaded for one channel.
    pub max_channel_messages: usize,
}

impl Default for SlackZipLimits {
    fn default() -> Self {
        Self {
            max_entry_bytes: DEFAULT_MAX_ZIP_ENTRY_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_UNCOMPRESSED_BYTES,
            max_entries: DEFAULT_MAX_ZIP_ENTRIES,
            max_channel_day_files: DEFAULT_MAX_CHANNEL_DAY_FILES,
            max_channel_messages: DEFAULT_MAX_CHANNEL_MESSAGES,
        }
    }
}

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
    /// Cumulative decompressed bytes across entries exceeded the archive budget.
    #[error("cumulative decompressed bytes exceeded archive limit ({limit} bytes)")]
    ArchiveTooLarge {
        /// Cumulative byte ceiling.
        limit: u64,
    },
    /// Archive central directory contained too many entries.
    #[error("zip archive contains {count} entries, exceeding limit ({limit})")]
    TooManyEntries {
        /// Observed entry count.
        count: usize,
        /// Entry ceiling.
        limit: usize,
    },
    /// Decoded channel messages exceeded the configured ceiling.
    #[error("channel contains more than {limit} messages")]
    TooManyMessages {
        /// Message ceiling.
        limit: usize,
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
    limits: SlackZipLimits,
    total_bytes_read: u64,
}

impl SlackExportZip<File> {
    /// Open a standard Slack export `.zip` from disk with [`SlackZipLimits::default`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SlackZipError> {
        let file = File::open(path)?;
        Self::with_limits(file, SlackZipLimits::default())
    }
}

impl<R: Read + Seek> SlackExportZip<R> {
    /// Wrap any seekable reader with an explicit per-entry decompression byte cap
    /// and default aggregate limits.
    pub fn new(reader: R, max_entry_bytes: u64) -> Result<Self, SlackZipError> {
        Self::with_limits(
            reader,
            SlackZipLimits {
                max_entry_bytes,
                ..SlackZipLimits::default()
            },
        )
    }

    /// Wrap any seekable reader with explicit [`SlackZipLimits`].
    pub fn with_limits(reader: R, limits: SlackZipLimits) -> Result<Self, SlackZipError> {
        let archive = ZipArchive::new(reader)?;
        if archive.len() > limits.max_entries {
            return Err(SlackZipError::TooManyEntries {
                count: archive.len(),
                limit: limits.max_entries,
            });
        }
        Ok(Self {
            archive,
            limits,
            total_bytes_read: 0,
        })
    }

    fn read_entry_bounded(&mut self, entry_name: &str) -> Result<Option<Vec<u8>>, SlackZipError> {
        let file = match self.archive.by_name(entry_name) {
            Ok(f) => f,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(e) => return Err(SlackZipError::Zip(e)),
        };
        let remaining_total = self
            .limits
            .max_total_bytes
            .saturating_sub(self.total_bytes_read);
        let cap = self.limits.max_entry_bytes.min(remaining_total);
        let mut buf = Vec::new();
        let mut limited = file.take(cap.saturating_add(1));
        limited.read_to_end(&mut buf)?;
        let read_len = buf.len() as u64;
        if read_len > self.limits.max_entry_bytes {
            return Err(SlackZipError::EntryTooLarge {
                entry: entry_name.to_string(),
                limit: self.limits.max_entry_bytes,
            });
        }
        if self.total_bytes_read.saturating_add(read_len) > self.limits.max_total_bytes {
            return Err(SlackZipError::ArchiveTooLarge {
                limit: self.limits.max_total_bytes,
            });
        }
        self.total_bytes_read = self.total_bytes_read.saturating_add(read_len);
        Ok(Some(buf))
    }

    /// List channels from `channels.json` (preserving any explicit `is_private: true`
    /// flag in the JSON) and optionally private channels from `groups.json`
    /// (`is_private = true` forced) when `include_private_groups` is true.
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
            channels.extend(
                parsed
                    .into_iter()
                    .filter(|ch| include_private_groups || !ch.is_private),
            );
        }
        if include_private_groups {
            if let Some(bytes) = self.read_entry_bounded("groups.json")? {
                let mut parsed: Vec<SlackChannel> =
                    serde_json::from_slice(&bytes).map_err(|source| SlackZipError::Json {
                        entry: "groups.json".to_string(),
                        source,
                    })?;
                for ch in &mut parsed {
                    ch.is_private = true;
                }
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
        let channel_names = channels
            .into_iter()
            .filter(|c| !c.is_private)
            .map(|c| (c.id, c.name))
            .collect();
        Ok(SlackLookupMaps {
            user_names,
            channel_names,
        })
    }

    /// Load all messages for `channel_name` by streaming its `<channel_name>/*.json`
    /// daily files in sorted filename order, enforcing structural channel-list
    /// membership (blocking DM/`mpdm-*` folders and private groups unless
    /// `include_private_groups` is true) plus per-channel file, aggregate byte,
    /// and message-count caps.
    pub fn load_channel_messages(
        &mut self,
        channel_name: &str,
        include_private_groups: bool,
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

        // Structurally verify `clean` is an explicitly listed channel (never a DM
        // or unlisted `mpdm-*` folder, and never private unless opted in).
        let listed = self.list_channels(include_private_groups)?;
        if !listed.iter().any(|c| c.name == clean) {
            return Err(SlackZipError::ChannelNotFound(clean.to_string()));
        }

        let prefix = format!("{clean}/");
        let mut day_entries: Vec<String> = Vec::new();
        for idx in 0..self.archive.len() {
            let entry = self.archive.by_index_raw(idx)?;
            let name = entry.name();
            if let Some(rest) = name.strip_prefix(&prefix) {
                if !rest.contains('/') && rest.ends_with(".json") {
                    day_entries.push(name.to_string());
                    if day_entries.len() > self.limits.max_channel_day_files {
                        return Err(SlackZipError::TooManyEntries {
                            count: day_entries.len(),
                            limit: self.limits.max_channel_day_files,
                        });
                    }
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
                if messages.len().saturating_add(day_msgs.len()) > self.limits.max_channel_messages
                {
                    return Err(SlackZipError::TooManyMessages {
                        limit: self.limits.max_channel_messages,
                    });
                }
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
    fn reads_multi_day_standard_slack_export_zip_and_preserves_private_provenance() {
        let zip_buf = build_test_zip(&[
            (
                "channels.json",
                r#"[{"id":"C1","name":"engineering","is_archived":false},{"id":"C2","name":"private-in-channels","is_private":true}]"#,
            ),
            (
                "groups.json",
                r#"[{"id":"G1","name":"secret-ops","is_archived":false}]"#,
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
        let public_only = export.list_channels(false).unwrap();
        assert_eq!(public_only.len(), 1);
        assert_eq!(public_only[0].name, "engineering");

        let channels = export.list_channels(true).unwrap();
        assert_eq!(channels.len(), 3);
        assert_eq!(channels[0].name, "engineering");
        assert!(!channels[0].is_private);
        assert_eq!(channels[1].name, "private-in-channels");
        assert!(channels[1].is_private);
        assert_eq!(channels[2].name, "secret-ops");
        assert!(channels[2].is_private);

        // Private channel and unlisted DM folder must be structurally refused when opted out.
        assert!(matches!(
            export.load_channel_messages("private-in-channels", false),
            Err(SlackZipError::ChannelNotFound(_))
        ));
        assert!(matches!(
            export.load_channel_messages("D012345", true),
            Err(SlackZipError::ChannelNotFound(_))
        ));

        let maps = export.load_lookup_maps(true).unwrap();
        assert_eq!(
            maps.channel_names.get("C1").map(String::as_str),
            Some("engineering")
        );
        assert!(!maps.channel_names.contains_key("C2"));
        assert!(!maps.channel_names.contains_key("G1"));
        let raw = export.load_channel_messages("engineering", false).unwrap();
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
    fn enforces_per_entry_aggregate_bytes_and_message_count_caps() {
        let big = "a".repeat(2048);
        let zip_buf = build_test_zip(&[("channels.json", &big)]);
        let mut export = SlackExportZip::new(zip_buf, 1024).unwrap();
        let err = export
            .list_channels(false)
            .expect_err("oversized entry must fail closed");
        assert!(matches!(err, SlackZipError::EntryTooLarge { .. }));

        // Aggregate decompressed bytes cap across multiple individually small entries.
        let day_a = format!(
            r#"[{{"type":"message","ts":"1700000001.000001","text":"{}"}}]"#,
            "x".repeat(400)
        );
        let day_b = format!(
            r#"[{{"type":"message","ts":"1700000002.000001","text":"{}"}}]"#,
            "y".repeat(400)
        );
        let zip_agg = build_test_zip(&[
            ("channels.json", r#"[{"id":"C1","name":"eng"}]"#),
            ("eng/2026-11-01.json", &day_a),
            ("eng/2026-11-02.json", &day_b),
        ]);
        let mut export_agg = SlackExportZip::with_limits(
            zip_agg,
            SlackZipLimits {
                max_entry_bytes: 600,
                max_total_bytes: 700,
                max_entries: 100,
                max_channel_day_files: 100,
                max_channel_messages: 100,
            },
        )
        .unwrap();
        let err = export_agg
            .load_channel_messages("eng", false)
            .expect_err("aggregate decompressed cap must trigger");
        assert!(matches!(err, SlackZipError::ArchiveTooLarge { .. }));

        // Message count ceiling.
        let zip_cnt = build_test_zip(&[
            ("channels.json", r#"[{"id":"C1","name":"eng"}]"#),
            ("eng/2026-11-01.json", &day_a),
            ("eng/2026-11-02.json", &day_b),
        ]);
        let mut export_cnt = SlackExportZip::with_limits(
            zip_cnt,
            SlackZipLimits {
                max_entry_bytes: 10_000,
                max_total_bytes: 10_000,
                max_entries: 100,
                max_channel_day_files: 100,
                max_channel_messages: 1,
            },
        )
        .unwrap();
        let err = export_cnt
            .load_channel_messages("eng", false)
            .expect_err("message count cap must trigger");
        assert!(matches!(err, SlackZipError::TooManyMessages { .. }));
    }
}
