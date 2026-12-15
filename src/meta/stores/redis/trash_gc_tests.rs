//! End-to-end trash test with a private, restartable Redis and real block files.
//! Run with cargo test --lib redis_trash_gc_restart -- --ignored --nocapture.

use super::{DELAYED_INDEX_KEY, DELAYED_KEY_PREFIX, DELETED_SET_KEY, RedisMetaStore};
use crate::cadapter::{client::ObjectClient, localfs::LocalFsBackend};
use crate::chunk::{
    BlockGcConfig, BlockStoreGC, SliceDesc,
    cache::ChunksCacheConfig,
    store::{BlockStore, BlockStoreConfig, ObjectBlockStore},
};
use crate::control::protocol::ControlResponse;
use crate::meta::{
    SLICE_ID_KEY,
    client::{MetaClient, MetaClientOptions},
    config::{Config, DatabaseConfig, DatabaseType},
    store::MetaStore,
    trash::CONTROL_TRASH_XATTR_NAME,
};
use crate::vfs::chunk_id_for;
use chrono::{Duration, Utc};
use futures::{StreamExt, stream};
use redis::AsyncCommands;
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
};

const DELETED: usize = 9080;
const LIVE: usize = 4;
const CLIENTS: usize = 10;

// Never use the user's Redis URL. Each launch listens on a new private
// socket, replaying the same temporary AOF after an abrupt process exit.
struct Server {
    child: Child,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start(root: &Path, generation: u8) -> Self {
        let socket = root.join(format!("redis-{generation}.sock"));
        let exe =
            std::env::var_os("BREWFS_TEST_REDIS_BIN").unwrap_or_else(|| "redis-server".into());
        let child = Command::new(exe)
            .args(["--port", "0", "--unixsocket"])
            .arg(&socket)
            .args(["--unixsocketperm", "700", "--dir"])
            .arg(root)
            .args([
                "--save",
                "",
                "--appendonly",
                "yes",
                "--appendfsync",
                "always",
                "--auto-aof-rewrite-percentage",
                "0",
            ])
            .stdout(Stdio::null())
            .spawn()
            .expect("start private redis-server");
        let mut server = Self {
            child,
            url: format!("redis+unix://{}", socket.display()),
        };
        let client = redis::Client::open(server.url.as_str()).unwrap();
        for _ in 0..500 {
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "private Redis exited"
            );
            if let Ok(mut conn) = client.get_multiplexed_async_connection().await
                && redis::cmd("PING")
                    .query_async::<String>(&mut conn)
                    .await
                    .is_ok_and(|reply| reply == "PONG")
            {
                return server;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("private Redis failed to become ready");
    }

    async fn connect(&self) -> Arc<RedisMetaStore> {
        Arc::new(
            RedisMetaStore::from_config(Config {
                database: DatabaseConfig {
                    db_config: DatabaseType::Redis {
                        url: self.url.clone(),
                    },
                },
                cache: Default::default(),
                client: Default::default(),
                compact: Default::default(),
            })
            .await
            .unwrap(),
        )
    }
}

async fn objects(dir: &Path, cache: &Path) -> Arc<ObjectBlockStore<LocalFsBackend>> {
    Arc::new(
        ObjectBlockStore::new_with_configs_async(
            ObjectClient::new(LocalFsBackend::new(dir)),
            ChunksCacheConfig {
                disk_storage_dir: Some(cache.to_owned()),
                max_hot_bytes: 0,
                max_disk_bytes: 0,
                ..Default::default()
            },
            BlockStoreConfig {
                page_cache_capacity: 0,
                populate_write_cache_after_upload: false,
                write_coalesce_bytes: 0,
                ..Default::default()
            },
        )
        .await
        .unwrap(),
    )
}

async fn test_client(server: &Server, ignore_case: bool) -> Arc<MetaClient<RedisMetaStore>> {
    let ttl = std::time::Duration::from_millis(300);
    MetaClient::with_options(
        server.connect().await,
        Default::default(),
        crate::meta::config::CacheTtl {
            inode_ttl: ttl,
            path_ttl: ttl,
        },
        MetaClientOptions {
            no_background_jobs: true,
            case_insensitive: ignore_case,
            ..Default::default()
        },
    )
}

#[tokio::test]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_polling_does_not_refresh_directory_snapshot() {
    use crate::meta::layer::MetaLayer;
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let writer = server.connect().await;
    let root = writer.root_ino();
    let mut clients = vec![];
    for _ in 1..CLIENTS {
        let client = test_client(&server, false).await;
        assert!(client.readdir(root).await.unwrap().is_empty());
        clients.push(client);
    }
    let dir = writer.mkdir(root, "shared".into()).await.unwrap();
    let file = writer
        .create_file(dir, "vis-from-01.txt".into())
        .await
        .unwrap();
    let start = std::time::Instant::now();
    let mut seen = [false; CLIENTS - 1];
    while start.elapsed() < std::time::Duration::from_millis(1500) {
        for (index, client) in clients.iter().enumerate() {
            if !seen[index] && client.lookup(root, "shared").await.unwrap() == Some(dir) {
                seen[index] = client
                    .lookup_path_with_attr("/shared/vis-from-01.txt")
                    .await
                    .unwrap()
                    .is_some_and(|(ino, _)| ino == file);
            }
        }
        if seen.iter().all(|v| *v) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    eprintln!(
        "remote clients seen after {:?} (TTL 300 ms): {seen:?}",
        start.elapsed()
    );
    assert!(seen.iter().all(|v| *v));
}

#[tokio::test]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_exact_eof() {
    use crate::{
        chunk::{layout::ChunkLayout, store::InMemoryBlockStore},
        fs::{CallerIdentity, FileSystem, FileSystemConfig, OpenFlags},
    };
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let verify = server.connect().await;
    let fs = FileSystem::from_components(
        ChunkLayout::default(),
        Arc::new(InMemoryBlockStore::new()),
        test_client(&server, false).await,
        FileSystemConfig::default().with_caller(CallerIdentity::root()),
    )
    .unwrap();
    for (initial, target) in [
        (10000, 1000u64),
        (10000, 4097),
        (10000, 5000),
        (10000, 9999),
        (5000, 500),
        (10000, 0),
        (4096, 5000),
    ] {
        let path = format!("/trunc-{initial}-{target}");
        let mut f = fs.create(&path).await.unwrap();
        let mut expected = vec![b'A'; initial];
        f.write(&expected).await.unwrap();
        f.flush().await.unwrap();
        assert_eq!(f.set_size_winfsp(target, false).await.unwrap(), target);
        assert_eq!(
            f.set_size_winfsp(target.next_multiple_of(4096), true)
                .await
                .unwrap(),
            target
        );
        f.close().await.unwrap();
        let mut reopened = fs.open(&path, OpenFlags::read_only()).await.unwrap();
        let actual = verify.stat(reopened.inode()).await.unwrap().unwrap().size;
        assert_eq!(actual, target);
        let mut out = vec![0xff; initial.max(target as usize) + 4096];
        let n = reopened.read_at(&mut out, 0).await.unwrap();
        expected.resize(target as usize, 0);
        assert_eq!(n, expected.len());
        assert_eq!(&out[..n], &expected);
        reopened.close().await.unwrap();
        eprintln!("initial={initial} target={target} Redis={actual} reopened={n}");
    }
}

