//! Windows native mount entry point for BrewFS (`brewfs-winfsp`).
//!
//! Builds the BrewFS stack from the same configuration surface as
//! `brewfs mount` and exposes it as a WinFsp drive.

use clap::{Parser, Subcommand};

use brewfs::config::{MountArgs, MountConfig};
use brewfs::winfsp::control::cli::{
    CancelArgs, LocksArgs, StatusArgs, TrashArgs, run_cancel, run_locks, run_status, run_trash,
};

#[derive(Parser, Debug)]
#[command(
    name = "brewfs-winfsp",
    version,
    about = "Mount a BrewFS volume on Windows through WinFsp",
    after_help = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos\nhttps://github.com/winfsp/winfsp"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Mount a BrewFS volume (drive letter such as `Z:` or a directory).
    Mount(MountArgs),
    /// Run as a WinFsp service worker (started by `launchctl start brewfs <instance>`).
    Service(MountArgs),
    /// Show the upload monitor state of a running mount.
    Status(StatusArgs),
    /// Show local writer reservations and recent conflicts on this mount.
    Locks(LocksArgs),
    /// Preview desktop alerts or attach the built-in tray to a service mount.
    Tray(brewfs::winfsp::tray::TrayArgs),
    /// Cancel an in-progress upload, removing its unfinished data and metadata.
    Cancel(CancelArgs),
    /// List or restore retained files from a running mount.
    Trash(TrashArgs),
    /// Salvage failed upload ranges offline, without overwriting existing data.
    Recover {
        /// New local output file. Keep it outside the mounted volume.
        #[arg(long)]
        output: std::path::PathBuf,
        /// Permit zero-filled gaps only if the last recovered range ends at this size.
        #[arg(long)]
        sparse_size: Option<u64>,
        /// Match the original whole-file SHA-256 before publishing the output.
        #[arg(long)]
        expected_sha256: Option<String>,
        /// Completed .ubc copies from one file and one write session.
        #[arg(required = true)]
        inputs: Vec<std::path::PathBuf>,
    },
}

fn build_runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Mount(args) => {
            let config = MountConfig::from_sources(args)?;
            let runtime = build_runtime()?;
            runtime.block_on(brewfs::winfsp::setup::mount_from_config(config))
        }
        Command::Service(args) => {
            let config = MountConfig::from_sources(args)?;
            brewfs::winfsp::service::run_service(config)
        }
        Command::Status(args) => {
            let runtime = build_runtime()?;
            runtime.block_on(run_status(args))
        }
        Command::Locks(args) => build_runtime()?.block_on(run_locks(args)),
        Command::Tray(args) => brewfs::winfsp::tray::run(args),
        Command::Cancel(args) => {
            let runtime = build_runtime()?;
            runtime.block_on(run_cancel(args))
        }
        Command::Trash(args) => build_runtime()?.block_on(run_trash(args)),
        Command::Recover {
            output,
            sparse_size,
            expected_sha256,
            inputs,
        } => brewfs::winfsp_recovery::recover_verified(
            &inputs,
            &output,
            sparse_size,
            expected_sha256.as_deref(),
        ),
    }
}
