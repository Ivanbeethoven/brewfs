//! Build the BrewFS data/meta stack from a [`MountConfig`] and mount it with
//! WinFsp.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context as _;
use serde::Deserialize;

use crate::cadapter::client::ObjectClient;
use crate::cadapter::localfs::LocalFsBackend;
use crate::cadapter::s3::{S3Backend, S3Config};
use crate::chunk::bandwidth::BandwidthLimiter;
use crate::chunk::cache::ChunksCacheConfig;
use crate::chunk::layout::ChunkLayout;
use crate::chunk::store::{BlockStore, BlockStoreConfig, ObjectBlockStore};
use crate::config::{DataBackendKind, MetaBackendKind, MountConfig, VolumeFormat};
use crate::fs::{CallerIdentity, FileSystem, FileSystemConfig};
use crate::meta::MetaStore;
use crate::meta::client::MetaClient;
use crate::meta::config::{
    CacheConfig as MetaCacheConfig, CacheTtl, ClientOptions, Config, DatabaseConfig, DatabaseType,
    MetaClientConfig,
};
use crate::meta::stores::{DatabaseMetaStore, EtcdMetaStore, RedisMetaStore, TiKvMetaStore};
use crate::vfs::cache::config::{CacheConfig as VfsCacheConfig, WriteBackMode};
use crate::vfs::fs::VFS;

/// Validate that the requested volume format is supported by the Windows
/// client. Only flat volumes are exposed through the WinFsp adapter for now.
fn validate_volume_format(args: &MountConfig) -> anyhow::Result<()> {
    match args.volume_format {
        VolumeFormat::Flat => Ok(()),
        other => anyhow::bail!("winfsp mount supports only volume_format=flat, got {other:?}"),
    }
}

fn namespace_flat_volume_cache(args: &mut MountConfig) -> anyhow::Result<()> {
    if args.volume_format != VolumeFormat::Flat {
        return Ok(());
    }
    let unscoped_root = args.cache.cache_root.clone();
    let scope = args.flat_volume_cache_scope()?;
    args.cache.cache_root = unscoped_root.join("flat").join(&scope);
    args.cache.volume_scope = Some(scope);
    Ok(())
}

fn database_type_from_url(url: &str) -> DatabaseType {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        DatabaseType::Postgres {
            url: url.to_string(),
        }
    } else {
        DatabaseType::Sqlite {
            url: url.to_string(),
        }
    }
}

async fn create_meta_store(args: &MountConfig) -> anyhow::Result<Arc<dyn MetaStore>> {
    match args.meta_backend {
        MetaBackendKind::Sqlx => {
            let config = Config {
                database: DatabaseConfig {
                    db_config: database_type_from_url(&args.meta_url),
                },
                cache: MetaCacheConfig::default(),
                client: ClientOptions::default(),
                compact: args.compact.clone(),
            };
            Ok(Arc::new(DatabaseMetaStore::from_config(config).await?) as Arc<dyn MetaStore>)
        }
        MetaBackendKind::Etcd => {
            if args.meta_etcd_urls.is_empty() {
                anyhow::bail!("etcd urls must be set when meta backend is etcd");
            }
            let config = Config {
                database: DatabaseConfig {
                    db_config: DatabaseType::Etcd {
                        urls: args.meta_etcd_urls.clone(),
                    },
                },
                cache: MetaCacheConfig::default(),
                client: ClientOptions::default(),
                compact: args.compact.clone(),
            };
            Ok(Arc::new(EtcdMetaStore::from_config(config).await?) as Arc<dyn MetaStore>)
        }
        MetaBackendKind::Redis => {
            let config = Config {
                database: DatabaseConfig {
                    db_config: DatabaseType::Redis {
                        url: args.meta_url.clone(),
                    },
                },
                cache: MetaCacheConfig::default(),
                client: ClientOptions::default(),
                compact: args.compact.clone(),
            };
            Ok(Arc::new(RedisMetaStore::from_config(config).await?) as Arc<dyn MetaStore>)
        }
        MetaBackendKind::TiKv => {
            if args.meta_tikv_pd_endpoints.is_empty() {
                anyhow::bail!("tikv PD endpoints must be set when meta backend is tikv");
            }
            let config = Config {
                database: DatabaseConfig {
                    db_config: DatabaseType::TiKv {
                        pd_endpoints: args.meta_tikv_pd_endpoints.clone(),
                        namespace: args.meta_tikv_namespace.clone(),
                    },
                },
                cache: MetaCacheConfig::default(),
                client: ClientOptions::default(),
                compact: args.compact.clone(),
            };
            Ok(Arc::new(TiKvMetaStore::from_config(config).await?) as Arc<dyn MetaStore>)
        }
    }
}

