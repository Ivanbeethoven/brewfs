//! The mounted desktop client owns both the snapshot task and native UI.
//! No shell, external script or additional process on interactive mounts.
mod model;
mod ui;

use super::control::protocol::{LockStatus, MonitorRequest, MonitorResponse};
use super::control::server::ControlHandler;
use super::monitor::UploadMonitor;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, watch};

#[derive(Default)]
struct Interest {
    hwnd: std::sync::atomic::AtomicPtr<std::ffi::c_void>,
    visible: std::sync::atomic::AtomicBool,
    wake: Arc<tokio::sync::Notify>,
}

pub(crate) struct Tray {
    interest: Arc<Interest>,
    poll: tokio::task::JoinHandle<()>,
    finished: oneshot::Receiver<()>,
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.poll.abort();
        ui::signal(&self.interest, true);
    }
}

fn enabled() -> bool {
    super::env_u32("BREWFS_WINFSP_TRAY", 1) != 0 && ui::interactive()
}

fn spawn_ui(
    pid: u32,
    rx: watch::Receiver<Option<LockStatus>>,
    interest: Arc<Interest>,
) -> std::io::Result<oneshot::Receiver<()>> {
    let (done, finished) = oneshot::channel();
    std::thread::Builder::new()
        .name("brewfs-tray".into())
        .spawn(move || {
            if let Err(error) = ui::run(pid, Some(rx), interest) {
                eprintln!("[brewfs-winfsp] tray unavailable: {error}");
            }
            let _ = done.send(());
        })?;
    Ok(finished)
}

impl Tray {
    pub(crate) fn start(monitor: Arc<UploadMonitor>) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let (tx, rx) = watch::channel(None);
        let interest = Arc::new(Interest {
            wake: monitor.tray_wake(),
            ..Default::default()
        });
        let finished = match spawn_ui(std::process::id(), rx, interest.clone()) {
            Ok(done) => done,
            Err(error) => {
                eprintln!("[brewfs-winfsp] tray unavailable: {error}");
                return None;
            }
        };
        interest.wake.notify_one();
        let ui_interest = interest.clone();
        let poll = tokio::spawn(async move {
            // A hidden tray with no conflicts sleeps until a conflict or
            // explicit open. Never walk the writer shards on idle ticks.
            let mut watching = false;
            loop {
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = interest.wake.notified(), if !watching => {}
                    _ = tokio::time::sleep(Duration::from_secs(2)), if watching => {}
                }
                let result = monitor.handle(MonitorRequest::ListLocks).await;
                let next = match result {
                    MonitorResponse::Locks { status } => Some(status),
                    _ => None,
                };
                watching = interest.visible.load(std::sync::atomic::Ordering::Acquire)
                    || next.as_ref().is_none_or(|s| {
                        s.entries.iter().any(|r| {
                            matches!(
                                r.state,
                                super::control::protocol::LockState::Blocked
                                    | super::control::protocol::LockState::Unknown
                            )
                        })
                    });
                if tx.send(next).is_err() {
                    break;
                }
                ui::signal(&interest, false);
            }
        });
        Some(Self {
            interest: ui_interest,
            poll,
            finished,
        })
    }

    pub(crate) async fn shutdown(mut self) {
        // Dropping the sender ends the UI message loop, even with Explorer down.
        self.poll.abort();
        ui::signal(&self.interest, true);
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut self.finished).await;
    }
}

#[derive(clap::Args, Debug)]
#[group(required = true, multiple = false)]
pub struct TrayArgs {
    /// Cycle simulated desktop notifications without mounting or contacting a backend.
    #[arg(long, alias = "mock")]
    demo: bool,
    /// Verify notification transitions without showing a window.
    #[arg(long)]
    self_test: bool,
    /// Verify one conflict and release using captured lock snapshots.
    #[arg(long)]
    replay: Option<std::path::PathBuf>,
    /// Desktop companion for a service in a non-interactive session.
    #[arg(long)]
    mount: Option<String>,
}

pub fn run(args: TrayArgs) -> anyhow::Result<()> {
    if args.self_test {
        model::check()?;
        println!("PASS native tray notifications and deduplication");
        return Ok(());
    }
    if let Some(path) = args.replay {
        use std::io::BufRead;
        let mut history = model::History::default();
        let mut notices = Vec::new();
        for line in std::io::BufReader::new(std::fs::File::open(path)?).lines() {
            let status: LockStatus = serde_json::from_str(&line?)?;
            if let Some(notice) =
                history.update(Some(&status), chrono::Utc::now().timestamp_millis())
            {
                notices.push(notice.kind);
            }
        }
        anyhow::ensure!(
            notices == [model::Kind::Blocked, model::Kind::Released],
            "unexpected transitions: {notices:?}"
        );
        println!("PASS native tray conflict and release replay");
        return Ok(());
    }
    if args.demo {
        // SAFETY: only the standalone demonstration detaches its own console.
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
        return ui::run(0, None, Arc::default());
    }
    if enabled()
        && let Some(mount) = args.mount
    {
        // The logon launcher starts this in the user's desktop. It never runs
        // inside the service process or transfers an access token.
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(attach(&mount))?;
    }
    Ok(())
}

async fn attach(mount: &str) -> anyhow::Result<()> {
    use super::control::{client::send_request_with_timeout, registry::select_instance};
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let record = loop {
        match select_instance(None, Some(mount)) {
            Ok(record) => break record,
            Err(err) if tokio::time::Instant::now() >= deadline => return Err(err),
            _ => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    };
    let (tx, rx) = watch::channel(None);
    let interest = Arc::new(Interest::default());
    let mut done = spawn_ui(record.pid, rx, interest.clone())?;
    loop {
        let current = select_instance(Some(record.pid), Some(mount));
        if !current.is_ok_and(|r| r.started_at_ms == record.started_at_ms) {
            break;
        }
        let reply = send_request_with_timeout(
            &record.pipe_name,
            &MonitorRequest::ListLocks,
            Duration::from_secs(4),
        )
        .await;
        let state = match reply {
            Ok(MonitorResponse::Locks { status })
                if status.pid == record.pid && status.started_at_ms == record.started_at_ms =>
            {
                Some(status)
            }
            _ => None,
        };
        if tx.send(state).is_err() {
            return Ok(());
        }
        ui::signal(&interest, false);
        tokio::select! {
            _ = &mut done => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
    drop(tx);
    ui::signal(&interest, true);
    let _ = tokio::time::timeout(Duration::from_secs(2), &mut done).await;
    Ok(())
}
