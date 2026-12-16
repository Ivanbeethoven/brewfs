use crate::chunk::store::BlockStore;
use crate::meta::store::{MetaError, MetaStore};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::time::interval;
use tracing::{debug, error, info, warn};

#[derive(Debug, Clone)]
pub struct BlockGcConfig {
    pub interval: Duration,
    pub min_age_secs: i64,
    pub batch_size: usize,
    pub block_size: u64,
    pub orphan_cleanup_age_secs: i64,
    /// Native-v2 domains cannot be cleaned by this legacy slice collector.
    pub volume_format: Option<String>,
}

impl Default for BlockGcConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(3600),
            min_age_secs: 3600,
            batch_size: 1000,
            block_size: 4 * 1024 * 1024,
            orphan_cleanup_age_secs: 3600,
            volume_format: None,
        }
    }
}

impl BlockGcConfig {
    #[allow(dead_code)]
    pub fn with_volume_format(mut self, volume_format: impl Into<String>) -> Self {
        self.volume_format = Some(volume_format.into());
        self
    }
}

pub struct BlockStoreGC<M: ?Sized, B> {
    meta_store: Arc<M>,
    block_store: Arc<B>,
    trash_cursor: AtomicU64,
    chunk_size: u64,
    trash_retention_secs: Option<u64>,
    include_legacy: bool,
    trash_guard: Arc<dyn Fn(i64) -> bool + Send + Sync>,
}

