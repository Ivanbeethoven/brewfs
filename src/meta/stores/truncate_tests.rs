use super::{DatabaseMetaStore, EtcdMetaStore, RedisMetaStore};
use crate::chunk::SliceDesc;
use crate::chunk::compact::{BlockGcConfig, BlockStoreGC};
use crate::chunk::store::{BlockKey, BlockStore, InMemoryBlockStore};
use crate::meta::config::{Config, DatabaseConfig, DatabaseType};
use crate::meta::store::MetaStore;
use crate::vfs::chunk_id_for;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const BLOCK_SIZE: u64 = 4 * 1024 * 1024;
const CHUNK_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Default)]
struct RetryBlockStore {
    inner: InMemoryBlockStore,
    fail_deletes: AtomicBool,
}

#[async_trait::async_trait]
impl BlockStore for RetryBlockStore {
    async fn write_fresh_range(
        &self,
        key: BlockKey,
        offset: u64,
        data: &[u8],
    ) -> anyhow::Result<u64> {
        self.inner.write_fresh_range(key, offset, data).await
    }

    async fn read_range(&self, key: BlockKey, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        self.inner.read_range(key, offset, buf).await
    }

    async fn delete_range(&self, key: BlockKey, count: u64) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.fail_deletes.load(Ordering::SeqCst),
            "injected deletion failure"
        );
        self.inner.delete_range(key, count).await
    }
}

