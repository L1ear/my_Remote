//! 跨平台操作系统原生网络接口变更监听器（零轮询事件驱动 + 物理出口指纹防误报）。
//!
//! - **Windows**：`NotifyIpInterfaceChange` + `CancelMibChangeNotify2`（回调线程仅置脏标记，零 IpHelper 重入风险）；
//! - **Linux**：`AF_NETLINK` / `NETLINK_ROUTE`（解析 `nlmsghdr` 白名单，仅响应 link/addr/route 变更）；
//! - **macOS**：`PF_ROUTE` 原始路由套接字（解析 `rt_msghdr` 过滤 `RTM_MISS`/`RTM_GET`/ARP 克隆路由等内核噪声）；
//! - 统一经过 **trailing-edge 防抖（250ms 静默窗，最长 1000ms 合并上限）+ 真实物理 IPv4 出口指纹比对**：
//!   仅当物理网卡列表、物理 IPv4 地址或物理默认网关真实变化时，才清理 DoH 缓存并广播递增代际号，
//!   彻底杜绝 `RTM_MISS`、虚拟网卡（Clash TUN / EasyTier TUN / Wintun / AWDL）或参数刷新引发的误报风暴。

use crate::nic_filter::{capture_physical_network_fingerprint, PhysicalNetworkFingerprint};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const DEBOUNCE_WINDOW: Duration = Duration::from_millis(250);
const MAX_COALESCE_WINDOW: Duration = Duration::from_millis(1000);

type FingerprintSampler = Arc<dyn Fn() -> PhysicalNetworkFingerprint + Send + Sync>;

#[derive(Default)]
struct DebounceState {
    dirty: bool,
    first_dirty_at: Option<Instant>,
    last_dirty_at: Option<Instant>,
}

struct WatcherShared {
    epoch: AtomicU64,
    stopped: AtomicBool,
    tx: watch::Sender<u64>,
    on_change: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    sampler: FingerprintSampler,
    debounce_mu: Mutex<DebounceState>,
    debounce_cv: Condvar,
}

impl WatcherShared {
    /// 轻量唤醒防抖工作线程（O(1)、无系统调用，可在 Windows 系统回调线程内安全调用）。
    fn signal_dirty(&self) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let mut state = self
            .debounce_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.dirty = true;
        state.first_dirty_at.get_or_insert(now);
        state.last_dirty_at = Some(now);
        self.debounce_cv.notify_one();
    }

    fn emit_verified_change(&self) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        crate::doh::invalidate_cached_clients();
        let _ = self.tx.send(next);
        if let Some(cb) = &self.on_change {
            cb(next);
        }
    }
}