fn create_localfs_client(args: &MountConfig) -> anyhow::Result<ObjectClient<LocalFsBackend>> {
    if !args.data_dir.exists() {
        std::fs::create_dir_all(&args.data_dir)?;
    }
    if !args.data_dir.is_dir() {
        anyhow::bail!("data dir must be a directory");
    }
    Ok(ObjectClient::new(LocalFsBackend::new(&args.data_dir)))
}

async fn create_s3_client(args: &MountConfig) -> anyhow::Result<ObjectClient<S3Backend>> {
    let bucket = args
        .s3_bucket
        .clone()
        .ok_or_else(|| anyhow::anyhow!("s3 bucket must be set when data backend is s3"))?;
    if bucket.is_empty() {
        anyhow::bail!("s3 bucket must not be empty");
    }
    if args.s3_part_size == 0 {
        anyhow::bail!("--s3-part-size must be greater than 0");
    }
    if args.s3_max_concurrency == 0 {
        anyhow::bail!("--s3-max-concurrency must be greater than 0");
    }
    let backend = S3Backend::with_config(S3Config {
        bucket,
        region: args.s3_region.clone(),
        endpoint: args.s3_endpoint.clone(),
        part_size: args.s3_part_size,
        max_concurrency: args.s3_max_concurrency,
        force_path_style: args.s3_force_path_style,
        disable_payload_checksum: args.s3_disable_payload_checksum,
        rustfs_ec_block_size_hint: args.s3_rustfs_ec_block_size_hint,
        ..Default::default()
    })
    .await?;
    Ok(ObjectClient::new(backend))
}

async fn create_object_store<B>(
    client: ObjectClient<B>,
    layout: ChunkLayout,
    cache: &VfsCacheConfig,
    create_only_writes: bool,
) -> anyhow::Result<ObjectBlockStore<B>>
where
    B: crate::cadapter::client::ObjectBackend + Send + Sync + 'static,
{
    let reuse_writeback_stage = cache.persist_write_cache_after_upload
        && matches!(cache.writeback_mode, WriteBackMode::CommitBeforeUpload);
    let chunks_cache_config = ChunksCacheConfig::with_budgets(
        cache.read_memory_bytes,
        cache.read_ssd_bytes,
        cache.cache_root.join("chunks"),
    )
    .with_integrity_mode(cache.verify_cache_checksum);
    let mut block_store_config = BlockStoreConfig {
        block_size: layout.block_size as usize,
        compression: cache.compression,
        range_background_prefetch: cache.range_background_prefetch,
        range_prefetch_working_set_factor: cache.range_prefetch_working_set_factor,
        populate_write_cache_after_upload: cache.populate_write_cache_after_upload,
        persist_write_cache_after_upload: cache.persist_write_cache_after_upload
            && !reuse_writeback_stage,
        persistent_slice_cache_dir: reuse_writeback_stage.then(|| cache.cache_root.join("chunks")),
        create_only_writes,
        coalesce_cold_header_range: true,
        ..BlockStoreConfig::default()
    };
    if cache.read_memory_bytes == 0 {
        block_store_config.page_cache_capacity = 0;
    }
    let bandwidth = BandwidthLimiter::new(&cache.bandwidth);
    Ok(
        ObjectBlockStore::new_with_configs_async(client, chunks_cache_config, block_store_config)
            .await?
            .with_bandwidth(bandwidth)
            .with_read_fetch_policy(cache.read_fetch_policy),
    )
}

