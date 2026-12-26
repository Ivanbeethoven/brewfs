//! Windows stubs for the Unix-socket based control plane.
//!
//! The control plane is a local management channel (Unix domain socket). On
//! Windows we do not expose it yet; the types below satisfy the MetaClient
//! control-plane bookkeeping so the core can build and mount over WinFsp.

use crate::control::protocol::{ControlRequest, ControlResponse};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstanceRecord {
    pub pid: u32,
    pub mount_point: String,
    pub socket_path: PathBuf,
    pub started_at: DateTime<Utc>,
}

impl InstanceRecord {
    pub fn new(
        pid: u32,
        mount_point: String,
        socket_path: PathBuf,
        started_at: DateTime<Utc>,
    ) -> Self {
        Self {
            pid,
            mount_point,
            socket_path,
            started_at,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeRegistry {
    root: PathBuf,
}

impl RuntimeRegistry {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn default_root() -> PathBuf {
        std::env::temp_dir().join("brewfs")
    }

    pub fn socket_path(&self, pid: u32) -> PathBuf {
        // No socket exists on Windows; keep a deterministic path for records.
        self.root.join(format!("{pid}.sock"))
    }

    pub async fn write_record(&self, _record: &InstanceRecord) -> Result<()> {
        Ok(())
    }

    pub async fn remove_record(&self, _pid: u32) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
pub trait ControlHandler: Send + Sync + 'static {
    async fn handle(&self, request: ControlRequest) -> ControlResponse;
}

pub struct ControlServer;

impl ControlServer {
    pub async fn bind<H>(_socket_path: PathBuf, _handler: H) -> anyhow::Result<Self>
    where
        H: ControlHandler,
    {
        Ok(Self)
    }
}