impl<M: ?Sized, B> BlockStoreGC<M, B>
where
    M: MetaStore + Send + Sync + 'static,
    B: BlockStore + Send + Sync + 'static,
{
    pub fn new(meta_store: Arc<M>, block_store: Arc<B>) -> Self {
        Self {
            meta_store,
            block_store,
            include_legacy: false,
            trash_guard: Arc::new(|_| true),
            trash_cursor: AtomicU64::new(0),
            chunk_size: crate::chunk::ChunkLayout::default().chunk_size,
            trash_retention_secs: crate::meta::config::CompactConfig::default()
                .trash_retention_secs,
        }
    }

    pub fn with_trash_policy(
        mut self,
        chunk_size: u64,
        retention_secs: Option<u64>,
        include_legacy: bool,
    ) -> Self {
        self.chunk_size = chunk_size;
        self.include_legacy = include_legacy;
        self.trash_retention_secs = retention_secs;
        self
    }

    pub(crate) fn with_trash_guard(
        mut self,
        guard: Arc<dyn Fn(i64) -> bool + Send + Sync>,
    ) -> Self {
        self.trash_guard = guard;
        self
    }

    async fn expire_trash(
        &self,
        limit: usize,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), MetaError> {
        if limit == 0 || self.chunk_size == 0 {
            return Ok(());
        }
        // Protected or young records can fill many pages. Advance over a
        // bounded number of idle pages without multiplying the delete budget.
        for _ in 0..4 {
            if self.expire_trash_page(limit, now).await? {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    /// Stop at the end of a scan or after one page containing cleanup work.
    async fn expire_trash_page(
        &self,
        limit: usize,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, MetaError> {
        let cursor = self.trash_cursor.load(Ordering::Relaxed);
        let (next, entries) = self.meta_store.trash_gc_page(cursor, limit).await?;
        self.trash_cursor.store(next, Ordering::Relaxed);
        let mut attempted = 0usize;
        let mut busy = 0usize;
        for (ino, raw) in entries {
            // A missing record here denotes a previously claimed, resumable job.
            if let Some(raw) = raw {
                let Some(retention) = self.trash_retention_secs else {
                    continue;
                };
                let Ok(record) =
                    serde_json::from_slice::<crate::meta::trash::ControlTrashMetadata>(&raw)
                else {
                    warn!(ino, "invalid trash record, retaining file");
                    continue;
                };
                if !(record.gc_version == 1 || (record.gc_version == 0 && self.include_legacy)) {
                    continue;
                }
                let Ok(deleted_at) = chrono::DateTime::parse_from_rfc3339(&record.deleted_at)
                else {
                    warn!(ino, "invalid trash timestamp, retaining file");
                    continue;
                };
                let Ok(age) = now.signed_duration_since(deleted_at).to_std() else {
                    continue;
                };
                if age.as_secs() < retention {
                    continue;
                }
                if !(self.trash_guard)(ino) {
                    busy += 1;
                    continue;
                }
                attempted += 1;
                match self.meta_store.claim_trash(ino, &raw).await {
                    Ok(true) => {}
                    Ok(false) => continue, // Restore or a newer deletion won.
                    Err(error) => {
                        warn!(ino, %error, "could not claim expired trash, will retry");
                        continue;
                    }
                }
            } else {
                attempted += 1;
            }
            if let Err(error) = self
                .meta_store
                .drain_claimed_trash(ino, self.chunk_size)
                .await
            {
                warn!(ino, %error, "could not queue trash slices, will retry");
            }
        }
        debug!(cursor, next, attempted, busy, "trash GC page");
        Ok(next == 0 || next == cursor || attempted != 0)
    }
    pub fn start(self, config: BlockGcConfig) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = interval(config.interval);

            info!(
                interval_secs = config.interval.as_secs(),
                min_age_secs = config.min_age_secs,
                batch_size = config.batch_size,
                "BlockStore GC started"
            );

            loop {
                ticker.tick().await;

                if let Err(e) = self.run_gc_cycle(&config).await {
                    error!(error = %e, "GC cycle failed");
                }
            }
        })
    }

    pub async fn run_gc_cycle(&self, config: &BlockGcConfig) -> Result<(), GCError> {
        self.run_gc_cycle_at(config, chrono::Utc::now()).await
    }

    pub(crate) async fn run_gc_cycle_at(
        &self,
        config: &BlockGcConfig,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), GCError> {
        if config.volume_format.as_deref() == Some("native-workspace") {
            return Err(GCError::UnsupportedVolumeFormat);
        }
        // Queue retired slices durably first. The existing two-phase collector
        // handles block deletion, retries and shared coalesced objects.
        if let Err(error) = self.expire_trash(config.batch_size, now).await {
            warn!(%error, "trash scan failed; continuing ordinary GC");
        }
        let pending_deletions = self
            .meta_store
            .process_delayed_slices(config.batch_size, config.min_age_secs)
            .await
            .map_err(GCError::MetaError)?;

        let deleted_count = pending_deletions.len();

        if deleted_count > 0 {
            info!(
                deleted_count = deleted_count,
                "GC cycle: processed delayed slices, deleting block data..."
            );

            let mut confirmed_ids = Vec::new();

            for (slice_id, offset, size, delayed_id) in pending_deletions {
                if let Err(e) = self
                    .delete_slice_blocks(slice_id, offset, size, config.block_size)
                    .await
                {
                    warn!(
                        slice_id = slice_id,
                        offset = offset,
                        size = size,
                        error = %e,
                        "Failed to delete slice blocks from block store, will retry later"
                    );
                } else {
                    confirmed_ids.push(delayed_id);
                }
            }

            if !confirmed_ids.is_empty()
                && let Err(e) = self
                    .meta_store
                    .confirm_delayed_deleted(&confirmed_ids)
                    .await
            {
                warn!(
                    count = confirmed_ids.len(),
                    error = %e,
                    "Failed to confirm delayed deletions"
                );
            }

            info!(
                deleted_count = deleted_count,
                confirmed_count = confirmed_ids.len(),
                "GC cycle: delayed slices processed"
            );
        }

        match self
            .meta_store
            .cleanup_orphan_uncommitted_slices(config.orphan_cleanup_age_secs, config.batch_size)
            .await
        {
            Ok(orphans) if !orphans.is_empty() => {
                let mut cleaned_slice_ids = Vec::new();
                for (slice_id, size) in &orphans {
                    if let Err(e) = self
                        .delete_slice_blocks(*slice_id, 0, *size, config.block_size)
                        .await
                    {
                        warn!(
                            slice_id = slice_id,
                            error = %e,
                            "Failed to delete orphan slice blocks, will retry later"
                        );
                    } else {
                        debug!(slice_id = slice_id, "Deleted orphan slice blocks");
                        cleaned_slice_ids.push(*slice_id);
                    }
                }
                if let Err(e) = self
                    .meta_store
                    .delete_uncommitted_slices(&cleaned_slice_ids)
                    .await
                {
                    warn!(
                        count = cleaned_slice_ids.len(),
                        error = %e,
                        "Failed to delete uncommitted slice records, will retry in next GC cycle"
                    );
                } else {
                    info!(
                        count = cleaned_slice_ids.len(),
                        "Cleaned up orphan uncommitted slice records"
                    );
                }
            }
            Ok(_) => {
                debug!("GC cycle: no orphan uncommitted slices found");
            }
            Err(e) => {
                warn!(error = %e, "Failed to cleanup orphan uncommitted slices");
            }
        }

        if deleted_count == 0 {
            debug!("GC cycle completed, no slices to process");
        }

        Ok(())
    }

    async fn delete_slice_blocks(
        &self,
        slice_id: u64,
        _chunk_offset: u64,
        size: u64,
        block_size: u64,
    ) -> Result<(), GCError> {
        if size == 0 {
            return Ok(());
        }

        if let Some((group, slot)) = crate::chunk::store::coalesce::decode_id(slice_id)
            && self.meta_store.supports_write_coalescing()
            && let Some(all_dead) = self.meta_store.retire_coalesced_member(group, slot).await?
        {
            if all_dead {
                self.block_store
                    .delete_coalesced_group(group)
                    .await
                    .map_err(|e| GCError::BlockStoreError(e.to_string()))?;
                self.meta_store.forget_coalesced_group(group).await?;
            }
            return Ok(());
        }

        // Block keys are (slice_id, slice_relative_block_index), so deletion always
        // starts from block index 0 for the target slice. chunk_offset is kept in
        // metadata for audit/replay context and is intentionally not used here.
        let num_blocks = size.div_ceil(block_size);

        if num_blocks == 0 {
            return Ok(());
        }
        self.block_store
            .delete_range((slice_id, 0), num_blocks)
            .await
            .map_err(|e| {
                GCError::BlockStoreError(format!(
                    "Failed to delete blocks for slice {}: {}",
                    slice_id, e
                ))
            })?;

        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum GCError {
    #[error("MetaStore error: {0}")]
    MetaError(#[from] MetaError),
    #[error("BlockStore error: {0}")]
    BlockStoreError(String),
    #[error("legacy block GC is disabled for native-workspace")]
    UnsupportedVolumeFormat,
}
