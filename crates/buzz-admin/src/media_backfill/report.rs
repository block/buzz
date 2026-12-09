//! Append-only failed-receipt report. Sync each group before saving its cursor.
use anyhow::{ensure, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};
use uuid::Uuid;

pub(super) struct Report(File);

impl Report {
    pub(super) fn open(path: &Path, id: Uuid) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).append(true).create(true);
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
        let mut file = options.open(path)?;
        fs2::FileExt::try_lock_exclusive(&file)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file(),
            "failed-receipt report must be a regular file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                meta.mode() & 0o077 == 0 && meta.nlink() == 1,
                "failed-receipt report must be private and have one link"
            );
            // Persist the directory entry as well as the contents before advancing.
            File::open(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?
            .sync_all()?;
        }
        if meta.len() > 0 {
            let mut first = Vec::new();
            BufReader::new((&file).take(65536)).read_until(b'\n', &mut first)?;
            let record: serde_json::Value =
                serde_json::from_slice(&first).context("invalid failed-receipt report")?;
            ensure!(
                record["request_id"] == id.to_string()
                    && record["key"].is_string()
                    && record["version_id"].is_string()
                    && record["reason"].is_string(),
                "report belongs to another request or has an invalid format"
            );
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            ensure!(
                last[0] == b'\n',
                "report ends with a partial line; preserve it and resume with a new report file"
            );
        }
        Ok(Self(file))
    }

    pub(super) fn append(&mut self, entries: &[serde_json::Value]) -> Result<()> {
        for entry in entries {
            let mut line = serde_json::to_vec(entry)?;
            line.push(b'\n');
            self.0.write_all(&line)?;
        }
        self.0.sync_all()?;
        Ok(())
    }
}
