//! 跨平台操作系统原生网络接口变更监听器（零轮询事件驱动）。
//!
//! - **Windows**：`NotifyIpInterfaceChange` + `CancelMibChangeNotify2`；
//! - **Linux**：`AF_NETLINK` / `NETLINK_ROUTE`（订阅 `RTMGRP_IPV4_IFADDR | RTMGRP_IPV4_ROUTE | RTMGRP_LINK`）；
//! - **macOS**：`PF_ROUTE` 原始路由套接字；
//! - 统一经过防抖合并（250ms 窗口），避免 Wi-Fi 切换/DHCP 续租瞬间触发风暴，
//!   并在变更时自动清理 DoH 绑定缓存及广播递增代际号。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const DEBOUNCE_WINDOW: Duration = Duration::from_millis(250);

struct WatcherShared {
    epoch: AtomicU64,
    stopped: AtomicBool,
    tx: watch::Sender<u64>,
    last_emit: Mutex<Option<Instant>>,
    on_change: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

impl WatcherShared {
    fn emit_change(&self) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        {
            let mut guard = self.last_emit.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if guard.is_some_and(|prev| now.duration_since(prev) < DEBOUNCE_WINDOW) {
                return;
            }
            *guard = Some(now);
        }

        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        crate::doh::invalidate_cached_clients();
        let _ = self.tx.send(next);
        if let Some(cb) = &self.on_change {
            cb(next);
        }
    }
}

/// 跨平台 OS 网络接口/路由变更监听句柄；`Drop` 时优雅注销内核回调或关闭监听线程。
pub struct NetworkChangeWatcher {
    shared: Arc<WatcherShared>,
    rx: watch::Receiver<u64>,
    backend: PlatformWatcher,
}

impl NetworkChangeWatcher {
    /// 启动操作系统级网络接口变更监听器。
    ///
    /// 若在受限沙箱环境下无法注册原生监听，仍返回有效句柄（仅降级为不主动推送，不阻断上层运行）。
    pub fn start(on_change: Option<Arc<dyn Fn(u64) + Send + Sync>>) -> Self {
        let (tx, rx) = watch::channel(0u64);
        let shared = Arc::new(WatcherShared {
            epoch: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            tx,
            last_emit: Mutex::new(None),
            on_change,
        });
        let backend = PlatformWatcher::start(shared.clone());
        Self {
            shared,
            rx,
            backend,
        }
    }

    /// 获取可克隆的 `watch::Receiver<u64>`，每次网络变更代际号严格递增。
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.rx.clone()
    }

    /// 当前已观测到的网络变更代际号。
    pub fn current_epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn simulate_os_event(&self) {
        self.shared.emit_change();
    }
}

impl Drop for NetworkChangeWatcher {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.backend.stop();
    }
}

// ───────────────────────────── Windows: NotifyIpInterfaceChange ─────────────────────────────

#[cfg(windows)]
struct PlatformWatcher {
    handle: windows_sys::Win32::Foundation::HANDLE,
    ctx_ptr: *mut WatcherShared,
}

#[cfg(windows)]
unsafe impl Send for PlatformWatcher {}
#[cfg(windows)]
unsafe impl Sync for PlatformWatcher {}

#[cfg(windows)]
impl PlatformWatcher {
    fn start(shared: Arc<WatcherShared>) -> Self {
        use windows_sys::Win32::Foundation::NO_ERROR;
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            NotifyIpInterfaceChange, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
        };
        use windows_sys::Win32::Networking::WinSock::AF_INET;

        unsafe extern "system" fn callback(
            caller_context: *const core::ffi::c_void,
            _row: *const MIB_IPINTERFACE_ROW,
            _notification_type: MIB_NOTIFICATION_TYPE,
        ) {
            if caller_context.is_null() {
                return;
            }
            let shared = &*(caller_context as *const WatcherShared);
            shared.emit_change();
        }

        let ctx_ptr = Arc::into_raw(shared) as *mut WatcherShared;
        let mut handle: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
        let ret = unsafe {
            NotifyIpInterfaceChange(
                AF_INET,
                Some(callback),
                ctx_ptr as *const core::ffi::c_void,
                0, // initialNotification = FALSE
                &mut handle,
            )
        };
        if ret != NO_ERROR || handle.is_null() {
            tracing::debug!(
                code = ret,
                "Windows NotifyIpInterfaceChange 注册失败，降级为无事件监听"
            );
            unsafe {
                let _ = Arc::from_raw(ctx_ptr);
            }
            return Self {
                handle: std::ptr::null_mut(),
                ctx_ptr: std::ptr::null_mut(),
            };
        }