async fn assert_truncate_gc<M: MetaStore + Send + Sync + 'static>(store: M, partial: bool) {
    let store = Arc::new(store);
    let blocks = Arc::new(RetryBlockStore::default());
    let gc = BlockStoreGC::new(store.clone(), blocks.clone());
    let config = BlockGcConfig {
        min_age_secs: -1,
        block_size: BLOCK_SIZE,
        ..Default::default()
    };

    // Exercise both compaction APIs and a subsequent truncate of a shortened slice.
    for mode in 0..3 {
        let ino = store
            .create_file(
                store.root_ino(),
                format!("truncate-gc-{partial}-{mode}-{}", uuid::Uuid::new_v4()),
            )
            .await
            .unwrap();
        let chunk_id = chunk_id_for(ino, 0).unwrap();
        let slice = SliceDesc {
            slice_id: store.next_id(crate::meta::SLICE_ID_KEY).await.unwrap() as u64,
            chunk_id,
            offset: 0,
            length: 2 * BLOCK_SIZE,
        };
        for index in 0..2 {
            blocks
                .write_fresh_range((slice.slice_id, index), 0, &[42])
                .await
                .unwrap();
        }
        store.append_slice(chunk_id, slice).await.unwrap();
        let past_eof = SliceDesc {
            slice_id: store.next_id(crate::meta::SLICE_ID_KEY).await.unwrap() as u64,
            offset: 3 * BLOCK_SIZE,
            length: 1,
            ..slice
        };
        store.append_slice(chunk_id, past_eof).await.unwrap();
        blocks
            .write_fresh_range((past_eof.slice_id, 0), 0, &[44])
            .await
            .unwrap();
        let tail = SliceDesc {
            slice_id: store.next_id(crate::meta::SLICE_ID_KEY).await.unwrap() as u64,
            chunk_id: chunk_id_for(ino, 1).unwrap(),
            ..slice
        };
        for index in 0..2 {
            blocks
                .write_fresh_range((tail.slice_id, index), 0, &[43])
                .await
                .unwrap();
        }
        store.append_slice(tail.chunk_id, tail).await.unwrap();
        store
            .extend_file_size(ino, CHUNK_SIZE + tail.length)
            .await
            .unwrap();
        // No uncommitted record can rescue a forgotten committed slice.
        store.confirm_slice_committed(slice.slice_id).await.unwrap();

        if partial {
            // Repeated shortening must preserve the first physical length.
            store.truncate(ino, BLOCK_SIZE, CHUNK_SIZE).await.unwrap();
            store.truncate(ino, 1, CHUNK_SIZE).await.unwrap();
            gc.run_gc_cycle(&config).await.unwrap();
            for index in 0..2 {
                let mut byte = [0];
                blocks
                    .read_range((slice.slice_id, index), 0, &mut byte)
                    .await
                    .unwrap();
                assert_eq!(byte, [42], "GC deleted a still-owned slice");
            }
            let surviving = store.get_slices(chunk_id).await.unwrap();
            assert_eq!(surviving.len(), 1);
            assert_eq!(surviving[0].length, 1);
            if mode < 2 {
                let delayed = SliceDesc::encode_delayed_data(&surviving, &[slice.slice_id]);
                if mode == 0 {
                    store
                        .replace_slices_for_compact(chunk_id, &[], &delayed)
                        .await
                        .unwrap();
                } else {
                    store
                        .replace_slices_for_compact_with_version(
                            chunk_id,
                            &[],
                            &delayed,
                            &surviving,
                        )
                        .await
                        .unwrap();
                }
            } else {
                store.truncate(ino, 0, CHUNK_SIZE).await.unwrap();
            }
        } else {
            store.truncate(ino, 0, CHUNK_SIZE).await.unwrap();
        }

        // Fresh deletion records still honor the reader grace period.
        gc.run_gc_cycle(&BlockGcConfig {
            min_age_secs: 3600,
            ..config.clone()
        })
        .await
        .unwrap();
        let mut byte = [0];
        blocks
            .read_range((slice.slice_id, 0), 0, &mut byte)
            .await
            .unwrap();
        blocks.fail_deletes.store(true, Ordering::SeqCst);
        gc.run_gc_cycle(&config).await.unwrap();
        let pending = store.process_delayed_slices(100, -1).await.unwrap();
        assert!(
            pending
                .iter()
                .any(|&(id, _, size, _)| id == slice.slice_id && size == slice.length),
            "failed deletion lost the original physical extent"
        );
        blocks
            .read_range((slice.slice_id, 1), 0, &mut byte)
            .await
            .unwrap();
        blocks.fail_deletes.store(false, Ordering::SeqCst);
        gc.run_gc_cycle(&config).await.unwrap();
        for index in 0..2 {
            assert!(
                blocks
                    .read_range((slice.slice_id, index), 0, &mut byte)
                    .await
                    .is_err(),
                "truncate leaked committed slice {} block {index}",
                slice.slice_id
            );
            assert!(
                blocks
                    .read_range((tail.slice_id, index), 0, &mut byte)
                    .await
                    .is_err(),
                "truncate leaked a discarded tail chunk"
            );
        }
        assert!(store.get_slices(chunk_id).await.unwrap().is_empty());
        assert!(
            blocks
                .read_range((past_eof.slice_id, 0), 0, &mut byte)
                .await
                .is_err(),
            "truncate leaked a discarded slice in the partial chunk"
        );
        assert!(
            store
                .process_delayed_slices(100, -1)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

fn config(db_config: DatabaseType) -> Config {
    Config {
        database: DatabaseConfig { db_config },
        cache: Default::default(),
        client: Default::default(),
        compact: Default::default(),
    }
}

async fn assert_trash_gc<M: MetaStore + Send + Sync + 'static>(store: M) {
    use crate::meta::trash::{CONTROL_TRASH_XATTR_NAME, ControlTrashMetadata};
    let store = Arc::new(store);
    let blocks = Arc::new(RetryBlockStore::default());
    let week = chrono::Duration::days(7);
    let weekly_gc = || {
        BlockStoreGC::new(store.clone(), blocks.clone()).with_trash_policy(
            CHUNK_SIZE,
            Some(week.num_seconds() as u64),
            false,
        )
    };
    let gc = weekly_gc();
    let cfg = BlockGcConfig::default();
    let root = store.root_ino();
    let mut files = Vec::new();
    for _ in 0..2 {
        let name = format!("trash-{}", uuid::Uuid::new_v4());
        let ino = store.create_file(root, name.clone()).await.unwrap();
        let mut ids = Vec::new();
        for index in [0, 2] {
            let cid = chunk_id_for(ino, index).unwrap();
            let sid = store.next_id(crate::meta::SLICE_ID_KEY).await.unwrap() as u64;
            for block in 0..2 {
                blocks
                    .write_fresh_range((sid, block), 0, &[42])
                    .await
                    .unwrap();
            }
            let slice = SliceDesc {
                slice_id: sid,
                chunk_id: cid,
                offset: 0,
                length: BLOCK_SIZE + 1,
            };
            store
                .write(ino, cid, slice, index * CHUNK_SIZE + slice.length)
                .await
                .unwrap();
            ids.push(sid);
        }
        files.push((ino, name, ids));
    }
    let (ino, ref name, ref ids) = files[0];
    let other_link = format!("alias-{ino}");
    store.link(ino, root, &other_link).await.unwrap();
    store.unlink(root, &other_link).await.unwrap();
    gc.run_gc_cycle_at(&cfg, chrono::Utc::now() + chrono::Duration::days(30))
        .await
        .unwrap();
    assert_eq!(store.lookup(root, name).await.unwrap(), Some(ino));
    assert!(!store.get_deleted_files().await.unwrap().contains(&ino));
    store.unlink(root, name).await.unwrap();
    let raw = store
        .get_xattr(ino, CONTROL_TRASH_XATTR_NAME)
        .await
        .unwrap()
        .unwrap();
    let record: ControlTrashMetadata = serde_json::from_slice(&raw).unwrap();
    assert_eq!(record.gc_version, 1);
    let deleted = chrono::DateTime::parse_from_rfc3339(&record.deleted_at)
        .unwrap()
        .to_utc();
    // Without an explicit deadline even a very old deletion stays recoverable.
    BlockStoreGC::new(store.clone(), blocks.clone())
        .run_gc_cycle_at(&cfg, deleted + chrono::Duration::days(3650))
        .await
        .unwrap();
    assert!(store.get_deleted_files().await.unwrap().contains(&ino));
    assert_eq!(
        store
            .get_xattr(ino, CONTROL_TRASH_XATTR_NAME)
            .await
            .unwrap(),
        Some(raw.clone())
    );

    gc.run_gc_cycle_at(&cfg, deleted + week - chrono::Duration::nanoseconds(1))
        .await
        .unwrap();
    store
        .restore_deleted_file(ino, root, name.clone())
        .await
        .unwrap();
    assert_eq!(store.lookup(root, name).await.unwrap(), Some(ino));
    assert_eq!(
        store
            .get_slices(chunk_id_for(ino, 2).unwrap())
            .await
            .unwrap()
            .len(),
        1
    );
    store.unlink(root, name).await.unwrap();
    // A stale claim cannot consume a new deletion of the same inode.
    let fresh = store
        .get_xattr(ino, CONTROL_TRASH_XATTR_NAME)
        .await
        .unwrap()
        .unwrap();
    let record: ControlTrashMetadata = serde_json::from_slice(&fresh).unwrap();
    let deleted = chrono::DateTime::parse_from_rfc3339(&record.deleted_at)
        .unwrap()
        .to_utc();
    let expiry = deleted + week;
    let legacy = serde_json::to_vec(&serde_json::json!({
        "deleted_at": record.deleted_at, "original_path": record.original_path
    }))
    .unwrap();
    for invalid in [b"bad".as_slice(), &legacy] {
        store
            .set_xattr(ino, CONTROL_TRASH_XATTR_NAME, invalid, 0)
            .await
            .unwrap();
        gc.run_gc_cycle_at(&cfg, expiry).await.unwrap();
        assert!(store.get_deleted_files().await.unwrap().contains(&ino));
    }
    store
        .set_xattr(ino, CONTROL_TRASH_XATTR_NAME, &fresh, 0)
        .await
        .unwrap();
    assert_ne!(raw, fresh);
    assert!(!store.claim_trash(ino, &raw).await.unwrap());
    gc.run_gc_cycle_at(&cfg, deleted - week).await.unwrap();
    let guarded = weekly_gc().with_trash_guard(Arc::new(|_| false));
    guarded.run_gc_cycle_at(&cfg, expiry).await.unwrap();
    assert!(store.stat(ino).await.unwrap().is_some());
    blocks.fail_deletes.store(true, Ordering::SeqCst);
    gc.run_gc_cycle_at(&cfg, expiry).await.unwrap();
    assert!(
        store
            .restore_deleted_file(ino, root, name.clone())
            .await
            .is_err()
    );
    blocks.fail_deletes.store(false, Ordering::SeqCst);
    let restarted = BlockStoreGC::new(store.clone(), blocks.clone());
    restarted.run_gc_cycle(&cfg).await.unwrap();
    restarted.run_gc_cycle(&cfg).await.unwrap();
    assert!(!store.get_deleted_files().await.unwrap().contains(&ino));
    assert!(store.stat(ino).await.unwrap().is_none());
    for index in [0, 2] {
        assert!(
            store
                .get_slices(chunk_id_for(ino, index).unwrap())
                .await
                .unwrap()
                .is_empty()
        );
    }
    for block in 0..2 {
        for sid in ids {
            assert!(blocks.read_range((*sid, block), 0, &mut [0]).await.is_err());
        }
        for sid in &files[1].2 {
            let mut buf = [0];
            blocks.read_range((*sid, block), 0, &mut buf).await.unwrap();
            assert_eq!(buf, [42]);
        }
    }
}

async fn assert_trash_race<M: MetaStore + Send + Sync + 'static>(store: M) {
    use crate::meta::trash::CONTROL_TRASH_XATTR_NAME;
    let store = Arc::new(store);
    let blocks = Arc::new(RetryBlockStore::default());
    let cfg = BlockGcConfig::default();
    let gc = BlockStoreGC::new(store.clone(), blocks.clone()).with_trash_policy(
        CHUNK_SIZE,
        Some(10),
        false,
    );
    let root = store.root_ino();
    let name = format!("race-{}", uuid::Uuid::new_v4());
    let ino = store.create_file(root, name.clone()).await.unwrap();
    let cid = chunk_id_for(ino, 0).unwrap();
    let sid = store.next_id(crate::meta::SLICE_ID_KEY).await.unwrap() as u64;
    blocks.write_fresh_range((sid, 0), 0, &[17]).await.unwrap();
    store
        .write(
            ino,
            cid,
            SliceDesc {
                slice_id: sid,
                chunk_id: cid,
                offset: 0,
                length: 1,
            },
            1,
        )
        .await
        .unwrap();
    store.unlink(root, &name).await.unwrap();
    let raw = store
        .get_xattr(ino, CONTROL_TRASH_XATTR_NAME)
        .await
        .unwrap()
        .unwrap();
    let (claim, restore) = tokio::join!(
        store.claim_trash(ino, &raw),
        store.restore_deleted_file(ino, root, name.clone())
    );
    let won = claim.unwrap();
    assert_ne!(won, restore.is_ok());
    // Simulate collector exit immediately after winning a durable claim.
    gc.run_gc_cycle(&cfg).await.unwrap();
    if won {
        assert!(store.stat(ino).await.unwrap().is_none());
        assert!(blocks.read_range((sid, 0), 0, &mut [0]).await.is_err());
    } else {
        assert_eq!(store.lookup(root, &name).await.unwrap(), Some(ino));
        let mut byte = [0];
        blocks.read_range((sid, 0), 0, &mut byte).await.unwrap();
        assert_eq!(byte, [17]);
    }

    let name = format!("legacy-{}", uuid::Uuid::new_v4());
    let ino = store.create_file(root, name.clone()).await.unwrap();
    store.unlink(root, &name).await.unwrap();
    let legacy = br#"{"original_path":"/legacy","deleted_at":"2020-01-01T00:00:00Z"}"#;
    store
        .set_xattr(ino, CONTROL_TRASH_XATTR_NAME, legacy, 0)
        .await
        .unwrap();
    let epoch = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
        .unwrap()
        .to_utc();
    let later = epoch + chrono::Duration::seconds(10);
    gc.run_gc_cycle_at(&cfg, later).await.unwrap();
    let disabled =
        BlockStoreGC::new(store.clone(), blocks.clone()).with_trash_policy(CHUNK_SIZE, None, true);
    disabled.run_gc_cycle_at(&cfg, later).await.unwrap();
    let migrated =
        BlockStoreGC::new(store.clone(), blocks).with_trash_policy(CHUNK_SIZE, Some(10), true);
    migrated
        .run_gc_cycle_at(&cfg, later - chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert!(store.stat(ino).await.unwrap().is_some());
    migrated.run_gc_cycle_at(&cfg, later).await.unwrap();
    assert!(store.stat(ino).await.unwrap().is_none());
}

#[tokio::test]
async fn trash_gc_sqlite() {
    let store = DatabaseMetaStore::from_config(config(DatabaseType::Sqlite {
        url: "sqlite::memory:".into(),
    }))
    .await
    .unwrap();
    assert_trash_gc(store).await;
    let store = DatabaseMetaStore::from_config(config(DatabaseType::Sqlite {
        url: "sqlite::memory:".into(),
    }))
    .await
    .unwrap();
    assert_trash_race(store).await;
}

#[tokio::test]
#[ignore = "requires isolated Redis via BREWFS_REDIS_TEST_URL"]
#[serial_test::serial]
async fn trash_gc_redis() {
    let url = std::env::var("BREWFS_REDIS_TEST_URL").unwrap();
    let store = RedisMetaStore::from_config(config(DatabaseType::Redis { url: url.clone() }))
        .await
        .unwrap();
    assert_trash_gc(store).await;
    let store = RedisMetaStore::from_config(config(DatabaseType::Redis { url: url.clone() }))
        .await
        .unwrap();
    assert_trash_race(store).await;

    // Crash after the first page of a very sparse inode, then reconnect
    // without automatic expiry. The existing transfer must still finish.
    let blocks = Arc::new(RetryBlockStore::default());
    let name = format!("resume-{}", uuid::Uuid::new_v4());
    let (ino, sid, cid) = {
        let store = RedisMetaStore::from_config(config(DatabaseType::Redis { url: url.clone() }))
            .await
            .unwrap();
        let root = store.root_ino();
        let ino = store.create_file(root, name.clone()).await.unwrap();
        let cid = chunk_id_for(ino, 128).unwrap();
        let sid = store.next_id(crate::meta::SLICE_ID_KEY).await.unwrap() as u64;
        blocks.write_fresh_range((sid, 0), 0, &[19]).await.unwrap();
        let slice = SliceDesc {
            slice_id: sid,
            chunk_id: cid,
            offset: 0,
            length: 1,
        };
        store
            .write(ino, cid, slice, 128 * CHUNK_SIZE + 1)
            .await
            .unwrap();
        store.unlink(root, &name).await.unwrap();
        let raw = store
            .get_xattr(ino, crate::meta::trash::CONTROL_TRASH_XATTR_NAME)
            .await
            .unwrap()
            .unwrap();
        assert!(store.claim_trash(ino, &raw).await.unwrap());
        store.drain_claimed_trash(ino, CHUNK_SIZE).await.unwrap();
        assert_eq!(store.get_slices(cid).await.unwrap(), vec![slice]);
        store.remove_file_metadata(ino).await.unwrap();
        (ino, sid, cid)
    };
    let store = Arc::new(
        RedisMetaStore::from_config(config(DatabaseType::Redis { url }))
            .await
            .unwrap(),
    );
    assert!(
        store
            .restore_deleted_file(ino, store.root_ino(), name)
            .await
            .is_err()
    );
    let gc =
        BlockStoreGC::new(store.clone(), blocks.clone()).with_trash_policy(CHUNK_SIZE, None, false);
    gc.run_gc_cycle(&Default::default()).await.unwrap();
    assert!(store.get_slices(cid).await.unwrap().is_empty());
    assert!(!store.get_deleted_files().await.unwrap().contains(&ino));
    assert!(blocks.read_range((sid, 0), 0, &mut [0]).await.is_err());
}

#[tokio::test]
async fn truncate_to_zero_gc_sqlite() {
    let store = DatabaseMetaStore::from_config(config(DatabaseType::Sqlite {
        url: "sqlite::memory:".into(),
    }))
    .await
    .unwrap();
    assert_truncate_gc(store, false).await;
}

#[tokio::test]
async fn partial_truncate_gc_sqlite() {
    let store = DatabaseMetaStore::from_config(config(DatabaseType::Sqlite {
        url: "sqlite::memory:".into(),
    }))
    .await
    .unwrap();
    assert_truncate_gc(store, true).await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via BREWFS_POSTGRES_TEST_URL"]
#[serial_test::serial]
async fn truncate_to_zero_gc_postgres() {
    let url = std::env::var("BREWFS_POSTGRES_TEST_URL").unwrap();
    let store = DatabaseMetaStore::from_config(config(DatabaseType::Postgres { url }))
        .await
        .unwrap();
    assert_truncate_gc(store, false).await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via BREWFS_POSTGRES_TEST_URL"]
#[serial_test::serial]
async fn partial_truncate_gc_postgres() {
    let url = std::env::var("BREWFS_POSTGRES_TEST_URL").unwrap();
    let store = DatabaseMetaStore::from_config(config(DatabaseType::Postgres { url }))
        .await
        .unwrap();
    assert_truncate_gc(store, true).await;
}

#[tokio::test]
#[ignore = "requires isolated Redis via BREWFS_REDIS_TEST_URL"]
#[serial_test::serial]
async fn truncate_to_zero_gc_redis() {
    let url = std::env::var("BREWFS_REDIS_TEST_URL").unwrap();
    let store = RedisMetaStore::from_config(config(DatabaseType::Redis { url }))
        .await
        .unwrap();
    assert_truncate_gc(store, false).await;
}

#[tokio::test]
#[ignore = "requires isolated Redis via BREWFS_REDIS_TEST_URL"]
#[serial_test::serial]
async fn partial_truncate_gc_redis() {
    let url = std::env::var("BREWFS_REDIS_TEST_URL").unwrap();
    let store = RedisMetaStore::from_config(config(DatabaseType::Redis { url }))
        .await
        .unwrap();
    assert_truncate_gc(store, true).await;
}

#[tokio::test]
#[ignore = "requires isolated etcd via BREWFS_ETCD_TEST_URL"]
#[serial_test::serial]
async fn truncate_to_zero_gc_etcd() {
    let url = std::env::var("BREWFS_ETCD_TEST_URL").unwrap();
    let store = EtcdMetaStore::from_config(config(DatabaseType::Etcd { urls: vec![url] }))
        .await
        .unwrap();
    assert_truncate_gc(store, false).await;
}

#[tokio::test]
#[ignore = "requires isolated etcd via BREWFS_ETCD_TEST_URL"]
#[serial_test::serial]
async fn partial_truncate_gc_etcd() {
    let url = std::env::var("BREWFS_ETCD_TEST_URL").unwrap();
    let store = EtcdMetaStore::from_config(config(DatabaseType::Etcd { urls: vec![url] }))
        .await
        .unwrap();
    assert_truncate_gc(store, true).await;
}

#[tokio::test]
#[ignore = "requires isolated etcd via BREWFS_ETCD_TEST_URL"]
#[serial_test::serial]
async fn truncate_gc_etcd_batches_many_chunks_and_slices() {
    let url = std::env::var("BREWFS_ETCD_TEST_URL").unwrap();
    let store = Arc::new(
        EtcdMetaStore::from_config(config(DatabaseType::Etcd { urls: vec![url] }))
            .await
            .unwrap(),
    );
    let blocks = Arc::new(InMemoryBlockStore::new());
    let ino = store
        .create_file(
            store.root_ino(),
            format!("truncate-batch-{}", uuid::Uuid::new_v4()),
        )
        .await
        .unwrap();
    let mut keys = Vec::new();
    for index in 0..60 {
        let chunk_id = chunk_id_for(ino, index).unwrap();
        // Both the file's chunk count and its first chunk's slice count exceed
        // the etcd transaction write limit.
        for _ in 0..if index == 0 { 60 } else { 1 } {
            let slice_id = store.next_id(crate::meta::SLICE_ID_KEY).await.unwrap() as u64;
            store
                .append_slice(
                    chunk_id,
                    SliceDesc {
                        slice_id,
                        chunk_id,
                        offset: 0,
                        length: 1,
                    },
                )
                .await
                .unwrap();
            blocks
                .write_fresh_range((slice_id, 0), 0, &[42])
                .await
                .unwrap();
            keys.push((slice_id, 0));
        }
    }
    store.extend_file_size(ino, 60 * CHUNK_SIZE).await.unwrap();
    store.truncate(ino, 0, CHUNK_SIZE).await.unwrap();
    for index in 0..60 {
        assert!(
            store
                .get_slices(chunk_id_for(ino, index).unwrap())
                .await
                .unwrap()
                .is_empty()
        );
    }
    let gc = BlockStoreGC::new(store.clone(), blocks.clone());
    let config = BlockGcConfig {
        min_age_secs: -1,
        batch_size: 100,
        ..Default::default()
    };
    for _ in 0..keys.len().div_ceil(config.batch_size) {
        gc.run_gc_cycle(&config).await.unwrap();
    }
    for key in keys {
        assert!(
            blocks.read_range(key, 0, &mut [0]).await.is_err(),
            "batched truncate leaked {key:?}"
        );
    }
    assert!(
        store
            .process_delayed_slices(100, -1)
            .await
            .unwrap()
            .is_empty()
    );
}