fn spawn_debounce_worker(
    shared: Arc<WatcherShared>,
    initial_fp: PhysicalNetworkFingerprint,
    debounce_window: Duration,
    max_coalesce_window: Duration,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("net-watch-debounce".into())
        .spawn(move || {
            let mut last_fp = initial_fp;
            loop {
                {
                    let mut state = shared
                        .debounce_mu
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    while !state.dirty && !shared.stopped.load(Ordering::Acquire) {
                        state = shared
                            .debounce_cv
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    if shared.stopped.load(Ordering::Acquire) {
                        break;
                    }

                    let now = Instant::now();
                    let quiet_deadline = state.last_dirty_at.unwrap_or(now) + debounce_window;
                    let cap_deadline = state.first_dirty_at.unwrap_or(now) + max_coalesce_window;
                    let target = quiet_deadline.min(cap_deadline);
                    if let Some(wait) = target.checked_duration_since(now) {
                        if !wait.is_zero() {
                            let (guard, _) = shared
                                .debounce_cv
                                .wait_timeout(state, wait)
                                .unwrap_or_else(|e| e.into_inner());
                            drop(guard);
                            continue;
                        }
                    }

                    state.dirty = false;
                    state.first_dirty_at = None;
                    state.last_dirty_at = None;
                }

                if shared.stopped.load(Ordering::Acquire) {
                    break;
                }

                let next_fp = (shared.sampler)();
                if next_fp != last_fp {
                    tracing::debug!(
                        old_nics = ?last_fp.physical_v4_nics,
                        new_nics = ?next_fp.physical_v4_nics,
                        old_gws = ?last_fp.default_v4_gateways,
                        new_gws = ?next_fp.default_v4_gateways,
                        "检测到真实物理 IPv4 网络出口变化"
                    );
                    last_fp = next_fp;
                    shared.emit_verified_change();
                } else {
                    tracing::trace!("忽略未改变物理 IPv4 出口的 OS 网络事件");
                }
            }
        })
        .ok()
}

/// 跨平台 OS 网络接口/路由变更监听句柄；`Drop` 时优雅注销内核回调并关闭监听与防抖线程。
pub struct NetworkChangeWatcher {
    shared: Arc<WatcherShared>,
    rx: watch::Receiver<u64>,
    backend: PlatformWatcher,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl NetworkChangeWatcher {
    /// 启动操作系统级网络接口变更监听器。
    ///
    /// 若在受限沙箱环境下无法注册原生监听，仍返回有效句柄（仅降级为不主动推送，不阻断上层运行）。
    pub fn start(on_change: Option<Arc<dyn Fn(u64) + Send + Sync>>) -> Self {
        Self::start_internal(
            on_change,
            Arc::new(capture_physical_network_fingerprint),
            DEBOUNCE_WINDOW,
            MAX_COALESCE_WINDOW,
            true,
        )
    }

    fn start_internal(
        on_change: Option<Arc<dyn Fn(u64) + Send + Sync>>,
        sampler: FingerprintSampler,
        debounce_window: Duration,
        max_coalesce_window: Duration,
        start_platform_backend: bool,
    ) -> Self {
        let (tx, rx) = watch::channel(0u64);
        let shared = Arc::new(WatcherShared {
            epoch: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            tx,
            on_change,
            sampler,
            debounce_mu: Mutex::new(DebounceState::default()),
            debounce_cv: Condvar::new(),
        });
        let initial_fp = (shared.sampler)();
        let worker = spawn_debounce_worker(
            shared.clone(),
            initial_fp,
            debounce_window,
            max_coalesce_window,
        );
        let backend = if start_platform_backend {
            PlatformWatcher::start(shared.clone())
        } else {
            PlatformWatcher::inactive()
        };
        Self {
            shared,
            rx,
            backend,
            worker,
        }
    }

    /// 获取可克隆的 `watch::Receiver<u64>`，每次真实物理网络变更代际号严格递增。
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.rx.clone()
    }

    /// 当前已观测到的真实物理网络变更代际号。
    pub fn current_epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn simulate_os_event(&self) {
        self.shared.signal_dirty();
    }
}

impl Drop for NetworkChangeWatcher {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.debounce_cv.notify_all();
        // 先停止原生 OS 监听（Windows 上 CancelMibChangeNotify2 会等待在途回调返回）
        self.backend.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// ───────────────────────────── 内核消息白名单解码器（跨平台可单测） ─────────────────────────────

#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_VERSION: u8 = 5;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_ADD: u8 = 0x1;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_DELETE: u8 = 0x2;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_CHANGE: u8 = 0x3;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_NEWADDR: u8 = 0xc;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_DELADDR: u8 = 0xd;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_IFINFO: u8 = 0xe;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTM_IFINFO2: u8 = 0x12;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTF_HOST: i32 = 0x4;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTF_LLINFO: i32 = 0x400;
#[cfg(any(target_os = "macos", test))]
const MACOS_RTF_WASCLONED: i32 = 0x20000;

/// 判断 macOS `PF_ROUTE` 原始消息是否可能代表网卡/地址/网络路由变动。
///
/// 严格丢弃 `RTM_MISS`（如无 IPv6 路由时的 `2001:4860:4860::8888` 探测）、`RTM_GET`、
/// `RTM_LOSING`、`RTM_REDIRECT`、`RTM_NEWMADDR` 等查询/多播噪声，以及 ARP/主机克隆路由。
#[cfg(any(target_os = "macos", test))]
fn macos_route_packet_is_relevant(buf: &[u8]) -> bool {
    if buf.len() < 4 {
        return false;
    }
    let msglen = u16::from_ne_bytes([buf[0], buf[1]]) as usize;
    let version = buf[2];
    let msg_type = buf[3];
    if version != MACOS_RTM_VERSION || msglen < 4 {
        return false;
    }
    match msg_type {
        MACOS_RTM_NEWADDR | MACOS_RTM_DELADDR | MACOS_RTM_IFINFO | MACOS_RTM_IFINFO2 => true,
        MACOS_RTM_ADD | MACOS_RTM_DELETE | MACOS_RTM_CHANGE => {
            if buf.len() >= 12 {
                let flags = i32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]);
                (flags & (MACOS_RTF_HOST | MACOS_RTF_LLINFO | MACOS_RTF_WASCLONED)) == 0
            } else {
                true
            }
        }
        _ => false,
    }
}

#[cfg(any(target_os = "linux", test))]
const LINUX_RTM_NEWLINK: u16 = 16;
#[cfg(any(target_os = "linux", test))]
const LINUX_RTM_DELLINK: u16 = 17;
#[cfg(any(target_os = "linux", test))]
const LINUX_RTM_NEWADDR: u16 = 20;
#[cfg(any(target_os = "linux", test))]
const LINUX_RTM_DELADDR: u16 = 21;
#[cfg(any(target_os = "linux", test))]
const LINUX_RTM_NEWROUTE: u16 = 24;
#[cfg(any(target_os = "linux", test))]
const LINUX_RTM_DELROUTE: u16 = 25;