#[tokio::test]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_case_aliases() {
    use crate::{
        chunk::{layout::ChunkLayout, store::InMemoryBlockStore},
        fs::{CallerIdentity, FileSystem, FileSystemConfig, OpenFlags},
    };
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let verify = server.connect().await;
    let blocks = Arc::new(InMemoryBlockStore::new());
    let build = |client| {
        FileSystem::from_components(
            ChunkLayout::default(),
            blocks.clone(),
            client,
            FileSystemConfig::default().with_caller(CallerIdentity::root()),
        )
        .unwrap()
    };
    let posix = build(test_client(&server, false).await);
    posix.mkdir("/Mixed").await.unwrap();
    let mut f = posix.create("/Mixed/Case.txt").await.unwrap();
    f.write(b"AAA").await.unwrap();
    let ino = f.inode();
    f.close().await.unwrap();
    assert!(!posix.exists("/mixed/CASE.TXT").await);
    let win = build(test_client(&server, true).await);
    let path = win.winfsp_path("/mixed/case.txt".into()).await.unwrap();
    assert_eq!(path, "/Mixed/Case.txt");
    assert!(
        matches!(win.create(&path).await,Err(err) if err.kind()==std::io::ErrorKind::AlreadyExists)
    );
    let mut f = win.open(&path, OpenFlags::read_write()).await.unwrap();
    assert_eq!(f.inode(), ino);
    f.write(b"BBB").await.unwrap();
    f.close().await.unwrap();
    let dir = verify
        .lookup(verify.root_ino(), "Mixed")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(verify.readdir(dir).await.unwrap().len(), 1);
    for name in ["Case.txt", "case.txt", "CASE.TXT"] {
        let path = win.winfsp_path(format!("/MIXED/{name}")).await.unwrap();
        let mut file = win.open(&path, OpenFlags::read_only()).await.unwrap();
        let mut buf = [0; 3];
        assert_eq!(file.read_at(&mut buf, 0).await.unwrap(), 3);
        assert_eq!(&buf, b"BBB");
        file.close().await.unwrap();
    }
    verify.create_file(dir, "case.txt".into()).await.unwrap();
    assert_eq!(
        win.winfsp_path("/Mixed/CASE.TXT".into())
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        win.winfsp_path("/Mixed/Case.txt".into()).await.unwrap(),
        "/Mixed/Case.txt"
    );
}