#[derive(Debug, Deserialize)]
struct UsersFile {
    #[serde(default)]
    users: BTreeMap<String, UserEntry>,
    /// Optional role definitions. If this map is absent/empty, every mapped
    /// user gets all capabilities (backward compatible with the first version
    /// of the users file). When roles are defined, each user must reference one.
    #[serde(default)]
    roles: BTreeMap<String, RoleEntry>,
}

#[derive(Debug, Deserialize, Clone)]
struct UserEntry {
    uid: u32,
    gid: u32,
    #[serde(default)]
    groups: Vec<u32>,
    /// Optional shared token; when set, the mount process must provide the
    /// same value in `BREWFS_WINFSP_TOKEN`.
    #[serde(default)]
    token: Option<String>,
    /// Optional role name (key in `roles`).
    #[serde(default)]
    role: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
struct RoleEntry {
    /// Capability names: read, write, create, delete, rename, trash (or admin/all).
    #[serde(default)]
    permissions: Vec<String>,
}

fn parse_role_permissions(names: &[String]) -> anyhow::Result<u32> {
    use crate::winfsp::permission;
    let mut mask = 0u32;
    for name in names {
        mask |= match name.trim().to_ascii_lowercase().as_str() {
            "read" | "list" => permission::READ,
            "write" => permission::WRITE,
            "create" => permission::CREATE,
            "delete" | "unlink" => permission::DELETE,
            "rename" | "move" => permission::RENAME,
            "trash" => permission::TRASH,
            "admin" | "all" | "*" => permission::ALL,
            other => anyhow::bail!(
                "unknown role permission '{other}' (expected read, write, create, delete, rename, trash, or admin)"
            ),
        };
    }
    Ok(mask)
}

fn parse_env_groups(value: &str) -> anyhow::Result<Vec<u32>> {
    let mut groups = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        groups.push(
            part.parse::<u32>()
                .with_context(|| format!("invalid group id '{part}'"))?,
        );
    }
    Ok(groups)
}

fn current_windows_user() -> Option<String> {
    std::env::var("BREWFS_WINFSP_USER")
        .ok()
        .filter(|user| !user.is_empty())
        .or_else(|| {
            let user = std::env::var("USERNAME").ok()?;
            Some(match std::env::var("USERDOMAIN") {
                Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
                _ => user,
            })
        })
}

