//! Recovery copies for upload-before-commit. These are deliberately separate
//! from writeback records: metadata does not own these bytes. Replaying them
//! after restart could overwrite a newer write, truncate, or deletion.
use super::*;
use std::io::Write;
use std::path::{Path, PathBuf};

fn persist(
    root: &Path,
    mut header: serde_json::Value,
    pages: Vec<(usize, Vec<Bytes>)>,
) -> anyhow::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    // This runs on the blocking pool, after freezing the slice and releasing its lock.
    let mut hash = Sha256::new();
    for (_, chunks) in &pages {
        for bytes in chunks {
            hash.update(bytes);
        }
    }
    header["payload_sha256"] = serde_json::Value::String(hex::encode(hash.finalize()));
    let mut dirs = std::fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
    dirs.create(root)?;
    let path = root.join(format!("{}.ubc", uuid::Uuid::new_v4()));
    let partial = path.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&partial)?;
    let result = (|| -> std::io::Result<()> {
        writeln!(file, "{header}")?;
        for (_, chunks) in pages {
            for bytes in chunks {
                file.write_all(&bytes)?;
            }
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&partial, &path)?;
        #[cfg(unix)]
        std::fs::File::open(root)?.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(error.into());
    }
    Ok(path)
}

impl<B, M> SliceHandle<'_, B, M>
where
    B: BlockStore + Send + Sync + 'static,
    M: MetaLayer + Send + Sync + 'static,
{
    // The owner of an upload or metadata commit takes a recovery snapshot
    // after all batch tasks have stopped and no further appends are allowed.
    pub(super) async fn backup_upload(&self) -> anyhow::Result<()> {
        let Some(root) = self.shared.config.failed_upload_dir.clone() else {
            return Ok(());
        };
        if self.shared.is_cancelled() || self.with_ref(|s| s.failed_upload.is_some()) {
            return Ok(());
        }
        self.freeze_with_reason(SliceFreezeReason::CommitAgeSafety);
        let (header, pages) = self.with_mut(|s| -> anyhow::Result<_> {
            let (ino,index) = extract_ino_and_chunk_index(s.chunk_id);
            let len = s.data.len();
            let blocks = len.div_ceil(u64::from(s.data.block_size())) as usize;
            let header = serde_json::json!({
                "version": 2, "inode": ino, "chunk_id": s.chunk_id, "slice_id": s.slice_id,
                "writer_session": self.shared.recovery_session.get_or_init(uuid::Uuid::new_v4),
                "offset": index * self.shared.config.layout.chunk_size + s.offset,
                "length": len, "write_order": s.write_order, "written_ranges": s.data.written_ranges(),
            });
            Ok((header, s.data.collect_pages(0, blocks)?))
        })?;
        let path = tokio::task::spawn_blocking(move || persist(&root, header, pages)).await??;
        self.with_mut(|s| {
            s.failed_upload = Some(path);
            s.writeback_persisted_bytes = s.data.len();
        });
        Ok(())
    }

    pub(super) async fn terminal_upload_failure(&self, error: anyhow::Error) {
        let mut message = format!("{error:#}");
        if matches!(
            self.shared.config.writeback_mode,
            WriteBackMode::UploadBeforeCommit
        ) {
            if let Err(backup) = self.backup_upload().await {
                message.push_str(&format!(" (local backup failed: {backup:#})"));
            } else if let Some(path) = self.with_ref(|s| s.failed_upload.clone()) {
                message.push_str(&format!(" (recovery copy: {})", path.display()));
            }
        }
        self.mark_failed(anyhow::anyhow!(message));
    }

    pub(super) async fn remove_committed_backup(&self) {
        if let Some(path) = self.with_mut(|s| s.failed_upload.take())
            && let Err(error) = tokio::fs::remove_file(&path).await
        {
            warn!(?path, %error, "could not retire committed recovery copy");
        }
    }
}

impl<B, M> FileWriter<B, M>
where
    B: BlockStore + Send + Sync + 'static,
    M: MetaLayer + Send + Sync + 'static,
{
    // After release and task drain, commit_chunk cannot publish an uploaded
    // successor of a failed slice. Save its bytes too, in original write
    // order. A failed local backup must keep the writer resident.
    pub(super) async fn backup_blocked_uploads(&self) {
        if self.shared.config.failed_upload_dir.is_none()
            || !matches!(
                self.shared.config.writeback_mode,
                WriteBackMode::UploadBeforeCommit
            )
        {
            return;
        }
        let blocked: Vec<_> = {
            let inner = self.shared.inner.lock().await;
            inner
                .chunks
                .values()
                .filter(|chunk| {
                    chunk
                        .slices
                        .front()
                        .is_some_and(|s| s.lock().state == SliceStatus::Failed)
                })
                .flat_map(|chunk| chunk.slices.iter().skip(1))
                .filter(|slice| {
                    let state = slice.lock();
                    state.state == SliceStatus::Uploaded && !state.meta_write_started
                })
                .cloned()
                .collect()
        };
        if blocked.is_empty() {
            return;
        }
        let _task = WriterTaskGuard::new(self.shared.clone());
        for slice in blocked {
            if self.shared.is_cancelled() || !self.shared.released.load(Ordering::Acquire) {
                return;
            }
            let handle = SliceHandle {
                slice: &slice,
                shared: &self.shared,
            };
            if let Err(error) = handle.backup_upload().await {
                warn!(%error, "could not save unpublished successor after upload failure");
                return;
            }
            if handle.with_ref(|s| s.failed_upload.is_some()) {
                handle.mark_failed(anyhow::anyhow!(
                    "publication blocked by an earlier failed upload"
                ));
            }
        }
    }

    /// Called only after the writer has been fenced and drained.
    pub(crate) async fn remove_cancelled_backups(&self) -> anyhow::Result<()> {
        let paths: Vec<_> = self
            .shared
            .inner
            .lock()
            .await
            .chunks
            .values()
            .flat_map(|c| c.slices.iter().chain(c.recently_committed.iter()))
            .filter_map(|s| s.lock().failed_upload.clone())
            .collect();
        for path in paths {
            if let Err(e) = tokio::fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e)
                    .with_context(|| format!("remove cancelled backup {}", path.display()));
            }
        }
        Ok(())
    }
}
