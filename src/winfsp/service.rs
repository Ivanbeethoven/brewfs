//! WinFsp service mode for `brewfs-winfsp service`.
//!
//! When started by the WinFsp Launcher (`launchctl-x64.exe start brewfs
//! <instance>`), this process runs `FspServiceLoop`. Mounting happens in the
//! service start callback and unmounting in the stop callback, so the launcher's
//! `Recovery=1` crash-restart re-runs the same mount path. The same command can
//! be run from a console (WinFsp console mode, Ctrl-C/CTRL-BREAK to stop).

use std::sync::{Arc, Mutex};

use winfsp::FspError;
use winfsp::service::FileSystemServiceBuilder;

use crate::config::MountConfig;
use crate::winfsp::MountedVolume;
use crate::winfsp::setup;

/// WinFsp Launcher service class name. Must match the registry key
/// `HKLM\SOFTWARE\WOW6432Node\WinFsp\Services\brewfs` created by
/// `deploy/winfsp/register-service.ps1`.
pub const SERVICE_NAME: &str = "brewfs";

const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001u32 as i32;
const STATUS_INVALID_PARAMETER: i32 = 0xC000_000Du32 as i32;

/// Run the WinFsp service worker. Blocks until the service stops.
pub fn run_service(config: MountConfig) -> anyhow::Result<()> {
    let init = winfsp::winfsp_init()
        .map_err(|error| anyhow::anyhow!("WinFsp initialization failed: {error}"))?;

    // The mount's WinFs context captures this runtime's handle and blocks on it
    // from WinFsp dispatcher threads, so it must stay alive for the whole
    // service lifetime.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();

    // `with_start` is a `Fn`, so the one-shot config is moved out of a slot.
    let config_slot = Arc::new(Mutex::new(Some(config)));
    let start_slot = Arc::clone(&config_slot);
    let start_handle = handle.clone();

    let builder = FileSystemServiceBuilder::<Box<dyn MountedVolume>>::new()
        .with_start(move || {
            let config = start_slot
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .ok_or(FspError::NTSTATUS(STATUS_INVALID_PARAMETER))?;
            let mounted = start_handle
                .block_on(setup::start_service_from_config(config))
                .map_err(|error| {
                    eprintln!("[brewfs-winfsp] service start failed: {error:#}");
                    // Recovery=1 restarts a crashed service immediately. Back off
                    // before exiting so a persistent startup failure (backend
                    // unreachable, stale non-empty mount point) retries every
                    // ~10 s instead of spinning in a tight restart loop.
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    FspError::NTSTATUS(STATUS_UNSUCCESSFUL)
                })?;
            eprintln!("[brewfs-winfsp] service instance started");
            Ok(mounted)
        })
        .with_stop(|state: Option<&mut Box<dyn MountedVolume>>| {
            if let Some(state) = state {
                state.stop();
            }
            eprintln!("[brewfs-winfsp] service instance stopped");
            Ok(())
        });

    let mut service = builder
        .build(SERVICE_NAME, init)
        .map_err(|error| anyhow::anyhow!("create WinFsp service: {error}"))?;
    service
        .start()
        .map_err(|error| anyhow::anyhow!("start WinFsp service worker: {error}"))?;
    eprintln!(
        "[brewfs-winfsp] service worker running (class {SERVICE_NAME}); Ctrl-C in console mode stops it"
    );
    service
        .join()
        .map_err(|error| anyhow::anyhow!("WinFsp service loop failed: {error}"))?;
    Ok(())
}
