//! 守护服务与被控助手状态 IPC 写入器
//!
//! 解决历史 `worker_status.json` 竞态 Bug：
//! 过去 `hb_task`（3s 定时读盘-修改-写盘）与 `on_event` 回调并发写同一文件，可能复活已断开的
//! `under_control_client` 或覆盖刚接入的客户端。现由 `WorkerStatusWriter` 持有内存唯一权威状态，
//! 经互斥锁序列化后通过 `write_atomic_preserving_acl` 原子落盘，彻底消灭 RMW 竞态。

use crate::config::{AppConfig, ServiceLiveStatus, WorkerLiveStatus};
use crate::host_session::HostStatusEvent;
use my_remote_common::atomic_file::{write_atomic_preserving_acl, AtomicWriteOptions};
use std::path::PathBuf;
use std::sync::Mutex;

use super::now_unix_secs;

/// 原子写入 `service_status.json` 并在 Unix 上确保普通桌面用户可读 (`0o644`)。
pub(crate) fn write_service_status(status: &ServiceLiveStatus) {
    status.save();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            AppConfig::service_status_path(),
            std::fs::Permissions::from_mode(0o644),
        );
    }
}

/// 单一拥有者的被控助手实时状态写入器（零磁盘读-改-写竞态）
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct WorkerStatusWriter {
    path: PathBuf,
    bind_str: String,
    state: Mutex<WorkerLiveStatus>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl WorkerStatusWriter {
    pub(crate) fn new_default(bind_str: String) -> Self {
        Self::with_path(AppConfig::service_worker_status_path(), bind_str)
    }

    pub(crate) fn with_path(path: PathBuf, bind_str: String) -> Self {
        let initial = WorkerLiveStatus {
            updated_unix_secs: now_unix_secs(),
            listening_addr: Some(bind_str.clone()),
            ..Default::default()
        };
        Self {
            path,
            bind_str,
            state: Mutex::new(initial),
        }
    }

    fn persist_locked(&self, st: &WorkerLiveStatus) {
        if let Ok(json) = serde_json::to_string(st) {
            if let Err(e) = write_atomic_preserving_acl(
                &self.path,
                json.as_bytes(),
                AtomicWriteOptions::status_public(),
            ) {
                tracing::debug!(
                    "原子写入 worker 状态文件失败 ({}): {e:#}",
                    self.path.display()
                );
            }
        }
    }

    pub(crate) fn apply_host_event(&self, ev: HostStatusEvent) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.updated_unix_secs = now_unix_secs();
        st.last_error = None;
        match ev {
            HostStatusEvent::Listening(_) => {
                st.listening_addr = Some(self.bind_str.clone());
            }
            HostStatusEvent::ClientConnected {
                peer_addr,
                client_name,
                ..
            } => {
                st.listening_addr = Some(self.bind_str.clone());
                st.under_control_client = Some(client_name);
                st.under_control_peer = Some(peer_addr.to_string());
            }
            HostStatusEvent::ClientDisconnected { .. } => {
                st.listening_addr = Some(self.bind_str.clone());
                st.under_control_client = None;
                st.under_control_peer = None;
            }
            HostStatusEvent::Stopped => {
                st.listening_addr = None;
                st.under_control_client = None;
                st.under_control_peer = None;
            }
        }
        self.persist_locked(&st);
    }

    pub(crate) fn heartbeat(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.updated_unix_secs = now_unix_secs();
        if st.listening_addr.is_none() {
            st.listening_addr = Some(self.bind_str.clone());
        }
        self.persist_locked(&st);
    }

    pub(crate) fn record_error(&self, err: String) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.updated_unix_secs = now_unix_secs();
        st.listening_addr = None;
        st.under_control_client = None;
        st.under_control_peer = None;
        st.last_error = Some(err);
        self.persist_locked(&st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_common::atomic_file::read_to_string_atomic;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn worker_status_writer_heartbeat_preserves_event_transitions_without_rmw_race() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker_status.json");
        let writer = WorkerStatusWriter::with_path(path.clone(), "10.126.126.2:21180".to_string());

        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 126, 126, 3)), 55123);
        writer.apply_host_event(HostStatusEvent::ClientConnected {
            peer_addr: peer,
            client_name: "MacBook-Pro".to_string(),
            desktop_size: (2560, 1440),
        });
        writer.heartbeat();

        let text = read_to_string_atomic(&path).unwrap().unwrap();
        let parsed: WorkerLiveStatus = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.under_control_client.as_deref(), Some("MacBook-Pro"));
        assert_eq!(parsed.listening_addr.as_deref(), Some("10.126.126.2:21180"));

        writer.apply_host_event(HostStatusEvent::ClientDisconnected {
            peer_addr: peer,
            reason: None,
        });
        writer.heartbeat();

        let text2 = read_to_string_atomic(&path).unwrap().unwrap();
        let parsed2: WorkerLiveStatus = serde_json::from_str(&text2).unwrap();
        assert!(parsed2.under_control_client.is_none());
        assert!(parsed2.under_control_peer.is_none());
        assert_eq!(parsed2.listening_addr.as_deref(), Some("10.126.126.2:21180"));
    }
}