/// Resolve the BrewFS caller identity for this Windows mount process.
///
/// The Windows logon authenticates the user (the adapter runs under that
/// user's token). This function adds a simple authorization layer: a YAML
/// users file maps Windows accounts to POSIX `(uid, gid, groups)` identities
/// and may require a shared token. If no users file is configured, the adapter
/// falls back to the historical root identity for backward compatibility.
fn resolve_identity() -> anyhow::Result<(CallerIdentity, u32)> {
    use crate::winfsp::permission;
    if let Ok(uid_value) = std::env::var("BREWFS_WINFSP_UID") {
        let uid: u32 = uid_value
            .parse()
            .context("invalid BREWFS_WINFSP_UID (expected an integer)")?;
        let gid: u32 = match std::env::var("BREWFS_WINFSP_GID") {
            Ok(value) => value
                .parse()
                .context("invalid BREWFS_WINFSP_GID (expected an integer)")?,
            Err(_) => uid,
        };
        let mut groups = match std::env::var("BREWFS_WINFSP_GROUPS") {
            Ok(value) => parse_env_groups(&value)?,
            Err(_) => Vec::new(),
        };
        if !groups.contains(&gid) {
            groups.push(gid);
        }
        eprintln!("[brewfs-winfsp] identity override: uid={uid} gid={gid} groups={groups:?}");
        return Ok((CallerIdentity::new(uid, gid, groups), permission::ALL));
    }

    let Some(users_path) = std::env::var("BREWFS_WINFSP_USERS_FILE")
        .ok()
        .filter(|path| !path.is_empty())
    else {
        eprintln!(
            "[brewfs-winfsp] BREWFS_WINFSP_USERS_FILE is not set; using legacy root identity (uid=0). \
             Set it to enable per-user authorization and POSIX permission enforcement."
        );
        return Ok((CallerIdentity::root(), permission::ALL));
    };

    let content = std::fs::read_to_string(&users_path)
        .with_context(|| format!("read WinFsp users file '{users_path}'"))?;
    let file: UsersFile = serde_yaml::from_str(&content)
        .with_context(|| format!("parse WinFsp users file '{users_path}'"))?;

    let account = current_windows_user().ok_or_else(|| {
        anyhow::anyhow!(
            "cannot determine the current Windows user; set BREWFS_WINFSP_USER explicitly"
        )
    })?;
    let short = account.rsplit('\\').next().unwrap_or(&account);

    let (name, entry) = file
        .users
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(&account) || name.eq_ignore_ascii_case(short))
        .map(|(name, entry)| (name.clone(), entry.clone()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Windows user '{account}' is not authorized: no matching entry in '{users_path}'"
            )
        })?;

    if let Some(expected) = entry.token.as_deref() {
        let provided = std::env::var("BREWFS_WINFSP_TOKEN").unwrap_or_default();
        if provided != expected {
            anyhow::bail!(
                "authentication failed for Windows user '{account}': invalid or missing BREWFS_WINFSP_TOKEN"
            );
        }
    }

    // Role-based capabilities. With no `roles` section the file retains the
    // old full-access behaviour; once roles exist, every user must have a
    // defined role.
    let permissions = if file.roles.is_empty() {
        permission::ALL
    } else {
        let role_name = entry.role.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "Windows user '{account}' has no role assigned in '{users_path}' (roles are defined, so a role is required)"
            )
        })?;
        let role = file
            .roles
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(role_name))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "role '{role_name}' for Windows user '{account}' is not defined in '{users_path}'"
                )
            })?;
        parse_role_permissions(&role.1.permissions)?
    };

    let mut groups = entry.groups.clone();
    if !groups.contains(&entry.gid) {
        groups.push(entry.gid);
    }
    eprintln!(
        "[brewfs-winfsp] Windows user '{account}' mapped to users.yaml entry '{name}': \
         uid={} gid={} groups={groups:?} permissions=0x{permissions:x}",
        entry.uid, entry.gid
    );
    Ok((
        CallerIdentity::new(entry.uid, entry.gid, groups),
        permissions,
    ))
}

/// Strip credentials (if any) from a backend URL before exposing it in the
/// instance record / `brewfs-winfsp status`.
fn sanitize_url(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let after_scheme = &url[scheme_end + 3..];
        let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        if let Some(at) = after_scheme[..authority_end].rfind('@') {
            return format!("{}://***@{}", &url[..scheme_end], &after_scheme[at + 1..]);
        }
    }
    url.to_string()
}

fn mount_runtime_info(args: &MountConfig) -> crate::winfsp::MountRuntimeInfo {
    let cache_root = Some(args.cache.cache_root.to_string_lossy().into_owned());
    let data_backend = match args.data_backend {
        DataBackendKind::LocalFs => format!("localfs:{}", args.data_dir.display()),
        DataBackendKind::S3 => format!(
            "s3:{}@{}",
            args.s3_bucket.clone().unwrap_or_default(),
            args.s3_endpoint
                .clone()
                .unwrap_or_else(|| "default".to_string())
        ),
    };
    let meta_kind = match args.meta_backend {
        MetaBackendKind::Sqlx => "sqlx",
        MetaBackendKind::Etcd => "etcd",
        MetaBackendKind::Redis => "redis",
        MetaBackendKind::TiKv => "tikv",
    };
    let meta_backend = format!("{meta_kind}:{}", sanitize_url(&args.meta_url));
    crate::winfsp::MountRuntimeInfo {
        cache_root,
        data_backend,
        meta_backend,
        peer: None,
    }
}

async fn build_filesystem<S>(
    layout: ChunkLayout,
    store: S,
    meta_client: Arc<MetaClient<dyn MetaStore>>,
    args: &MountConfig,
) -> anyhow::Result<(FileSystem<S, dyn MetaStore>, u32)>
where
    S: BlockStore + Send + Sync + 'static,
{
    let vfs = VFS::with_meta_layer_with_cache_config(
        layout,
        Arc::new(store),
        meta_client,
        args.compact.clone(),
        args.cache.clone(),
    )
    .map_err(anyhow::Error::from)?;
    let (identity, permissions) = resolve_identity()?;
    let config = FileSystemConfig::default()
        .with_permissions(true)
        .with_caller(identity);
    Ok((FileSystem::from_vfs(vfs, config), permissions))
}

