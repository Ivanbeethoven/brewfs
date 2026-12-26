//! Named-pipe client for the WinFsp local control plane.

use std::time::Duration;

use anyhow::Context;
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::time::timeout;

use crate::winfsp::control::protocol::{
    MonitorRequest, MonitorResponse, WINFSP_CONTROL_IO_TIMEOUT,
    WINFSP_CONTROL_LONG_REQUEST_TIMEOUT, WINFSP_CONTROL_MAX_REQUEST_BYTES,
    WINFSP_CONTROL_MAX_RESPONSE_BYTES, read_frame, write_frame,
};

const ERROR_PIPE_BUSY: i32 = 231;
const ERROR_FILE_NOT_FOUND: i32 = 2;

/// Default timeout for a control round trip (cancel may wait for in-flight
/// upload tasks).
pub const DEFAULT_CLIENT_TIMEOUT: Duration = WINFSP_CONTROL_LONG_REQUEST_TIMEOUT;

/// Send one request to the control pipe named `pipe_name`.
pub async fn send_request(
    pipe_name: &str,
    request: &MonitorRequest,
) -> anyhow::Result<MonitorResponse> {
    send_request_with_timeout(pipe_name, request, DEFAULT_CLIENT_TIMEOUT).await
}

/// Send one request and wait at most `request_timeout` for the response.
pub async fn send_request_with_timeout(
    pipe_name: &str,
    request: &MonitorRequest,
    request_timeout: Duration,
) -> anyhow::Result<MonitorResponse> {
    let payload = serde_json::to_vec(request).context("encode control request")?;
    if payload.len() > WINFSP_CONTROL_MAX_REQUEST_BYTES {
        anyhow::bail!(
            "control request exceeds {} bytes",
            WINFSP_CONTROL_MAX_REQUEST_BYTES
        );
    }

    let mut client = connect_with_retry(pipe_name).await?;
    timeout(
        WINFSP_CONTROL_IO_TIMEOUT,
        write_frame(&mut client, &payload),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("control request timed out after {WINFSP_CONTROL_IO_TIMEOUT:?}")
    })??;
    let buf = timeout(
        request_timeout,
        read_frame(&mut client, WINFSP_CONTROL_MAX_RESPONSE_BYTES),
    )
    .await
    .map_err(|_| anyhow::anyhow!("control response timed out after {request_timeout:?}"))??;
    let response: MonitorResponse =
        serde_json::from_slice(&buf).context("decode control response")?;
    Ok(response)
}

async fn connect_with_retry(
    pipe_name: &str,
) -> anyhow::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    let mut last_error = None;
    for attempt in 0..20u32 {
        match ClientOptions::new().open(pipe_name) {
            Ok(client) => return Ok(client),
            Err(error) => {
                let code = error.raw_os_error();
                let retryable =
                    error.kind() == std::io::ErrorKind::WouldBlock || code == Some(ERROR_PIPE_BUSY);
                if !retryable {
                    last_error = Some(anyhow::Error::new(error));
                    break;
                }
                if attempt == 19 {
                    last_error = Some(anyhow::Error::new(error));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
    let error = last_error.unwrap_or_else(|| {
        anyhow::anyhow!("could not connect to {pipe_name} (raw_os_error={ERROR_FILE_NOT_FOUND})")
    });
    Err(error).with_context(|| format!("connect control pipe '{pipe_name}'"))
}