/// 遍历 Linux `AF_NETLINK` 批次中的 `nlmsghdr`，仅在包含 link/addr/route 变更消息时返回 `true`。
#[cfg(any(target_os = "linux", test))]
fn linux_netlink_batch_is_relevant(buf: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset + 16 <= buf.len() {
        let nlmsg_len = u32::from_ne_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]) as usize;
        let nlmsg_type = u16::from_ne_bytes([buf[offset + 4], buf[offset + 5]]);
        if nlmsg_len < 16 || offset + nlmsg_len > buf.len() {
            break;
        }
        if matches!(
            nlmsg_type,
            LINUX_RTM_NEWLINK
                | LINUX_RTM_DELLINK
                | LINUX_RTM_NEWADDR
                | LINUX_RTM_DELADDR
                | LINUX_RTM_NEWROUTE
                | LINUX_RTM_DELROUTE
        ) {
            return true;
        }
        let aligned = (nlmsg_len + 3) & !3;
        if aligned == 0 {
            break;
        }
        offset = offset.saturating_add(aligned);
    }
    false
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
    fn inactive() -> Self {
        Self {
            handle: std::ptr::null_mut(),
            ctx_ptr: std::ptr::null_mut(),
        }
    }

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
            // 仅通知后台防抖线程异步采样物理网卡指纹，避免在系统回调线程内调用 IpHelper API。
            let shared = &*(caller_context as *const WatcherShared);
            shared.signal_dirty();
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
            return Self::inactive();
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
    fn inactive() -> Self {
        Self { thread: None }
    }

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
                    let n =
                        unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
                    if n > 0 && linux_netlink_batch_is_relevant(&buf[..n as usize]) {
                        shared.signal_dirty();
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
    fn inactive() -> Self {
        Self { thread: None }
    }

    fn start(shared: Arc<WatcherShared>) -> Self {
        debug_assert_eq!(std::mem::offset_of!(libc::rt_msghdr, rtm_flags), 8);
        debug_assert_eq!(MACOS_RTM_VERSION as libc::c_int, libc::RTM_VERSION);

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
                    if n > 0 && macos_route_packet_is_relevant(&buf[..n as usize]) {
                        shared.signal_dirty();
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
    fn inactive() -> Self {
        Self
    }

    fn start(_shared: Arc<WatcherShared>) -> Self {
        Self
    }

    fn stop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn make_fp(ip: Option<Ipv4Addr>, gw: Option<Ipv4Addr>) -> PhysicalNetworkFingerprint {
        PhysicalNetworkFingerprint {
            physical_v4_nics: ip
                .map(|v| vec![(11, "en0".to_string(), v, gw.is_some())])
                .unwrap_or_default(),
            default_v4_gateways: gw.map(|g| vec![(11, g)]).unwrap_or_default(),
        }
    }

    fn make_macos_rt_msg(msg_type: u8, flags: i32) -> [u8; 12] {
        let mut buf = [0u8; 12];
        buf[0..2].copy_from_slice(&12u16.to_ne_bytes());
        buf[2] = MACOS_RTM_VERSION;
        buf[3] = msg_type;
        buf[8..12].copy_from_slice(&flags.to_ne_bytes());
        buf
    }

    fn make_netlink_msg(msg_type: u16) -> [u8; 16] {
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&16u32.to_ne_bytes());
        buf[4..6].copy_from_slice(&msg_type.to_ne_bytes());
        buf
    }

    #[test]
    fn macos_pf_route_filter_drops_rtm_miss_and_arp_clones() {
        // RTM_MISS (0x7) 是无 IPv6 路由时最常见的内核广播噪声，必须丢弃
        assert!(!macos_route_packet_is_relevant(&make_macos_rt_msg(0x7, 0)));
        // RTM_GET (0x4) / RTM_LOSING (0x5) / RTM_NEWMADDR (0xf) 也必须丢弃
        assert!(!macos_route_packet_is_relevant(&make_macos_rt_msg(0x4, 0)));
        assert!(!macos_route_packet_is_relevant(&make_macos_rt_msg(0x5, 0)));
        assert!(!macos_route_packet_is_relevant(&make_macos_rt_msg(0xf, 0)));
        // 主机 ARP / 克隆路由噪声必须丢弃
        assert!(!macos_route_packet_is_relevant(&make_macos_rt_msg(
            MACOS_RTM_ADD,
            MACOS_RTF_HOST
        )));
        assert!(!macos_route_packet_is_relevant(&make_macos_rt_msg(
            MACOS_RTM_DELETE,
            MACOS_RTF_WASCLONED
        )));
        assert!(!macos_route_packet_is_relevant(&make_macos_rt_msg(
            MACOS_RTM_CHANGE,
            MACOS_RTF_LLINFO
        )));
        // 真正的接口/地址/网络路由变动必须放行
        assert!(macos_route_packet_is_relevant(&make_macos_rt_msg(
            MACOS_RTM_NEWADDR,
            0
        )));
        assert!(macos_route_packet_is_relevant(&make_macos_rt_msg(
            MACOS_RTM_DELADDR,
            0
        )));
        assert!(macos_route_packet_is_relevant(&make_macos_rt_msg(
            MACOS_RTM_IFINFO,
            0
        )));
        assert!(macos_route_packet_is_relevant(&make_macos_rt_msg(
            MACOS_RTM_ADD,
            0x2 // RTF_GATEWAY
        )));
    }

    #[test]
    fn linux_netlink_filter_only_accepts_link_addr_route_changes() {
        assert!(!linux_netlink_batch_is_relevant(&make_netlink_msg(1))); // NLMSG_NOOP
        assert!(!linux_netlink_batch_is_relevant(&make_netlink_msg(28))); // RTM_NEWNEIGH
        assert!(linux_netlink_batch_is_relevant(&make_netlink_msg(
            LINUX_RTM_NEWADDR
        )));
        assert!(linux_netlink_batch_is_relevant(&make_netlink_msg(
            LINUX_RTM_DELROUTE
        )));
        let mut batch = Vec::new();
        batch.extend_from_slice(&make_netlink_msg(28));
        batch.extend_from_slice(&make_netlink_msg(LINUX_RTM_NEWLINK));
        assert!(linux_netlink_batch_is_relevant(&batch));
    }

    #[test]
    fn watcher_ignores_unchanged_fingerprint_and_coalesces_real_switches() {
        let state = Arc::new(Mutex::new(make_fp(
            Some(Ipv4Addr::new(192, 168, 1, 120)),
            Some(Ipv4Addr::new(192, 168, 1, 1)),
        )));
        let sampler_state = state.clone();
        let count = Arc::new(AtomicU64::new(0));
        let cb_count = count.clone();

        let watcher = NetworkChangeWatcher::start_internal(
            Some(Arc::new(move |_| {
                cb_count.fetch_add(1, Ordering::SeqCst);
            })),
            Arc::new(move || sampler_state.lock().unwrap().clone()),
            Duration::from_millis(30),
            Duration::from_millis(120),
            false,
        );
        let rx = watcher.subscribe();
        assert_eq!(*rx.borrow(), 0);

        let wait_for_epoch = |target: u64| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while (watcher.current_epoch() < target || count.load(Ordering::SeqCst) < target)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(watcher.current_epoch(), target);
            assert_eq!(count.load(Ordering::SeqCst), target);
        };

        // 1. 物理指纹未变时，重复内核事件不应触发任何 epoch 递增（杜绝误报风暴）
        watcher.simulate_os_event();
        watcher.simulate_os_event();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(watcher.current_epoch(), 0);
        assert_eq!(count.load(Ordering::SeqCst), 0);

        // 2. 真实物理 IP/网关切换且瞬间爆发多条内核通知：合并为单次通知
        *state.lock().unwrap() = make_fp(
            Some(Ipv4Addr::new(10, 0, 0, 55)),
            Some(Ipv4Addr::new(10, 0, 0, 1)),
        );
        watcher.simulate_os_event();
        watcher.simulate_os_event();
        watcher.simulate_os_event();
        wait_for_epoch(1);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(watcher.current_epoch(), 1);
        assert_eq!(*rx.borrow(), 1);
        assert_eq!(count.load(Ordering::SeqCst), 1);

        // 3. 断线（空指纹）-> 重连拿到相同 IP：应捕获两次真实跃迁
        *state.lock().unwrap() = make_fp(None, None);
        watcher.simulate_os_event();
        wait_for_epoch(2);

        *state.lock().unwrap() = make_fp(
            Some(Ipv4Addr::new(10, 0, 0, 55)),
            Some(Ipv4Addr::new(10, 0, 0, 1)),
        );
        watcher.simulate_os_event();
        wait_for_epoch(3);

        drop(watcher);
    }

    #[test]
    fn live_watcher_ignores_ipv6_route_miss_and_idle_kernel_noise() {
        let watcher = NetworkChangeWatcher::start(None);
        // 复现 EasyTier IPCollector::local_ipv6() 在无 IPv6 路由环境下触发内核 RTM_MISS 的场景
        if let Ok(sock) = std::net::UdpSocket::bind("[::]:0") {
            let _ = sock.connect("[2001:4860:4860::8888]:80");
        }
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            watcher.current_epoch(),
            0,
            "未发生物理网卡/网关切换时，内核路由 miss 或空闲噪声不得误触发网络切换"
        );
        drop(watcher);
    }
}
