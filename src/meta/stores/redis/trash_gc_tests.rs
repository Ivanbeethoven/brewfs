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

#[tokio::test]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_sparse_resize_coalesced_tail() {
    use crate::chunk::store::coalesce::encode_id;
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let store = server.connect().await;
    let peer = server.connect().await;
    const SIZE: u64 = 64 * 1024 * 1024;
    for group in 1..=3 {
        let ino = store
            .create_file(store.root_ino(), format!("extended-{group}"))
            .await
            .unwrap();
        let key = store.node_key(ino);
        let mut conn = store.conn.clone();
        let read = |mut conn: redis::aio::ConnectionManager, key: String| async move {
            let raw: Vec<u8> = conn.get(key).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&raw).unwrap()
        };
        if group == 2 {
            let mut value = read(conn.clone(), key.clone()).await;
            value["attr"].as_object_mut().unwrap().remove("blocks");
            let _: () = conn.set(&key, value.to_string()).await.unwrap();
        }
        store.truncate(ino, SIZE, SIZE).await.unwrap();
        let attr = peer.stat_uncached(ino).await.unwrap().unwrap();
        assert_eq!((attr.size, attr.blocks), (SIZE, 0));
        if group == 3 {
            let mut value = read(conn.clone(), key.clone()).await;
            value["attr"]["blocks"] = serde_json::Value::Null;
            let _: () = conn.set(&key, value.to_string()).await.unwrap();
        }
        let chunk = chunk_id_for(ino, 0).unwrap();
        let id = encode_id(group, 0).unwrap();
        store
            .register_coalesced_group(group, &[(id, chunk, 4)])
            .await
            .unwrap();
        let slice = SliceDesc {
            slice_id: id,
            chunk_id: chunk,
            offset: SIZE - 4,
            length: 4,
        };
        store
            .write_with_coalesced_reservation(ino, chunk, slice, SIZE, true)
            .await
            .unwrap();
        assert_eq!(peer.get_slices(chunk).await.unwrap().len(), 1);
        let attr = peer.stat_uncached(ino).await.unwrap().unwrap();
        assert_eq!(attr.size, SIZE);
        if group != 3 {
            assert_eq!(attr.blocks, 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_posix_inheritance_and_subdir() {
    use super::acl::{ACCESS, DEFAULT};
    use crate::meta::{
        layer::MetaLayer,
        store::{FileType, SetAttrFlags, SetAttrRequest},
        windacl,
    };
    use crate::winfsp_security::{self as security, permission};
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let a = test_client(&server, false).await;
    let b = test_client(&server, false).await;
    let parent = a
        .create_node_with_umask(1, "project".into(), FileType::Dir, 0o2777, 0, 99, 123, 0)
        .await
        .unwrap()
        .ino;
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (1u16, 7u16, u32::MAX),
        (2, 4, 1005),
        (4, 0, u32::MAX),
        (16, 5, u32::MAX),
        (32, 0, u32::MAX),
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    assert!(
        a.update_posix_acl(parent, DEFAULT, Some(&acl), 1005, &[])
            .await
            .is_err()
    );
    a.update_posix_acl(parent, DEFAULT, Some(&acl), 99, &[123])
        .await
        .unwrap();
    let mut sd = security::read(&a, parent, permission::ALL, true)
        .await
        .unwrap();
    sd[57] = 3;
    a.set_xattr(
        parent,
        windacl::XATTR,
        &security::encode(4, &sd).unwrap(),
        0,
    )
    .await
    .unwrap();
    for bad in [
        "project",
        "/project/..",
        "/project//other",
        "/project/.",
        "/missing",
    ] {
        assert!(b.mount_subdir(bad).await.is_err());
        assert_eq!(b.root(), 1);
    }
    b.mount_subdir("/project").await.unwrap();
    assert_eq!(b.root(), parent);
    assert_eq!(b.get_xattr(1, DEFAULT).await.unwrap(), Some(acl.clone()));
    let dir = b
        .create_node_with_umask(1, "nested".into(), FileType::Dir, 0o777, 0o077, 99, 77, 0)
        .await
        .unwrap()
        .ino;
    assert_eq!(a.get_xattr(dir, DEFAULT).await.unwrap(), Some(acl.clone()));
    assert_eq!(
        a.stat_fresh(dir).await.unwrap().unwrap().mode & 0o7777,
        0o2750
    );
    assert_eq!(
        security::read(&a, dir, permission::ALL, true)
            .await
            .unwrap()[57],
        0x13
    );
    let file = b
        .create_node_with_umask(dir, "item".into(), FileType::File, 0o666, 0o077, 99, 77, 0)
        .await
        .unwrap()
        .ino;
    assert_eq!(b.get_paths(file).await.unwrap(), vec!["/nested/item"]);
    assert_eq!(
        a.get_paths(file).await.unwrap(),
        vec!["/project/nested/item"]
    );
    assert_eq!(
        security::read(&b, file, permission::ALL, false)
            .await
            .unwrap()[57],
        0x10
    );
    let p = a.inode_permissions(file).await.unwrap().unwrap();
    assert_eq!((p.attr.mode & 0o7777, p.attr.gid), (0o640, 123));
    assert!(
        super::acl::decode(&p.access_acl.unwrap())
            .unwrap()
            .allows_access(99, 123, 1005, &[], 4)
    );
    b.set_attr(
        file,
        &SetAttrRequest {
            mode: Some(0o600),
            ..Default::default()
        },
        SetAttrFlags::empty(),
    )
    .await
    .unwrap();
    let p = a.inode_permissions(file).await.unwrap().unwrap();
    assert!(
        !super::acl::decode(&p.access_acl.unwrap())
            .unwrap()
            .allows_access(99, 123, 1005, &[], 4)
    );
    assert!(
        a.update_posix_acl(file, DEFAULT, Some(&acl), 99, &[])
            .await
            .is_err()
    );
    a.update_posix_acl(file, ACCESS, None, 99, &[])
        .await
        .unwrap();
    assert!(b.get_xattr(file, ACCESS).await.unwrap().is_none());
    assert!(matches!(
        b.list_trash_for_control().await,
        ControlResponse::Error { .. }
    ));
    use crate::winfsp_data as data;
    let link = |name: &str| {
        let mut buf = vec![0u8; 20];
        buf[..4].copy_from_slice(&data::LINK_TAG.to_le_bytes());
        buf[16] = 1;
        let n = (name.encode_utf16().count() * 2) as u16;
        buf[4..6].copy_from_slice(&(n + 12).to_le_bytes());
        buf[10..12].copy_from_slice(&n.to_le_bytes());
        buf.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        buf
    };
    for bad in [
        "",
        "..\\other",
        "X:\\file",
        "\\share",
        "name:stream",
        ".. \\other",
    ] {
        assert!(data::validate_link(&link(bad)).is_err());
    }
    let buf = link("nested\\item");
    assert!(data::set_link(&a, parent, Some(&buf)).await.is_err());
    data::set_link(&a, file, Some(&link("peer"))).await.unwrap();
    data::set_attributes(&b, file, 2).await.unwrap();
    assert_eq!(
        data::attributes(&a, &[file]).await.unwrap(),
        [data::REPARSE | 2]
    );
    assert_eq!(data::link(&b, file).await.unwrap(), Some(link("peer")));
    data::set_link(&b, file, None).await.unwrap();
    assert_eq!(data::attributes(&a, &[file]).await.unwrap(), [2]);
    let alias = a.mkdir(parent, "alias".into()).await.unwrap();
    data::set_link(&a, alias, Some(&link("nested")))
        .await
        .unwrap();
    let view = test_client(&server, false).await;
    assert!(view.mount_subdir("/project/alias").await.is_err());
    assert_eq!(view.root(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_dacl_and_rename() {
    use crate::{
        chunk::{layout::ChunkLayout, store::InMemoryBlockStore},
        fs::{CallerIdentity, FileSystem, FileSystemConfig},
        winfsp_security::{self as acl, permission},
    };
    use std::io::ErrorKind;
    let db = tempfile::tempdir().unwrap();
    let blocks = Arc::new(InMemoryBlockStore::new());
    let mount = |client, caller| {
        FileSystem::from_components(
            ChunkLayout::default(),
            blocks.clone(),
            client,
            FileSystemConfig::default()
                .with_permissions(true)
                .with_caller(caller),
        )
        .unwrap()
    };
    let (ino, dir, expected) = {
        let server = Server::start(db.path(), 1).await;
        let a = test_client(&server, false).await;
        let b = test_client(&server, false).await;
        let fs = mount(a.clone(), CallerIdentity::root());
        let peer = mount(b.clone(), CallerIdentity::root());
        let other = mount(
            test_client(&server, false).await,
            CallerIdentity::new(1050, 1050, vec![1050]),
        );
        fs.mkdir("/folder").await.unwrap();
        let dir = fs.stat("/folder").await.unwrap().inode();
        let ino = fs.create_file("/base").await.unwrap();
        let mut expected = acl::read(&a, ino, permission::ALL, false).await.unwrap();
        expected[60] &= !2; // remove FILE_WRITE_DATA
        let record = acl::encode(4, &expected).unwrap();
        assert_eq!(
            fs.set_winfsp_dacl(ino, permission::READ, &record)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            other
                .set_winfsp_dacl(ino, permission::ALL, &record)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        fs.set_winfsp_dacl(ino, permission::ALL, &record)
            .await
            .unwrap();
        fs.set_winfsp_dacl(dir, permission::ALL, &record)
            .await
            .unwrap();
        assert_eq!(
            acl::read(&b, ino, permission::ALL, false).await.unwrap(),
            expected
        );
        fs.rename_with_policy("/base", "/folder/new", true)
            .await
            .unwrap();
        assert_eq!(peer.stat("/folder/new").await.unwrap().inode(), ino);
        fs.unlink("/folder/new").await.unwrap();
        assert!(matches!(
            a.restore_trash_for_control(&ino.to_string()).await,
            ControlResponse::TrashRestored { .. }
        ));
        assert_eq!(
            acl::read(&b, ino, permission::ALL, false).await.unwrap(),
            expected
        );
        let fresh = fs.create_file("/base").await.unwrap();
        let mut open = fs.create("/open").await.unwrap();
        let open_ino = open.inode();
        open.write_winfsp(b"before", 0, false, false).await.unwrap();
        open.flush().await.unwrap();
        peer.rename_with_policy("/open", "/folder/open", false)
            .await
            .unwrap();
        let reused = peer.create_file("/open").await.unwrap();
        open.write_winfsp(b"after", 6, false, false).await.unwrap();
        open.flush().await.unwrap();
        assert_eq!(fs.winfsp_handle_stat(open_ino).await.unwrap().size(), 11);
        assert_eq!(fs.winfsp_handle_stat(reused).await.unwrap().size(), 0);
        open.close().await.unwrap();
        assert_ne!(
            acl::read(&b, fresh, permission::ALL, false).await.unwrap(),
            expected
        );
        assert_eq!(
            fs.rename_with_policy("/base", "/folder/new", true)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs.stat("/base").await.unwrap().inode(), fresh);
        for n in 0..16 {
            let left = format!("/left-{n}");
            let right = format!("/right-{n}");
            let dest = format!("/folder/winner-{n}");
            let one = fs.create_file(&left).await.unwrap();
            let two = peer.create_file(&right).await.unwrap();
            let (a, b) = tokio::join!(
                fs.rename_with_policy(&left, &dest, true),
                peer.rename_with_policy(&right, &dest, true)
            );
            let (winner, loser, path, err) = match (a, b) {
                (Ok(()), Err(e)) => (one, two, &right, e),
                (Err(e), Ok(())) => (two, one, &left, e),
                pair => panic!("expected exactly one winner, got {pair:?}"),
            };
            assert_eq!(err.kind(), ErrorKind::AlreadyExists);
            let store = server.connect().await;
            assert_eq!(
                store.lookup(dir, &format!("winner-{n}")).await.unwrap(),
                Some(winner)
            );
            assert_eq!(
                store.lookup(store.root_ino(), &path[1..]).await.unwrap(),
                Some(loser)
            );
        }
        (ino, dir, expected)
    };
    let server = Server::start(db.path(), 2).await;
    let c = test_client(&server, false).await;
    for (id, directory) in [(ino, false), (dir, true)] {
        assert_eq!(
            acl::read(&c, id, permission::ALL, directory).await.unwrap(),
            expected
        );
    }
    assert_eq!(c.store().lookup(dir, "new").await.unwrap(), Some(ino));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_attributes_streams_and_sparse_data() {
    use crate::{
        chunk::{layout::ChunkLayout, store::InMemoryBlockStore},
        fs::{CallerIdentity, FileSystem, FileSystemConfig, OpenFlags},
        winfsp_data::{self as data, Stream},
    };
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let a = test_client(&server, false).await;
    let b = test_client(&server, false).await;
    let store = server.connect().await;
    assert!(store.supports_xattr_cas());
    let root = store.root_ino();
    let blocks = Arc::new(InMemoryBlockStore::new());
    let mount = |client| {
        FileSystem::from_components(
            ChunkLayout::default(),
            blocks.clone(),
            client,
            FileSystemConfig::default().with_caller(CallerIdentity::root()),
        )
        .unwrap()
    };
    let fs = mount(a.clone());
    let mut file = fs.create("/base").await.unwrap();
    let ino = file.inode();
    const END: usize = 1024 * 1024 + 7;
    file.write_winfsp(b"main", 0, false, false).await.unwrap();
    file.write_winfsp(b"X", END as u64, false, false)
        .await
        .unwrap();
    file.close().await.unwrap();
    let dir = store.mkdir(root, "folder".into()).await.unwrap();
    data::set_attributes(&a, ino, 0x26).await.unwrap();
    data::set_attributes(&a, dir, 0x12).await.unwrap();
    assert_eq!(
        data::attributes(&b, &[dir, ino, root]).await.unwrap(),
        [2, 6, 0]
    );
    assert_eq!(
        data::attributes(&b, &vec![ino; 513]).await.unwrap(),
        vec![6; 513]
    );
    let (s, _) = Stream::open(&a, ino, "Zone.Identifier", true)
        .await
        .unwrap();
    assert!(
        Stream::open(&b, ino, "ZONE.IDENTIFIER", true)
            .await
            .is_err()
    );
    s.write(&a, b"abc", 2, false, false).await.unwrap();
    let (t, len) = Stream::open(&b, ino, "zone.identifier", false)
        .await
        .unwrap();
    assert_eq!(len, 5);
    assert_eq!(t.bytes(&b).await.unwrap(), b"\0\0abc");
    assert_eq!(t.write(&b, b"xx", 4, false, true).await.unwrap(), (1, 5));
    assert_eq!(s.resize(&a, 4096, true).await.unwrap(), 5);
    assert_eq!(s.resize(&a, 0, false).await.unwrap(), 0);
    assert!(s.write(&a, b"X", 65536, false, false).await.is_err());
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..CLIENTS {
        let client = if n % 2 == 0 { a.clone() } else { b.clone() };
        tasks.spawn(async move {
            s.write(&client, &[n as u8], u64::MAX, true, false)
                .await
                .unwrap();
        });
    }
    while let Some(job) = tasks.join_next().await {
        job.unwrap();
    }
    let mut bytes = t.bytes(&b).await.unwrap();
    bytes.sort();
    assert_eq!(bytes, (0..CLIENTS as u8).collect::<Vec<_>>());
    fs.rename("/base", "/moved").await.unwrap();
    fs.unlink("/moved").await.unwrap();
    assert!(s.delete(&b).await.is_err());
    assert!(matches!(
        a.restore_trash_for_control(&ino.to_string()).await,
        ControlResponse::TrashRestored { .. }
    ));
    assert_eq!(
        data::list(&b, ino).await.unwrap(),
        vec![("Zone.Identifier".to_owned(), 10)]
    );
    assert_eq!(data::attributes(&b, &[ino]).await.unwrap(), [6]);
    data::set_attributes(&a, ino, 0).await.unwrap();
    assert_eq!(data::attributes(&b, &[ino]).await.unwrap(), [0]);
    s.delete(&a).await.unwrap();
    let (new, _) = Stream::open(&a, ino, "Zone.Identifier", true)
        .await
        .unwrap();
    assert!(t.delete(&b).await.is_err());
    new.delete(&a).await.unwrap();
    assert!(data::list(&b, ino).await.unwrap().is_empty());
    let (big, _) = Stream::open(&a, ino, "big", true).await.unwrap();
    let bytes = vec![b'B'; 65536];
    big.write(&a, &bytes, 0, false, false).await.unwrap();
    let error = big.write(&a, b"X", 65536, false, false).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
    let (reopened, len) = Stream::open(&b, ino, "BIG", false).await.unwrap();
    assert_eq!(len, 65536);
    assert_eq!(reopened.bytes(&b).await.unwrap(), bytes);
    reopened.delete(&b).await.unwrap();
    let peer = mount(test_client(&server, false).await);
    let mut reread = peer.open("/moved", OpenFlags::read_only()).await.unwrap();
    let mut result = vec![255; END + 2];
    assert_eq!(reread.read_at(&mut result, 0).await.unwrap(), END + 1);
    assert_eq!(&result[..4], b"main");
    assert!(result[4..END].iter().all(|&b| b == 0));
    assert_eq!(result[END], b'X');
    reread.close().await.unwrap();
}

#[tokio::test]
#[ignore = "uses a private Redis socket"]
async fn redis_report_winfsp_stale_save() {
    use crate::{
        chunk::{layout::ChunkLayout, store::InMemoryBlockStore},
        fs::{CallerIdentity, FileSystem, FileSystemConfig, OpenFlags},
        winfsp_versions::{Document, Versions},
    };
    use std::time::Instant;

    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let objects = Arc::new(InMemoryBlockStore::new());
    let mount = |client| {
        FileSystem::from_components(
            ChunkLayout::default(),
            objects.clone(),
            client,
            FileSystemConfig::default().with_caller(CallerIdentity::root()),
        )
        .unwrap()
    };
    let owner = mount(test_client(&server, false).await);
    let peer = mount(test_client(&server, false).await);
    let path = "/budget.txt";
    let mut first = owner.create(path).await.unwrap();
    let ino = first.inode();
    first.write_winfsp(b"orig", 0, false, false).await.unwrap();
    first.flush().await.unwrap();
    first.close().await.unwrap();

    let versions = Versions::default();
    let doc = Document::new(17, path, false);
    let store = owner.meta_layer().store();
    let mut read = owner.open(path, OpenFlags::read_only()).await.unwrap();
    let mut data = [0; 4];
    read.read_at(&mut data, 0).await.unwrap();
    assert_eq!(&data, b"orig");
    versions.read(doc.clone(), Instant::now(), read.info().attr());
    read.close().await.unwrap();
    assert!(versions.matches(store.as_ref(), &doc, ino).await.unwrap());

    let mut other = peer.open(path, OpenFlags::write_only()).await.unwrap();
    other.write_winfsp(b"peer", 0, false, false).await.unwrap();
    assert!(other.flush_winfsp_cleanup().await.is_none());
    other.close().await.unwrap();
    for _ in 0..2 {
        assert!(!versions.matches(store.as_ref(), &doc, ino).await.unwrap());
    }
    let mut fresh = owner.open(path, OpenFlags::read_only()).await.unwrap();
    fresh.read_at(&mut data, 0).await.unwrap();
    assert_eq!(&data, b"peer");
    versions.read(doc.clone(), Instant::now(), fresh.info().attr());
    fresh.close().await.unwrap();
    assert!(versions.matches(store.as_ref(), &doc, ino).await.unwrap());
    let mut local = owner.open(path, OpenFlags::write_only()).await.unwrap();
    local.write_winfsp(b"mine", 0, false, false).await.unwrap();
    local.flush().await.unwrap();
    versions.saved(store.as_ref(), &doc, ino).await;
    local.close().await.unwrap();
    assert!(versions.matches(store.as_ref(), &doc, ino).await.unwrap());

    let mut temp = peer.create("/tmp").await.unwrap();
    let replacement = temp.inode();
    temp.close().await.unwrap();
    peer.rename_with_policy("/tmp", path, false).await.unwrap();
    assert!(
        !versions
            .matches(store.as_ref(), &doc, replacement)
            .await
            .unwrap()
    );
    versions.saved(store.as_ref(), &doc, replacement).await;
    assert!(
        versions
            .matches(store.as_ref(), &doc, replacement)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn redis_report_winfsp_peer_truncate_regrow() {
    use crate::{
        chunk::{layout::ChunkLayout, store::InMemoryBlockStore},
        fs::{CallerIdentity, FileSystem, FileSystemConfig, OpenFlags},
    };
    // Exercise the real adapter when Redis is installed, with no TCP listener.
    let exe = std::env::var_os("BREWFS_TEST_REDIS_BIN").unwrap_or_else(|| "redis-server".into());
    if Command::new(exe)
        .arg("--version")
        .output()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!("redis-server unavailable, skipping private Redis regression");
        return;
    }
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let objects = Arc::new(InMemoryBlockStore::new());
    let mount = |client| {
        FileSystem::from_components(
            ChunkLayout::default(),
            objects.clone(),
            client,
            FileSystemConfig::default().with_caller(CallerIdentity::root()),
        )
        .unwrap()
    };
    let owner = mount(test_client(&server, false).await);
    let observer = mount(test_client(&server, false).await);
    for i in 0..10 {
        let name = format!("/visible-{i}");
        let mut writer = owner.create(&name).await.unwrap();
        // Prime both the path and open caches before the first commit.
        let mut empty = observer.open(&name, OpenFlags::read_only()).await.unwrap();
        assert_eq!(empty.info().size(), 0);
        empty.close().await.unwrap();
        writer.write_winfsp(b"peer", 0, false, false).await.unwrap();
        assert!(writer.flush_winfsp_cleanup().await.is_none());
        writer.close().await.unwrap();
        let mut reader = observer.open(&name, OpenFlags::read_only()).await.unwrap();
        let mut actual = [0; 5];
        assert_eq!(reader.info().size(), 4);
        assert_eq!(reader.read_at(&mut actual, 0).await.unwrap(), 4);
        assert_eq!(&actual[..4], b"peer");
        reader.close().await.unwrap();
    }
    const CUT: usize = 4096;
    const END: usize = 17080;
    // WinFsp can defer Close after Cleanup. A previous reader must not pin
    // a larger EOF when the next open follows a peer's truncate and flush.
    let name = "/reopen-after-shrink";
    let mut writer = owner.create(name).await.unwrap();
    writer
        .write_winfsp(&vec![0x52; END], 0, false, false)
        .await
        .unwrap();
    writer.flush().await.unwrap();
    let mut held = observer.open(name, OpenFlags::read_only()).await.unwrap();
    let mut initial = vec![0; END];
    assert_eq!(held.read_at(&mut initial, 0).await.unwrap(), END);
    assert!(initial.iter().all(|&b| b == 0x52));
    for (n, length) in [CUT + 900, CUT + 42, END + 3, CUT + 11]
        .into_iter()
        .enumerate()
    {
        writer.set_size_winfsp(CUT as u64, false).await.unwrap();
        let mark = 0x60 + n as u8;
        writer
            .write_winfsp(&[mark], length as u64 - 1, false, false)
            .await
            .unwrap();
        writer.flush().await.unwrap();
        for _ in 0..3 {
            let mut next = observer.open(name, OpenFlags::read_only()).await.unwrap();
            assert_eq!(next.info().size(), length as u64);
            assert_eq!(
                observer
                    .winfsp_handle_stat(next.inode())
                    .await
                    .unwrap()
                    .size(),
                length as u64
            );
            let mut actual = vec![0xff; END + 10];
            assert_eq!(next.read_at(&mut actual, 0).await.unwrap(), length);
            assert!(actual[..CUT].iter().all(|&b| b == 0x52));
            assert!(actual[CUT..length - 1].iter().all(|&b| b == 0));
            assert_eq!(actual[length - 1], mark);
            next.close().await.unwrap();
        }
    }
    held.close().await.unwrap();
    writer.close().await.unwrap();

    for offset in [14884usize, 0] {
        let name = format!("/peer-truncate-{offset}");
        let first = mount(test_client(&server, false).await);
        let mut held = first.create(&name).await.unwrap();
        let peer = mount(test_client(&server, false).await);
        let mut writer = peer.open(&name, OpenFlags::read_write()).await.unwrap();
        let data = vec![0x48; END - offset];
        let (n, _) = writer
            .write_winfsp(&data, offset as u64, false, false)
            .await
            .unwrap();
        assert_eq!(n, data.len());
        writer.flush().await.unwrap();
        writer.close().await.unwrap();

        // The first client may still have the initial zero length cached.
        held.set_size_winfsp(CUT as u64, false).await.unwrap();
        held.set_size_winfsp(END as u64, false).await.unwrap();
        held.close().await.unwrap();

        let fresh = mount(test_client(&server, false).await);
        let mut reader = fresh.open(&name, OpenFlags::read_only()).await.unwrap();
        let mut actual = vec![0xff; END + 1];
        assert_eq!(reader.read_at(&mut actual, 0).await.unwrap(), END);
        let prefix = if offset == 0 { 0x48 } else { 0 };
        assert!(actual[..CUT].iter().all(|&b| b == prefix));
        assert!(actual[CUT..END].iter().all(|&b| b == 0), "offset={offset}");
        reader.close().await.unwrap();
    }
}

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

#[tokio::test]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_ha_lock_survives_missing_heartbeats() {
    use crate::meta::{file_lock::FileLockType, store::MetaError};
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let holder = server.connect().await;
    let peer = server.connect().await;
    let mut conn = holder.conn.clone();
    let sid = uuid::Uuid::now_v7();
    let other = uuid::Uuid::now_v7();
    for (store, id, epoch) in [(&holder, sid, 1), (&peer, other, 2)] {
        store.set_sid(id);
        store.set_epoch(epoch);
        let _: () = conn
            .zadd(super::ALL_SESSIONS_KEY, id.to_string(), i64::MAX)
            .await
            .unwrap();
    }
    let _: () = conn.set("__brewfs:ha:commit", "test-volume").await.unwrap();
    holder
        .set_flock(84, 1, false, FileLockType::Write)
        .await
        .unwrap();
    let _: () = conn
        .zadd(super::ALL_SESSIONS_KEY, sid.to_string(), 0)
        .await
        .unwrap();
    peer.cleanup_sessions().await.unwrap();
    assert!(matches!(
        peer.set_flock(84, 1, false, FileLockType::Write).await,
        Err(MetaError::LockConflict { .. })
    ));
    holder
        .set_flock(84, 1, false, FileLockType::Write)
        .await
        .expect("the existing owner must retain its session through a long promotion");
    holder
        .set_flock(84, 1, false, FileLockType::UnLock)
        .await
        .unwrap();
    peer.cleanup_sessions().await.unwrap();
    peer.set_flock(84, 1, false, FileLockType::Write)
        .await
        .unwrap();
    let score: Option<f64> = conn
        .zscore(super::ALL_SESSIONS_KEY, sid.to_string())
        .await
        .unwrap();
    assert!(score.is_none());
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
    make_client(server, ignore_case, true).await
}

async fn make_client(
    server: &Server,
    ignore_case: bool,
    shared: bool,
) -> Arc<MetaClient<RedisMetaStore>> {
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
            revalidate_shared_metadata: shared,
            ..Default::default()
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_cleanup_stalled_upload() {
    use crate::{
        chunk::{
            layout::ChunkLayout,
            store::{BlockKey, InMemoryBlockStore},
        },
        fs::{CallerIdentity, FileSystem, FileSystemConfig, OpenFlags},
        vfs::{
            cache::config::{CacheConfig, WriteBackMode},
            fs::VFS,
        },
    };
    use tokio::{
        sync::Semaphore,
        time::{Duration, timeout},
    };

    struct Paused {
        blocks: InMemoryBlockStore,
        gate: Semaphore,
    }
    #[async_trait::async_trait]
    impl BlockStore for Paused {
        async fn write_fresh_range(
            &self,
            key: BlockKey,
            offset: u64,
            data: &[u8],
        ) -> anyhow::Result<u64> {
            let _ready = self.gate.acquire().await?;
            self.blocks.write_fresh_range(key, offset, data).await
        }
        async fn read_range(
            &self,
            key: BlockKey,
            offset: u64,
            out: &mut [u8],
        ) -> anyhow::Result<()> {
            self.blocks.read_range(key, offset, out).await
        }
        async fn delete_range(&self, key: BlockKey, n: u64) -> anyhow::Result<()> {
            self.blocks.delete_range(key, n).await
        }
    }
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let cache = tempfile::tempdir().unwrap();
    for mib in [1, 4] {
        let store = Arc::new(Paused {
            blocks: InMemoryBlockStore::new(),
            gate: Semaphore::new(0),
        });
        let mount = |client, role: &str| {
            let vfs = VFS::with_meta_layer_with_cache_config(
                ChunkLayout::default(),
                store.clone(),
                client,
                Default::default(),
                CacheConfig {
                    cache_root: cache.path().join(format!("{role}-{mib}")),
                    writeback_mode: WriteBackMode::UploadBeforeCommit,
                    ..Default::default()
                },
            )
            .unwrap();
            FileSystem::from_vfs(
                vfs,
                FileSystemConfig::default().with_caller(CallerIdentity::root()),
            )
        };
        let owner = mount(test_client(&server, false).await, "owner");
        let path = format!("/paused-{mib}");
        let mut file = owner.create(&path).await.unwrap();
        let data = (0..mib * 1024 * 1024)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        assert_eq!(
            file.write_winfsp(&data, 0, false, false).await.unwrap().0,
            data.len()
        );
        let pending = timeout(Duration::from_secs(1), file.flush_winfsp_cleanup())
            .await
            .expect("cleanup waited on the remote store")
            .expect("publication must still be active");
        let mut local = owner.open(&path, OpenFlags::read_only()).await.unwrap();
        let mut bytes = vec![0; data.len()];
        assert_eq!(
            timeout(Duration::from_secs(2), local.read_at(&mut bytes, 0))
                .await
                .unwrap()
                .unwrap(),
            data.len()
        );
        assert!(bytes == data);
        local.close().await.unwrap();
        assert!(!pending.is_finished());
        store.gate.add_permits(1);
        timeout(Duration::from_secs(10), pending)
            .await
            .unwrap()
            .unwrap();
        file.close().await.unwrap();
        let peer = mount(test_client(&server, false).await, "peer");
        assert!(peer.read_at(&path, 0, data.len()).await.unwrap() == data);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_failed_upload_4mib() {
    use crate::{
        chunk::{layout::ChunkLayout, store::BlockKey},
        fs::{CallerIdentity, FileSystem, FileSystemConfig},
        vfs::{
            cache::config::{CacheConfig, WriteBackMode},
            fs::VFS,
        },
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Default)]
    struct Offline(AtomicUsize);
    #[async_trait::async_trait]
    impl BlockStore for Offline {
        async fn write_fresh_range(&self, _: BlockKey, _: u64, _: &[u8]) -> anyhow::Result<u64> {
            self.0.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("isolated test store offline")
        }
        async fn read_range(&self, _: BlockKey, _: u64, _: &mut [u8]) -> anyhow::Result<()> {
            anyhow::bail!("no committed blocks")
        }
        async fn delete_range(&self, _: BlockKey, _: u64) -> anyhow::Result<()> {
            Ok(())
        }
    }
    let db = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let store = Arc::new(Offline::default());
    let vfs = VFS::with_meta_layer_with_cache_config(
        ChunkLayout::default(),
        store.clone(),
        test_client(&server, false).await,
        Default::default(),
        CacheConfig {
            cache_root: cache.path().into(),
            writeback_mode: WriteBackMode::UploadBeforeCommit,
            ..Default::default()
        },
    )
    .unwrap();
    let fs = FileSystem::from_vfs(
        vfs,
        FileSystemConfig::default().with_caller(CallerIdentity::root()),
    );
    let mut file = fs.create("/offline.bin").await.unwrap();
    let data = (0..4 * 1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    assert_eq!(
        file.write_winfsp(&data, 0, false, false).await.unwrap().0,
        data.len()
    );
    let error = tokio::time::timeout(std::time::Duration::from_secs(30), file.flush())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        error.to_string().contains("isolated test store offline"),
        "{error}"
    );
    assert!(store.0.load(Ordering::Relaxed) >= 5);
    let verify = server.connect().await;
    assert_eq!(verify.stat(file.inode()).await.unwrap().unwrap().size, 0);
    let mut files = std::fs::read_dir(cache.path().join("failed-uploads")).unwrap();
    let path = files.next().unwrap().unwrap().path();
    assert!(files.next().is_none());
    assert_eq!(path.extension().unwrap(), "ubc");
    let bytes = std::fs::read(&path).unwrap();
    let mut parts = bytes.splitn(2, |b| *b == b'\n');
    let header: serde_json::Value = serde_json::from_slice(parts.next().unwrap()).unwrap();
    assert_eq!(header["inode"], file.inode());
    assert_eq!(header["offset"], 0);
    assert_eq!(header["length"], data.len());
    assert_eq!(header["version"], 2);
    assert!(uuid::Uuid::parse_str(header["writer_session"].as_str().unwrap()).is_ok());
    assert_eq!(header["payload_sha256"], hex::encode(Sha256::digest(&data)));
    assert!(crate::winfsp_recovery::has_copies(path.parent().unwrap()).unwrap());
    assert_eq!(Sha256::digest(parts.next().unwrap()), Sha256::digest(&data));
    let out = cache.path().join("salvaged.bin");
    crate::winfsp_recovery::recover_verified(
        std::slice::from_ref(&path),
        &out,
        None,
        Some(&hex::encode(Sha256::digest(&data))),
    )
    .unwrap();
    assert_eq!(
        Sha256::digest(std::fs::read(out).unwrap()),
        Sha256::digest(&data)
    );
    assert!(file.close().await.is_err());
    assert!(path.exists());
    let root = path.parent().unwrap();
    assert_eq!(crate::winfsp_recovery::salvage_ranges(root).unwrap(), 1);
    let copy = root.join(format!(
        "recovered-{}-{}.ranges",
        file.inode(),
        header["writer_session"].as_str().unwrap()
    ));
    assert_eq!(
        Sha256::digest(std::fs::read(copy).unwrap()),
        Sha256::digest(&data)
    );
    assert_eq!(crate::winfsp_recovery::salvage_ranges(root).unwrap(), 0);
    assert!(path.exists());
    assert_eq!(verify.stat(file.inode()).await.unwrap().unwrap().size, 0);
}

#[tokio::test]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_shared_namespace() {
    use crate::meta::layer::MetaLayer;
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let writer = server.connect().await;
    let root = writer.root_ino();
    let mut peers = Vec::new();
    for i in 1..CLIENTS {
        let client = test_client(&server, i % 2 == 0).await;
        assert!(client.readdir(root).await.unwrap().is_empty());
        peers.push(client);
    }
    let original = writer.create_file(root, "first".into()).await.unwrap();
    for peer in &peers {
        assert_eq!(peer.lookup(root, "first").await.unwrap(), Some(original));
    }
    // Replace the writer connection while every reader has a complete snapshot.
    drop(writer);
    let writer = server.connect().await;
    writer
        .rename(root, "first", root, "second".into())
        .await
        .unwrap();
    for peer in &peers {
        assert_eq!(
            peer.lookup_path_with_attr("/second")
                .await
                .unwrap()
                .unwrap()
                .0,
            original
        );
    }
    writer.unlink(root, "second").await.unwrap();
    let replacement = writer.create_file(root, "first".into()).await.unwrap();
    assert_ne!(original, replacement);
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    for peer in &peers {
        assert_eq!(peer.lookup(root, "second").await.unwrap(), None);
        assert_eq!(peer.lookup(root, "first").await.unwrap(), Some(replacement));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_winfsp_parallel_writes_reopen() {
    use crate::{
        chunk::{layout::ChunkLayout, store::InMemoryBlockStore},
        fs::{CallerIdentity, FileSystem, FileSystemConfig, OpenFlags},
    };
    const BLOCK: usize = 8192;
    const COUNT: usize = 40;
    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let objects = Arc::new(InMemoryBlockStore::new());
    let mount = |client| {
        FileSystem::from_components(
            ChunkLayout::default(),
            objects.clone(),
            client,
            FileSystemConfig::default().with_caller(CallerIdentity::root()),
        )
        .unwrap()
    };
    let fs = mount(test_client(&server, false).await);
    let mut peers = Vec::new();
    for _ in 0..CLIENTS {
        peers.push(mount(test_client(&server, false).await));
    }
    for round in 0..6 {
        let name = format!("/concurrent-{round}");
        fs.create(&name).await.unwrap().close().await.unwrap();
        let start = Arc::new(tokio::sync::Barrier::new(CLIENTS));
        let mut jobs = tokio::task::JoinSet::new();
        for (i, peer) in peers.iter().enumerate() {
            // Alternate a shared writer with ten fully separate mounts.
            let client = if round % 2 == 0 { &fs } else { peer };
            let mut file = client.open(&name, OpenFlags::read_write()).await.unwrap();
            let start = start.clone();
            jobs.spawn(async move {
                start.wait().await;
                for block in (i..COUNT).step_by(CLIENTS).rev() {
                    let data = vec![1 + block as u8; BLOCK];
                    let (n, _) = file
                        .write_winfsp(&data, (block * BLOCK) as u64, false, false)
                        .await
                        .unwrap();
                    assert_eq!(n, BLOCK);
                    tokio::task::yield_now().await;
                }
                file.flush().await.unwrap();
                file.close().await.unwrap();
            });
        }
        while let Some(job) = jobs.join_next().await {
            job.unwrap();
        }
        // A second VFS must read committed objects, never the writer's dirty pages.
        let peer = mount(test_client(&server, true).await);
        let mut file = peer.open(&name, OpenFlags::read_only()).await.unwrap();
        let mut actual = vec![0; BLOCK * COUNT + 1];
        assert_eq!(file.read_at(&mut actual, 0).await.unwrap(), BLOCK * COUNT);
        for (i, block) in actual[..BLOCK * COUNT].chunks(BLOCK).enumerate() {
            assert!(
                block.iter().all(|&b| b == i as u8 + 1),
                "round={round} block={i}"
            );
        }
        file.close().await.unwrap();
    }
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
        let client = make_client(&server, false, false).await;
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

#[tokio::test]
#[ignore = "requires a local Redis 7+ binary, only uses private temporary sockets"]
async fn redis_report_gc_scans_past_protected_pages() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let db = tempfile::tempdir().unwrap();
    let server = Server::start(db.path(), 1).await;
    let store = server.connect().await;
    let mut conn = store.conn.clone();
    let now = Utc::now();
    let mut record = crate::meta::trash::ControlTrashMetadata {
        original_path: "/protected".into(),
        deleted_at: (now - Duration::days(8)).to_rfc3339(),
        gc_version: 0,
    };
    let protected = serde_json::to_vec(&record).unwrap();
    let mut pipe = redis::pipe();
    for ino in 10000..19092 {
        pipe.cmd("HSET")
            .arg(DELETED_SET_KEY)
            .arg(ino)
            .arg("1")
            .ignore()
            .cmd("HSET")
            .arg(store.xattr_key(ino))
            .arg(CONTROL_TRASH_XATTR_NAME)
            .arg(&protected)
            .ignore();
    }
    let _: () = pipe.query_async(&mut conn).await.unwrap();
    let cfg = BlockGcConfig::default();
    // Choose the last populated HSCAN page of this stable index. The
    // record update below does not change the deleted-file hash itself.
    let mut cursor = 0;
    let mut pages = 0usize;
    let mut last = None;
    loop {
        let (next, page) = store.trash_gc_page(cursor, cfg.batch_size).await.unwrap();
        pages += 1;
        if let Some((ino, _)) = page.last() {
            last = Some((*ino, pages));
        }
        if next == 0 {
            break;
        }
        cursor = next;
    }
    let (target, last_page) = last.unwrap();
    assert!(last_page > 4);
    record.gc_version = 1;
    let _: usize = conn
        .hset(
            store.xattr_key(target),
            CONTROL_TRASH_XATTR_NAME,
            serde_json::to_vec(&record).unwrap(),
        )
        .await
        .unwrap();
    let visits = Arc::new(AtomicUsize::new(0));
    let observed = visits.clone();
    let blocks = Arc::new(crate::chunk::store::InMemoryBlockStore::new());
    let gc = BlockStoreGC::new(store.clone(), blocks)
        .with_trash_policy(64 << 20, Some(604_800), false)
        .with_trash_guard(Arc::new(move |ino| {
            assert_eq!(ino, target, "legacy entry reached the claim guard");
            observed.fetch_add(1, Ordering::Relaxed);
            false
        }));
    let started = std::time::Instant::now();
    let cycles = last_page.div_ceil(4);
    for _ in 0..cycles {
        assert_eq!(visits.load(Ordering::Relaxed), 0);
        gc.run_gc_cycle_at(&cfg, now).await.unwrap();
    }
    assert_eq!(visits.load(Ordering::Relaxed), 1);
    eprintln!(
        "9091 protected entries: reached busy candidate on page {last_page}/{pages} in {cycles} cycles ({:?} of work)",
        started.elapsed()
    );
    assert_eq!(pending(&store).await, (9092, 0));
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
    let retention = Some(week.num_seconds() as u64);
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
        BlockStoreGC::new(store.clone(), blocks.clone())
            .run_gc_cycle_at(&cfg, start + Duration::days(3650))
            .await
            .unwrap();
        assert_eq!(pending(store).await, (DELETED + 1, 0));
        let gc =
            BlockStoreGC::new(store.clone(), blocks).with_trash_policy(64 << 20, retention, false);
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
        let first = BlockStoreGC::new(a.clone(), blocks.clone()).with_trash_policy(
            64 << 20,
            retention,
            false,
        );
        let second = BlockStoreGC::new(b, blocks).with_trash_policy(64 << 20, retention, false);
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
