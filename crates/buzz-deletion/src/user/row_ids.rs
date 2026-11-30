//! Optional operator file of selected identifiers. A proposal can precede a failed write.
use buzz_db::{entity_deletion::EntityStage, user_deletion::ExecutionMode};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

pub(super) fn open_report(path: &Path, id: uuid::Uuid, delete: bool) -> anyhow::Result<File> {
    use anyhow::ensure;
    let mut options = OpenOptions::new();
    options.read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let (mut file, new) = match options.create_new(true).open(path) {
        Ok(file) => (file, true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            (options.create_new(false).open(path)?, false)
        }
        Err(e) => return Err(e.into()),
    };
    fs2::FileExt::try_lock_exclusive(&file)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "report must be a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o077 == 0 && meta.nlink() == 1,
            "report must be private and have one link"
        );
    }
    let mode = if delete { "delete" } else { "read-only" };
    if !new {
        // Older reports begin with a selected row. Both formats identify the request and mode.
        let mut first = Vec::new();
        BufReader::new((&file).take(65536)).read_until(b'\n', &mut first)?;
        ensure!(
            first.last() == Some(&b'\n'),
            "existing report has no complete header or first row. Keep this file and resume the same request with --write-row-ids pointing to a new path."
        );
        let record: Value = serde_json::from_slice(&first)?;
        ensure!(
            record["request_id"] == id.to_string() && record["mode"] == mode,
            "existing report belongs to another request or execution mode"
        );
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        ensure!(
            last[0] == b'\n',
            "existing report ends in an incomplete row. Keep this file and resume the same request with --write-row-ids pointing to a new path."
        );
    }
    writeln!(
        file,
        "{}",
        json!({"record":"attempt","request_id":id,"mode":mode,"started_at":chrono::Utc::now()})
    )?;
    Ok(file)
}

pub(super) struct RowIds<'a> {
    file: &'a File,
    stage: &'a EntityStage,
    mode: ExecutionMode,
}

impl<'a> RowIds<'a> {
    pub fn new(file: &'a File, stage: &'a EntityStage, mode: ExecutionMode) -> Self {
        Self { file, stage, mode }
    }

    pub fn record(&self, mut entry: Value) -> io::Result<()> {
        entry["request_id"] = json!(self.stage.request_id);
        entry["stage"] = json!(self.stage.stage);
        entry["stage_id"] = json!(self.stage.id);
        entry["community"] = json!(self.stage.target_community_id);
        entry["mode"] = json!(if self.mode == ExecutionMode::Delete {
            "delete"
        } else {
            "read-only"
        });
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        let mut file = self.file;
        file.write_all(&bytes)
    }
}

/// The three database planners already stream bounded batches of JSON lines.
/// Keep just the lookup key and proposed action, dropping reasons and summaries.
pub(super) struct BatchOutput<'a> {
    ids: RowIds<'a>,
    line: Vec<u8>,
}

impl<'a> BatchOutput<'a> {
    pub fn new(ids: RowIds<'a>) -> Self {
        Self {
            ids,
            line: Vec::new(),
        }
    }

    fn batch(&self) -> io::Result<()> {
        let batch: Value = serde_json::from_slice(&self.line)?;
        if !matches!(batch["record"].as_str(), Some("proposed_batch" | "batch")) {
            return Ok(());
        }
        if let Some(keys) = batch["keys"].as_array() {
            for key in keys {
                self.ids
                    .record(json!({"table":batch["table"],"action":batch["action"],"key":key}))?;
            }
        } else {
            let items = batch["items"]
                .as_array()
                .ok_or_else(|| io::Error::other("planned batch is missing its row identifiers"))?;
            for item in items {
                self.ids.record(
                    json!({"table":item["table"],"action":item["action"],"key":item["key"]}),
                )?;
            }
        }
        Ok(())
    }
}

impl Write for BatchOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for chunk in buf.split_inclusive(|b| *b == b'\n') {
            self.line.extend_from_slice(chunk);
            if chunk.ends_with(b"\n") {
                io::stderr().write_all(&self.line)?;
                self.batch()?;
                self.line.clear();
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl super::worker::HandlerOptions<'_> {
    pub(super) fn mode(&self) -> ExecutionMode {
        if self.delete {
            ExecutionMode::Delete
        } else {
            ExecutionMode::ReadOnly
        }
    }

    pub(super) fn ids<'a>(&'a self, stage: &'a EntityStage) -> Option<RowIds<'a>> {
        self.report
            .as_ref()
            .map(|f| RowIds::new(f, stage, self.mode()))
    }

    pub(super) fn batch_output<'a>(&'a self, stage: &'a EntityStage) -> Box<dyn Write + Send + 'a> {
        match self.ids(stage) {
            Some(ids) => Box::new(BatchOutput::new(ids)),
            None => Box::new(io::stderr()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_appends_only_to_a_complete_report_for_this_request_and_mode() {
        let id = uuid::Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("buzz-report-{id}.ndjson"));
        let mut first = open_report(&path, id, false).unwrap();
        writeln!(
            first,
            "{}",
            json!({"request_id": id, "mode":"read-only","key":42})
        )
        .unwrap();
        assert!(open_report(&path, id, false).is_err());
        drop(first);
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(open_report(&path, id, true).is_err());
        assert!(open_report(&path, uuid::Uuid::new_v4(), false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let mut resumed = open_report(&path, id, false).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&before));
        assert_eq!(after.lines().count(), 3);
        resumed.write_all(b"{").unwrap();
        drop(resumed);
        assert!(open_report(&path, id, false).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