async fn pending(store: &RedisMetaStore) -> (usize, usize) {
    let mut conn = store.conn.clone();
    redis::pipe()
        .cmd("HLEN")
        .arg(DELETED_SET_KEY)
        .cmd("ZCARD")
        .arg(DELAYED_INDEX_KEY)
        .query_async(&mut conn)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_trash_gc_restart() {
    let db = tempfile::tempdir().unwrap();
    let bucket = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let block_path = |sid| bucket.path().join(format!("chunks-v2/{sid}/0"));
    let start = Utc::now();
    let week = Duration::days(7);
    let cfg = BlockGcConfig {
        batch_size: 401,
        ..Default::default()
    };
    let records = {
        let server = Server::start(db.path(), 1).await;
        let blocks = objects(bucket.path(), cache.path()).await;
        let mut clients = Vec::new();
        for _ in 0..CLIENTS {
            clients.push(server.connect().await);
        }
        let records = stream::iter(0..DELETED + LIVE)
            .map(|index| {
                let store = clients[index % CLIENTS].clone();
                let blocks = blocks.clone();
                async move {
                    let root = store.root_ino();
                    let name = format!("file-{index}");
                    let ino = store.create_file(root, name.clone()).await.unwrap();
                    let cid = chunk_id_for(ino, 0).unwrap();
                    let sid = store.next_id(SLICE_ID_KEY).await.unwrap() as u64;
                    let bytes = vec![(index % 251) as u8; 1024 + index];
                    let digest = Sha256::digest(&bytes);
                    let length = bytes.len() as u64;
                    blocks.write_fresh_range((sid, 0), 0, &bytes).await.unwrap();
                    store
                        .write(
                            ino,
                            cid,
                            SliceDesc {
                                slice_id: sid,
                                chunk_id: cid,
                                offset: 0,
                                length,
                            },
                            length,
                        )
                        .await
                        .unwrap();
                    if index <= DELETED {
                        store.unlink(root, &name).await.unwrap();
                    }
                    (ino, sid, digest)
                }
            })
            .buffered(CLIENTS)
            .collect::<Vec<_>>()
            .await;
        let store = &clients[0];
        let ctl = MetaClient::with_options(
            server.connect().await,
            Default::default(),
            Default::default(),
            MetaClientOptions {
                no_background_jobs: true,
                ..Default::default()
            },
        );
        let gc = BlockStoreGC::new(store.clone(), blocks);
        gc.run_gc_cycle_at(&cfg, start + week - Duration::seconds(1))
            .await
            .unwrap();
        assert_eq!(pending(store).await, (DELETED + 1, 0));
        let ControlResponse::Trash { entries } = ctl.list_trash_for_control().await else {
            panic!("list failed")
        };
        assert_eq!(entries.len(), DELETED + 1);
        let restore = records[DELETED].0.to_string();
        assert!(matches!(
            ctl.restore_trash_for_control(&restore).await,
            ControlResponse::TrashRestored { .. }
        ));
        assert_eq!(pending(store).await, (DELETED, 0));
        assert!(records.iter().all(|(_, sid, _)| block_path(*sid).is_file()));
        eprintln!(
            "before restart: {DELETED} deleted, {LIVE} live (one restored), {} blocks",
            records.len()
        );
        // Measure this fixture's Redis keys separately from the object payloads.
        // Do not use allocator-specific sizes as correctness assertions.
        let mut memory = redis::pipe();
        memory
            .cmd("MEMORY")
            .arg("USAGE")
            .arg(DELETED_SET_KEY)
            .arg("SAMPLES")
            .arg(0);
        for (ino, _, _) in &records[..DELETED] {
            let cid = chunk_id_for(*ino, 0).unwrap();
            for key in [
                store.node_key(*ino),
                store.xattr_key(*ino),
                store.chunk_key(cid),
                store.chunk_version_key(cid),
            ] {
                memory
                    .cmd("MEMORY")
                    .arg("USAGE")
                    .arg(key)
                    .arg("SAMPLES")
                    .arg(0);
            }
        }
        let sizes: Vec<Option<u64>> = memory.query_async(&mut store.conn.clone()).await.unwrap();
        let categories = std::array::from_fn::<_, 4, _>(|index| {
            sizes[1..]
                .iter()
                .skip(index)
                .step_by(4)
                .flatten()
                .sum::<u64>()
        });
        let total: u64 = sizes.iter().flatten().sum();
        eprintln!(
            "retained key bytes: index={:?}, [inode,xattr,chunk,version]={categories:?}, total={total}, per_file={:.1}",
            sizes[0],
            total as f64 / DELETED as f64
        );
        // Interrupt both sides of the handoff: a claimed job and a delayed
        // slice whose block has not yet been removed.
        for (i, (ino, _, _)) in records.iter().take(2).enumerate() {
            let raw = store
                .get_xattr(*ino, CONTROL_TRASH_XATTR_NAME)
                .await
                .unwrap()
                .unwrap();
            assert!(store.claim_trash(*ino, &raw).await.unwrap());
            if i == 1 {
                store.drain_claimed_trash(*ino, 64 << 20).await.unwrap();
            }
        }
        assert_eq!(pending(store).await, (DELETED - 1, 1));
        records
    };
    {
        let server = Server::start(db.path(), 2).await;
        let blocks = objects(bucket.path(), cache.path()).await;
        let a = server.connect().await;
        let b = server.connect().await;
        assert_eq!(pending(&a).await, (DELETED - 1, 1));
        let first = BlockStoreGC::new(a.clone(), blocks.clone());
        let second = BlockStoreGC::new(b, blocks);
        let expired = Utc::now() + week;
        for cycle in 1..=100 {
            let (one, two) = tokio::join!(
                first.run_gc_cycle_at(&cfg, expired),
                second.run_gc_cycle_at(&cfg, expired)
            );
            one.unwrap();
            two.unwrap();
            if pending(&a).await == (0, 0) {
                eprintln!("after {cycle} concurrent cycles: delslices=0, ds_idx=0");
                break;
            }
        }
        assert_eq!(pending(&a).await, (0, 0));
    }
    let server = Server::start(db.path(), 3).await;
    let store = server.connect().await;
    let fresh_cache = tempfile::tempdir().unwrap();
    let blocks = objects(bucket.path(), fresh_cache.path()).await;
    assert_eq!(pending(&store).await, (0, 0));
    let mut conn = store.conn.clone();
    let strays: Vec<String> = conn
        .keys(format!("{DELAYED_KEY_PREFIX}[0-9]*"))
        .await
        .unwrap();
    assert!(
        strays.is_empty(),
        "orphaned delayed metadata: {}",
        strays.len()
    );
    for (index, (ino, sid, digest)) in records.iter().enumerate() {
        let name = format!("file-{index}");
        let found = store.lookup(store.root_ino(), &name).await.unwrap();
        let slices = store
            .get_slices(chunk_id_for(*ino, 0).unwrap())
            .await
            .unwrap();
        if index < DELETED {
            assert!(
                found.is_none() && store.stat(*ino).await.unwrap().is_none() && slices.is_empty()
            );
            assert!(!block_path(*sid).exists());
        } else {
            assert_eq!(found, Some(*ino));
            assert_eq!(slices.len(), 1);
            assert_eq!(slices[0].slice_id, *sid);
            let mut bytes = vec![0; 1024 + index];
            blocks.read_range((*sid, 0), 0, &mut bytes).await.unwrap();
            assert_eq!(&Sha256::digest(&bytes), digest);
        }
    }
    eprintln!(
        "second restart: {DELETED} deleted mappings and blocks absent, {LIVE} live SHA-256 digests unchanged"
    );
}
