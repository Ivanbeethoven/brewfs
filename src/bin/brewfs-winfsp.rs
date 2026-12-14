//! Windows native mount entry point for BrewFS (`brewfs-winfsp`).
//!
//! Builds the BrewFS stack from the same configuration surface as
//! `brewfs mount` and exposes it as a WinFsp drive.

use clap::{Parser, Subcommand};

use brewfs::config::{MountArgs, MountConfig};

#[derive(Parser, Debug)]
#[command(
    name = "brewfs-winfsp",
    version,
    about = "Mount a BrewFS volume on Windows through WinFsp"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Mount a BrewFS volume (drive letter such as `Z:` or a directory).
    Mount(MountArgs),
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Mount(args) => {
            let config = MountConfig::from_sources(args)?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            runtime.block_on(brewfs::winfsp::setup::mount_from_config(config))
        }
    }
}
