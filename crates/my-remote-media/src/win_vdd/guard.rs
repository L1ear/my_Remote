//! RAII Parsec 虚拟显示器守卫 (`VirtualDisplayGuard`)
//!
//! 关键架构收口（Phase 1）：
//! - **零全局 `AtomicUsize` 静态变量**：完全移除旧 `ACTIVE_VDD_GUARD_COUNT` / `SESSION_EXCLUSIVE_OWNED_GUARD` /
//!   `DRIVER_RELOAD_IN_PROGRESS`；
//! - **单一拥有者**：所有 `VirtualDisplayGuard` 实例由 `HostDisplayCoordinator` 独占持有；
//!   拓扑还原由 `HostDisplayCoordinator` 在释放守卫前显式完成，守卫 `Drop` 仅负责停止 80ms 心跳线程、
//!   发送 `VDD_IOCTL_REMOVE` 并关闭设备句柄，绝不与外部拓扑或采集线程并发打架。

#[cfg(windows)]
mod imp {
    use crate::win_vdd::driver_io::{
        encode_remove_index_be, open_device_handle, vdd_io_control, VDD_IOCTL_ADD,
        VDD_IOCTL_REMOVE, VDD_IOCTL_UPDATE,
    };
    use anyhow::{bail, Context, Result};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};

    /// RAII 虚拟显示器守卫：挂载一块 Parsec 虚拟屏并持续 80ms 心跳保活，Drop 时安全拔除
    pub struct VirtualDisplayGuard {
        handle_raw: isize,
        display_index: u32,
        stop: Arc<AtomicBool>,
        alive: Arc<AtomicBool>,
        created_at: Instant,
        heartbeat: Option<JoinHandle<()>>,
    }

    impl VirtualDisplayGuard {
        /// 挂载一块 Parsec 虚拟显示器；当 `need_watchdog_warmup == true`（当前无其他已挂载守卫）时，
        /// 先预热排空 ParsecVDA mm.dll v0.45 100ms 内部看门狗，彻底杜绝 3.0 秒整 surprise-remove 竞态！
        pub fn plug_in(need_watchdog_warmup: bool) -> Result<Self> {
            let handle = open_device_handle()
                .context("未检测到已安装的 Parsec 虚拟显示器驱动 (Root\\Parsec\\VDA)")?;

            let _ = vdd_io_control(handle, VDD_IOCTL_UPDATE, &[]);

            let handle_raw = handle.0 as isize;
            let stop = Arc::new(AtomicBool::new(false));
            let alive = Arc::new(AtomicBool::new(true));

            struct PendingGuard {
                handle_raw: isize,
                stop: Arc<AtomicBool>,
                heartbeat: Option<JoinHandle<()>>,
                committed: bool,
            }
            impl Drop for PendingGuard {
                fn drop(&mut self) {
                    if !self.committed {
                        self.stop.store(true, Ordering::Release);
                        if let Some(join) = self.heartbeat.take() {
                            let _ = join.join();
                        }
                        let h = HANDLE(self.handle_raw as *mut c_void);
                        if !h.is_invalid() {
                            unsafe {
                                let _ = CloseHandle(h);
                            }
                        }
                    }
                }
            }

            let stop_bg = stop.clone();
            let alive_bg = alive.clone();
            let heartbeat = std::thread::Builder::new()
                .name("lucidesk-vdd-keepalive".to_string())
                .spawn(move || {
                    let h = HANDLE(handle_raw as *mut c_void);
                    let mut consecutive_fails = 0u32;
                    while !stop_bg.load(Ordering::Acquire) {
                        if vdd_io_control(h, VDD_IOCTL_UPDATE, &[]).is_some() {
                            consecutive_fails = 0;
                        } else {
                            consecutive_fails = consecutive_fails.saturating_add(1);
                            if consecutive_fails == 1 || consecutive_fails >= 5 {
                                tracing::warn!(
                                    "Parsec VDD 心跳保活 IOCTL 异常 (consecutive_fails={consecutive_fails})"
                                );
                            }
                            if consecutive_fails >= 5 {
                                alive_bg.store(false, Ordering::Release);
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(80));
                    }
                })
                .ok();

            let mut pending = PendingGuard {
                handle_raw,
                stop: stop.clone(),
                heartbeat,
                committed: false,
            };

            if need_watchdog_warmup {
                std::thread::sleep(Duration::from_millis(220));
            }

            let retry_deadline = Instant::now() + Duration::from_secs(7);
            let mut display_index: Option<u32> = None;
            let mut last_invalid: Option<u32> = None;
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                match vdd_io_control(handle, VDD_IOCTL_ADD, &[]) {
                    Some(idx) if idx <= 15 => {
                        display_index = Some(idx);
                        break;
                    }
                    Some(idx) => {
                        last_invalid = Some(idx);
                        if attempt >= 3 || Instant::now() >= retry_deadline {
                            break;
                        }
                        tracing::debug!(
                            "Parsec VDD 适配器初始化尚未就绪或返回无效槽位 (attempt={attempt}, index={idx})，短暂重试..."
                        );
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    None => {
                        if attempt >= 3 || Instant::now() >= retry_deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
            }
            let Some(display_index) = display_index else {
                if let Some(idx) = last_invalid {
                    bail!(
                        "Parsec VDD 返回无效虚拟显示器索引 ({idx})，请重试或重启主机以释放异常驱动状态"
                    );
                }
                bail!("调用 Parsec VDD 添加虚拟显示器失败");
            };
            let _ = vdd_io_control(handle, VDD_IOCTL_UPDATE, &[]);

            pending.committed = true;
            let heartbeat = pending.heartbeat.take();
            tracing::info!(
                "已动态挂载 Parsec 虚拟显示器 (index={})，由 HostDisplayCoordinator 统一托管生命周期",
                display_index
            );

            Ok(Self {
                handle_raw,
                display_index,
                stop,
                alive,
                created_at: Instant::now(),
                heartbeat,
            })
        }

        pub fn display_index(&self) -> u32 {
            self.display_index
        }

        pub fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }

        pub fn age(&self) -> Duration {
            self.created_at.elapsed()
        }
    }

    impl Drop for VirtualDisplayGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(join) = self.heartbeat.take() {
                let _ = join.join();
            }
            let handle = HANDLE(self.handle_raw as *mut c_void);
            if !handle.is_invalid() {
                let payload = encode_remove_index_be(self.display_index);
                let _ = vdd_io_control(handle, VDD_IOCTL_REMOVE, &payload);
                let _ = vdd_io_control(handle, VDD_IOCTL_UPDATE, &[]);
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
            tracing::info!("已自动卸载 Parsec 虚拟显示器 (index={})", self.display_index);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use anyhow::{bail, Result};
    use std::time::Duration;

    pub struct VirtualDisplayGuard;

    impl VirtualDisplayGuard {
        pub fn plug_in(_need_watchdog_warmup: bool) -> Result<Self> {
            bail!("当前平台不支持 Windows Parsec 虚拟显示器驱动")
        }

        pub fn display_index(&self) -> u32 {
            0
        }

        pub fn is_alive(&self) -> bool {
            false
        }

        pub fn age(&self) -> Duration {
            Duration::ZERO
        }
    }
}

pub use imp::VirtualDisplayGuard;