struct PreparedMount {
    layout: ChunkLayout,
    meta_client: Arc<MetaClient<dyn MetaStore>>,
    mount_point: String,
    runtime_info: crate::winfsp::MountRuntimeInfo,
}

async fn prepare_mount(args: &mut MountConfig, service: bool) -> anyhow::Result<PreparedMount> {
    validate_volume_format(args)?;
    if args.chunk_size < args.block_size as u64 {
        anyhow::bail!("chunk_size must be >= block_size");
    }

    let mount_point = args.mount_point.clone();
    if service {
        // Crash recovery: a previous instance may have left an empty directory
        // or WinFsp junction behind. Remove it before WinFsp creates the mount
        // point itself (WinFsp requires the directory not to exist).
        crate::winfsp::cleanup_stale_mount_point(mount_point.as_os_str())?;
    } else {
        crate::winfsp::ensure_mount_point(mount_point.as_os_str())?;
    }
    let mount_point_str = mount_point.to_string_lossy().into_owned();

    namespace_flat_volume_cache(args)?;
    let copies = args.cache.cache_root.join("failed-uploads");
    match crate::winfsp_recovery::has_copies(&copies) {
        Ok(true) => {
            eprintln!(
                "[brewfs-winfsp] WARNING: previous upload recovery files in {}. Preserve them and inspect completed .ubc files with 'recover --help'. No automatic replay.",
                copies.display()
            );
            if std::env::var("BREWFS_WINFSP_AUTO_SALVAGE").as_deref() == Ok("1") {
                // Only examine the previous session, before this mount starts writing.
                match tokio::task::spawn_blocking(move || {
                    crate::winfsp_recovery::salvage_ranges(&copies)
                })
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => eprintln!("Local salvage failed: {error:#}"),
                    Err(error) => eprintln!("Local salvage task failed: {error}"),
                }
            }
        }
        Err(error) => eprintln!(
            "[brewfs-winfsp] WARNING: cannot check recovery directory {}: {error}",
            copies.display()
        ),
        Ok(false) => {}
    }
    let layout = ChunkLayout {
        chunk_size: args.chunk_size,
        block_size: args.block_size,
    };

    let meta_store = create_meta_store(args)
        .await
        .context("create metadata store")?;

    let env_ms = |name: &str, default_ms: u64| -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default_ms)
    };
    let mut meta_config = MetaClientConfig::default();
    meta_config.options.mount_point = Some(mount_point_str.clone());
    // Mixed POSIX/Windows volumes may already have case-distinct siblings.
    meta_config.options.case_insensitive = super::env_u32("BREWFS_WINFSP_CASE_INSENSITIVE", 0) == 1;

    // Negative results may predate a create on another mount. Avoid stacking
    // a long-lived open-file cache on top of the selected metadata TTL.
    meta_config.options.revalidate_shared_metadata = true;
    let meta_ttl_ms = u64::from(super::meta_ttl_ms());
    // A path hit and a positive directory child can each hide an unlink.
    // Bound both for shared Redis mounts without shortening the separate
    // open-file cache or changing any read/write data-cache settings.
    let namespace_ms = if matches!(args.meta_backend, MetaBackendKind::Redis) {
        env_ms(
            "BREWFS_WINFSP_NAMESPACE_TTL_MS",
            env_ms("BREWFS_META_CACHE_TTL_MS", 100),
        )
    } else {
        meta_ttl_ms
    };
    meta_config.ttl = CacheTtl {
        inode_ttl: std::time::Duration::from_millis(namespace_ms),
        path_ttl: std::time::Duration::from_millis(namespace_ms),
    };
    let open_file_cache_ttl_ms = args
        .meta_open_file_cache_ttl_ms
        .unwrap_or_else(|| env_ms("BREWFS_OPEN_FILE_CACHE_TTL_MS", meta_ttl_ms.min(30_000)));
    meta_config.options.open_file_cache.ttl =
        std::time::Duration::from_millis(open_file_cache_ttl_ms);
    meta_config.options.open_file_cache.capacity = args
        .meta_open_file_cache_capacity
        .unwrap_or_else(|| env_ms("BREWFS_OPEN_FILE_CACHE_CAPACITY", 65_536));
    meta_config.options.open_file_cache.allow_write = args.meta_allow_write_open_cache;
    if let Some(interval_ms) = args.meta_slice_version_check_interval_ms {
        meta_config.options.slice_version_check_interval =
            std::time::Duration::from_millis(interval_ms);
    }
    meta_config.compact = args.compact.clone();

    let meta_client = MetaClient::with_options(
        meta_store,
        meta_config.capacity.clone(),
        meta_config.effective_ttl(),
        meta_config.options.clone(),
    );
    crate::meta::layer::MetaLayer::initialize(meta_client.as_ref())
        .await
        .map_err(anyhow::Error::from)
        .context("initialize metadata client")?;
    if let Some(path) = &args.subdir {
        meta_client.mount_subdir(path).await?;
    }

    let mut runtime_info = mount_runtime_info(args);
    if matches!(args.meta_backend, MetaBackendKind::Redis)
        && super::env_u32("BREWFS_WINFSP_SINGLE_WRITER", 1) != 0
    {
        runtime_info.peer = super::peer_locks::PeerQuery::new(&args.meta_url, meta_client.clone());
    }
    Ok(PreparedMount {
        layout,
        meta_client,
        mount_point: mount_point_str,
        runtime_info,
    })
}