        Self { handle, ctx_ptr }
    }

    fn stop(&mut self) {
        use windows_sys::Win32::NetworkManagement::IpHelper::CancelMibChangeNotify2;
        if !self.handle.is_null() {
            // CancelMibChangeNotify2 会等待正在执行的系统回调返回，随后释放 Arc 引用完全安全
            unsafe {
                let _ = CancelMibChangeNotify2(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            unsafe {
                let _ = Arc::from_raw(self.ctx_ptr);
            }
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

// ───────────────────────────── Linux: AF_NETLINK (NETLINK_ROUTE) ─────────────────────────────

#[cfg(target_os = "linux")]
struct PlatformWatcher {
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl PlatformWatcher {
    fn start(shared: Arc<WatcherShared>) -> Self {
        let thread = std::thread::Builder::new()
            .name("net-watch-netlink".into())
            .spawn(move || {
                let fd = unsafe {
                    libc::socket(
                        libc::AF_NETLINK,
                        libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                        libc::NETLINK_ROUTE,
                    )
                };
                if fd < 0 {
                    tracing::debug!("Linux AF_NETLINK socket 创建失败，跳过原生网络变更监听");
                    return;
                }
                let tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 300_000,
                };
                unsafe {
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_RCVTIMEO,
                        (&tv as *const libc::timeval).cast(),
                        std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                    );
                }
                let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
                addr.nl_family = libc::AF_NETLINK as u16;
                addr.nl_groups =
                    (libc::RTMGRP_LINK | libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV4_ROUTE) as u32;
                let bind_res = unsafe {
                    libc::bind(
                        fd,
                        (&addr as *const libc::sockaddr_nl).cast(),
                        std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                    )
                };
                if bind_res < 0 {
                    unsafe { libc::close(fd) };
                    return;
                }

                let mut buf = [0u8; 4096];
                while !shared.stopped.load(Ordering::Acquire) {
                    let n = unsafe {
                        libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0)
                    };
                    if n > 0 {
                        shared.emit_change();
                    }
                }
                unsafe { libc::close(fd) };
            })
            .ok();
        Self { thread }
    }

    fn stop(&mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

// ───────────────────────────── macOS: PF_ROUTE ─────────────────────────────

#[cfg(target_os = "macos")]
struct PlatformWatcher {
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
impl PlatformWatcher {
    fn start(shared: Arc<WatcherShared>) -> Self {
        let thread = std::thread::Builder::new()
            .name("net-watch-route".into())
            .spawn(move || {
                let fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
                if fd < 0 {
                    tracing::debug!("macOS PF_ROUTE socket 创建失败，跳过原生网络变更监听");
                    return;
                }
                let tv = libc::timeval {
                    tv_sec: 0,
                    tv_usec: 300_000,
                };
                unsafe {
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_RCVTIMEO,
                        (&tv as *const libc::timeval).cast(),
                        std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                    );
                }

                let mut buf = [0u8; 2048];
                while !shared.stopped.load(Ordering::Acquire) {
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n > 0 {
                        shared.emit_change();
                    }
                }
                unsafe { libc::close(fd) };
            })
            .ok();
        Self { thread }
    }

    fn stop(&mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

// ───────────────────────────── Fallback (Android / other) ─────────────────────────────

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
struct PlatformWatcher;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
impl PlatformWatcher {
    fn start(_shared: Arc<WatcherShared>) -> Self {
        Self
    }

    fn stop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_change_watcher_starts_debounces_and_drops_cleanly() {
        let count = Arc::new(AtomicU64::new(0));
        let cb_count = count.clone();
        let watcher = NetworkChangeWatcher::start(Some(Arc::new(move |_| {
            cb_count.fetch_add(1, Ordering::SeqCst);
        })));
        let rx = watcher.subscribe();
        assert_eq!(*rx.borrow(), 0);

        // 连续爆发多次内核回调应被 250ms 窗口合并为单次通知
        watcher.simulate_os_event();
        watcher.simulate_os_event();
        watcher.simulate_os_event();
        assert_eq!(watcher.current_epoch(), 1);
        assert_eq!(*rx.borrow(), 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);

        drop(watcher);
    }
}
