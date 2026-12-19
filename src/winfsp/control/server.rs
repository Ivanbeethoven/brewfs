//! Named-pipe server for the WinFsp local control plane.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::winfsp::control::protocol::{
    MonitorRequest, MonitorResponse, WINFSP_CONTROL_IO_TIMEOUT,
    WINFSP_CONTROL_LONG_REQUEST_TIMEOUT, WINFSP_CONTROL_MAX_CONNECTIONS,
    WINFSP_CONTROL_MAX_REQUEST_BYTES, WINFSP_CONTROL_MAX_RESPONSE_BYTES, read_frame, write_frame,
};

const ERROR_PIPE_BUSY: i32 = 231;
const ERROR_PIPE_CONNECTED: i32 = 535;

#[async_trait]
pub(crate) trait ControlHandler: Send + Sync + 'static {
    async fn handle(&self, request: MonitorRequest) -> MonitorResponse;
}

/// Handle to a running control server. Dropping it stops accepting new
/// connections and terminates the accept loop.
pub(crate) struct ControlServerHandle {
    pub(crate) pipe_name: String,
    shutdown: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl ControlServerHandle {
    pub(crate) fn shutdown(&self) {
        self.shutdown.cancel();
    }
}

impl Drop for ControlServerHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn create_instance(pipe_name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let mut options = ServerOptions::new();
    options
        .max_instances(WINFSP_CONTROL_MAX_CONNECTIONS)
        .reject_remote_clients(true);
    if first {
        options.first_pipe_instance(true);
    }
    options.create(pipe_name)
}

/// Start accepting control connections on `pipe_name`.
///
/// Must be called from inside a Tokio runtime; the WinFsp binary enables the
/// Tokio `net` feature, which provides the named-pipe implementation.
pub(crate) async fn spawn_server(
    pipe_name: String,
    handler: Arc<dyn ControlHandler>,
) -> anyhow::Result<ControlServerHandle> {
    let first = create_instance(&pipe_name, true)
        .map_err(|error| anyhow::anyhow!("create control pipe '{pipe_name}': {error}"))?;
    let shutdown = CancellationToken::new();
    let shutdown_task = shutdown.clone();
    let pipe_name_task = pipe_name.clone();

    let task = tokio::spawn(async move {
        let mut server = first;
        loop {
            let connected = tokio::select! {
                biased;
                _ = shutdown_task.cancelled() => break,
                result = server.connect() => {
                    match result {
                        Ok(()) => server,
                        Err(error) => {
                            // ERROR_PIPE_CONNECTED means a client connected just
                            // before ConnectNamedPipe was issued.
                            if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED) {
                                server
                            } else {
                                tracing::warn!(pipe = %pipe_name_task, %error, "control pipe accept failed");
                                break;
                            }
                        }
                    }
                }
            };

            // Prepare the next instance before serving this connection so a
            // following client does not observe ERROR_PIPE_BUSY.
            let next = loop {
                match create_instance(&pipe_name_task, false) {
                    Ok(next) => break Some(next),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.raw_os_error() == Some(ERROR_PIPE_BUSY) =>
                    {
                        if shutdown_task.is_cancelled() {
                            break None;
                        }
                        // All pipe instances are in use; wait for one to close.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(error) => {
                        tracing::warn!(pipe = %pipe_name_task, %error, "create next control pipe instance failed");
                        break None;
                    }
                }
            };
            let Some(next) = next else {
                break;
            };
            server = next;

            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                serve_connection(connected, handler).await;
            });
        }
    });

    Ok(ControlServerHandle {
        pipe_name,
        shutdown,
        task: Some(task),
    })
}

async fn serve_connection(mut server: NamedPipeServer, handler: Arc<dyn ControlHandler>) {
    let response = match timeout(
        WINFSP_CONTROL_IO_TIMEOUT,
        read_frame(&mut server, WINFSP_CONTROL_MAX_REQUEST_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => match serde_json::from_slice::<MonitorRequest>(&bytes) {
            Ok(request) => {
                let handler_timeout = match &request {
                    MonitorRequest::CancelUpload { .. }
                    | MonitorRequest::ListTrash
                    | MonitorRequest::RestoreTrash { .. } => WINFSP_CONTROL_LONG_REQUEST_TIMEOUT,
                    _ => WINFSP_CONTROL_IO_TIMEOUT,
                };
                match timeout(handler_timeout, handler.handle(request)).await {
                    Ok(response) => response,
                    Err(_) => MonitorResponse::error(
                        "handler_timeout",
                        format!("control request exceeded {handler_timeout:?}"),
                    ),
                }
            }
            Err(error) => MonitorResponse::error("invalid_request", error.to_string()),
        },
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
            MonitorResponse::error("request_too_large", error.to_string())
        }
        Ok(Err(error)) => MonitorResponse::error("read_failed", error.to_string()),
        Err(_) => MonitorResponse::error(
            "request_timeout",
            format!("control request exceeded {WINFSP_CONTROL_IO_TIMEOUT:?} read timeout"),
        ),
    };

    let payload = match serde_json::to_vec(&response) {
        Ok(payload) if payload.len() <= WINFSP_CONTROL_MAX_RESPONSE_BYTES => payload,
        Ok(_) => serde_json::to_vec(&MonitorResponse::error(
            "response_too_large",
            format!("control response exceeds {WINFSP_CONTROL_MAX_RESPONSE_BYTES} bytes"),
        ))
        .expect("error response serializes"),
        Err(error) => serde_json::to_vec(&MonitorResponse::error(
            "response_encode_failed",
            error.to_string(),
        ))
        .expect("error response serializes"),
    };

    if let Err(error) = timeout(
        WINFSP_CONTROL_IO_TIMEOUT,
        write_frame(&mut server, &payload),
    )
    .await
    {
        tracing::debug!(%error, "control response write failed or timed out");
        return;
    }

    // Let the client read the response and close its handle before this pipe
    // instance goes away. Do NOT call DisconnectNamedPipe here: it discards
    // unread data in the pipe buffer, which makes the client observe
    // ERROR_PIPE_NOT_CONNECTED (os error 233) whenever it reads slightly after
    // the write. Waiting for the client's close is bounded so a stuck client
    // cannot pin a pipe instance forever.
    let mut scratch = [0u8; 1];
    let _ = timeout(
        Duration::from_millis(2000),
        tokio::io::AsyncReadExt::read(&mut server, &mut scratch),
    )
    .await;
}