/// Build the volume described by `args` and mount it with WinFsp. Blocks until
/// Ctrl-C.
pub async fn mount_from_config(mut args: MountConfig) -> anyhow::Result<()> {
    let prepared = prepare_mount(&mut args, false).await?;
    let PreparedMount {
        layout,
        meta_client,
        mount_point,
        runtime_info,
    } = prepared;
    match args.data_backend {
        DataBackendKind::LocalFs => {
            let client = create_localfs_client(&args)?;
            let store = create_object_store(client, layout, &args.cache, false).await?;
            let (filesystem, permissions) =
                build_filesystem(layout, store, meta_client, &args).await?;
            crate::winfsp::mount(
                filesystem,
                &mount_point,
                args.fuse_workers as u32,
                permissions,
                runtime_info,
            )
            .await
        }
        DataBackendKind::S3 => {
            let client = create_s3_client(&args).await?;
            let store = create_object_store(client, layout, &args.cache, false).await?;
            let (filesystem, permissions) =
                build_filesystem(layout, store, meta_client, &args).await?;
            crate::winfsp::mount(
                filesystem,
                &mount_point,
                args.fuse_workers as u32,
                permissions,
                runtime_info,
            )
            .await
        }
    }
}

/// Build the volume described by `args`, mount it inside the WinFsp service
/// callback and return the object that stops/unmounts it.
pub(crate) async fn start_service_from_config(
    mut args: MountConfig,
) -> anyhow::Result<Box<dyn crate::winfsp::MountedVolume>> {
    let prepared = prepare_mount(&mut args, true).await?;
    let PreparedMount {
        layout,
        meta_client,
        mount_point,
        runtime_info,
    } = prepared;
    match args.data_backend {
        DataBackendKind::LocalFs => {
            let client = create_localfs_client(&args)?;
            let store = create_object_store(client, layout, &args.cache, false).await?;
            let (filesystem, permissions) =
                build_filesystem(layout, store, meta_client, &args).await?;
            let mounted = crate::winfsp::start_mount(
                filesystem,
                &mount_point,
                args.fuse_workers as u32,
                permissions,
                runtime_info,
            )
            .await?;
            Ok(Box::new(mounted))
        }
        DataBackendKind::S3 => {
            let client = create_s3_client(&args).await?;
            let store = create_object_store(client, layout, &args.cache, false).await?;
            let (filesystem, permissions) =
                build_filesystem(layout, store, meta_client, &args).await?;
            let mounted = crate::winfsp::start_mount(
                filesystem,
                &mount_point,
                args.fuse_workers as u32,
                permissions,
                runtime_info,
            )
            .await?;
            Ok(Box::new(mounted))
        }
    }
}
