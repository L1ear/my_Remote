//! Windows 虚拟显示器驱动控制（Parsec Virtual Display Driver / WDDM IddCx）：
//!
//! 1. **无头 / 物理关屏自动兜底**：解决远端 Windows 主机物理关闭显示器（尤其 DP 断开 HPD）、合盖或无头主机无任何物理输出时 DXGI 无法采集而黑屏的问题；
//! 2. **远控会话主动虚拟屏（对标 UU 远程）**：支持会话中一键「仅使用虚拟屏」（独占干净 SDR 虚拟主屏、屏蔽物理屏/旧屏、断开自动还原 CCD 原始拓扑）
//!    与「+ 新建虚拟扩展副屏」（动态加屏并实时推送至顶部多屏标签栏，支持独立开窗）；
//! 3. **安全零残留**：通过 `SetupDi*` + `CreateFileW` + `DeviceIoControl` 直接驱动微软 WHQL 签名的 `Root\Parsec\VDA`，
//!    `VirtualDisplayGuard` 持有 80ms 心跳保活，会话结束或异常退出时自动安全卸载，绝不残留幽灵副屏。

/// 单次远控会话最多主动挂载的虚拟显示器数量（1 块独占主屏 + 2 块副屏，或 3 块扩展副屏）
pub const MAX_SESSION_VIRTUAL_DISPLAYS: u32 = 3;

/// Parsec 官方 WHQL 签名虚拟显示器驱动直链与 SHA-256 校验值
pub const PARSEC_VDD_DOWNLOAD_URL: &str = "https://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe";
pub const PARSEC_VDD_EXPECTED_SHA256: &str =
    "e23332448fdaf5aa017cb308db5ef6855fac526a7ded05d80c039404126d5362";

#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_ADD: u32 = 0x0022_E004;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_REMOVE: u32 = 0x0022_A008;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_UPDATE: u32 = 0x0022_A00C;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_VERSION: u32 = 0x0022_E010;

/// 跨平台虚拟显示器驱动状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualDisplayDriverStatus {
    /// 非 Windows 平台
    Unsupported,
    /// 尚未安装或设备接口不可用
    NotInstalled,
    /// 驱动已就绪并响应 IOCTL 版本探测
    Ready { minor_version: u32 },
}

impl VirtualDisplayDriverStatus {
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// 按 `parsec-vdd.h` 约定编码 `VDD_IOCTL_REMOVE` 的 16-bit 大端索引负载
#[inline]
pub fn encode_remove_index_be(display_index: u32) -> [u8; 2] {
    (display_index as u16).to_be_bytes()
}

#[cfg(windows)]
mod imp {
    use super::{
        encode_remove_index_be, VirtualDisplayDriverStatus, MAX_SESSION_VIRTUAL_DISPLAYS,
        VDD_IOCTL_ADD, VDD_IOCTL_REMOVE, VDD_IOCTL_UPDATE, VDD_IOCTL_VERSION,
    };
    use anyhow::{bail, Context, Result};
    use my_remote_proto::{RemoteVirtualDisplayState, VirtualDisplayMode};
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
        SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
        SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    };
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        SetDisplayConfig, DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, SDC_ALLOW_CHANGES,
        SDC_APPLY, SDC_TOPOLOGY_EXTEND, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
        FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Threading::CreateEventW;
    use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResultEx, OVERLAPPED};

    /// Parsec Virtual Display Adapter 设备接口 GUID: `{00b41627-04c4-429e-a26e-0265cf50c8fa}`
    const VDD_ADAPTER_GUID: GUID = GUID::from_values(
        0x00b4_1627,
        0x04c4,
        0x429e,
        [0xa2, 0x6e, 0x02, 0x65, 0xcf, 0x50, 0xc8, 0xfa],
    );

    const GENERIC_READ_ACCESS: u32 = 0x8000_0000;
    const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;

    fn open_device_handle() -> Option<HANDLE> {
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                Some(&VDD_ADAPTER_GUID),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
            .ok()?;

            let mut found = None;
            let mut iface_index = 0u32;
            loop {
                let mut iface_data = SP_DEVICE_INTERFACE_DATA {
                    cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInterfaces(
                    dev_info,
                    None,
                    &VDD_ADAPTER_GUID,
                    iface_index,
                    &mut iface_data,
                )
                .is_err()
                {
                    break;
                }
                iface_index += 1;

                let mut required_size = 0u32;
                let _ = SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &iface_data,
                    None,
                    0,
                    Some(&mut required_size),
                    None,
                );
                if required_size < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
                    continue;
                }

                // 4-byte 对齐分配，满足 SP_DEVICE_INTERFACE_DETAIL_DATA_W 的内存对齐要求
                let words = (required_size as usize).div_ceil(size_of::<u32>());
                let mut raw_buf = vec![0u32; words];
                let detail_ptr = raw_buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
                (*detail_ptr).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;

                if SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &iface_data,
                    Some(detail_ptr),
                    required_size,
                    None,
                    None,
                )
                .is_err()
                {
                    continue;
                }

                let path_ptr = std::ptr::addr_of!((*detail_ptr).DevicePath).cast::<u16>();
                if let Ok(handle) = CreateFileW(
                    PCWSTR(path_ptr),
                    GENERIC_READ_ACCESS | GENERIC_WRITE_ACCESS,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | FILE_FLAG_NO_BUFFERING
                        | FILE_FLAG_OVERLAPPED
                        | FILE_FLAG_WRITE_THROUGH,
                    None,
                ) {
                    if !handle.is_invalid() {
                        found = Some(handle);
                        break;
                    }
                }
            }

            let _ = SetupDiDestroyDeviceInfoList(dev_info);
            found
        }
    }

    fn vdd_io_control(handle: HANDLE, code: u32, payload: &[u8]) -> Option<u32> {
        if handle.is_invalid() {
            return None;
        }
        unsafe {
            let mut in_buf = [0u8; 32];
            let copy_len = payload.len().min(in_buf.len());
            in_buf[..copy_len].copy_from_slice(&payload[..copy_len]);

            let mut out_buf: u32 = 0;
            let event = CreateEventW(None, true, false, PCWSTR::null()).ok()?;
            let mut overlapped = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };

            let _ = DeviceIoControl(
                handle,
                code,
                Some(in_buf.as_ptr().cast::<c_void>()),
                in_buf.len() as u32,
                Some((&mut out_buf as *mut u32).cast::<c_void>()),
                size_of::<u32>() as u32,
                None,
                Some(&mut overlapped),
            );

            let mut transferred = 0u32;
            let ok = GetOverlappedResultEx(handle, &overlapped, &mut transferred, 5000, false)
                .is_ok();
            let _ = CloseHandle(event);
            ok.then_some(out_buf)
        }
    }

    pub fn query_driver_status() -> VirtualDisplayDriverStatus {
        let Some(handle) = open_device_handle() else {
            return VirtualDisplayDriverStatus::NotInstalled;
        };
        let ver = vdd_io_control(handle, VDD_IOCTL_VERSION, &[]);
        unsafe {
            let _ = CloseHandle(handle);
        }
        match ver {
            Some(minor) if minor != u32::MAX => VirtualDisplayDriverStatus::Ready {
                minor_version: minor,
            },
            _ => VirtualDisplayDriverStatus::NotInstalled,
        }
    }

    /// RAII 虚拟显示器守卫：挂载一块 Parsec 虚拟屏并持续心跳保活，Drop 时自动安全拔除
    pub struct VirtualDisplayGuard {
        handle_raw: isize,
        display_index: u32,
        stop: Arc<AtomicBool>,
        heartbeat: Option<JoinHandle<()>>,
    }

    impl VirtualDisplayGuard {
        pub fn plug_in() -> Result<Self> {
            let handle = open_device_handle()
                .context("未检测到已安装的 Parsec 虚拟显示器驱动 (Root\\Parsec\\VDA)")?;
            let Some(display_index) = vdd_io_control(handle, VDD_IOCTL_ADD, &[]) else {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                bail!("调用 Parsec VDD 添加虚拟显示器失败");
            };
            if display_index > 15 {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                bail!("Parsec VDD 返回无效虚拟显示器索引 ({display_index})");
            }
            let _ = vdd_io_control(handle, VDD_IOCTL_UPDATE, &[]);

            let handle_raw = handle.0 as isize;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = stop.clone();
            let heartbeat = std::thread::Builder::new()
                .name("lucidesk-vdd-keepalive".to_string())
                .spawn(move || {
                    let h = HANDLE(handle_raw as *mut c_void);
                    while !stop_bg.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(80));
                        if stop_bg.load(Ordering::Relaxed) {
                            break;
                        }
                        let _ = vdd_io_control(h, VDD_IOCTL_UPDATE, &[]);
                    }
                })
                .ok();

            tracing::info!(
                "已动态挂载 Parsec 虚拟显示器 (index={})，会话结束将自动卸载",
                display_index
            );

            Ok(Self {
                handle_raw,
                display_index,
                stop,
                heartbeat,
            })
        }

        pub fn display_index(&self) -> u32 {
            self.display_index
        }
    }

    impl Drop for VirtualDisplayGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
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

    const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
    const MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;

    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    struct TargetKey {
        adapter_low: u32,
        adapter_high: i32,
        target_id: u32,
    }

    impl TargetKey {
        fn from_luid(luid: LUID, target_id: u32) -> Self {
            Self {
                adapter_low: luid.LowPart,
                adapter_high: luid.HighPart,
                target_id,
            }
        }
    }

    struct SavedDisplayTopology {
        paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    fn utf16_z_to_string(slice: &[u16]) -> String {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len])
    }

    fn query_ccd(
        flags: windows::Win32::Devices::Display::QUERY_DISPLAY_CONFIG_FLAGS,
    ) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
        unsafe {
            let mut path_count = 0u32;
            let mut mode_count = 0u32;
            let err = GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count);
            anyhow::ensure!(
                err.0 == 0,
                "GetDisplayConfigBufferSizes 失败 (code={})",
                err.0
            );
            if path_count == 0 {
                return Ok((Vec::new(), Vec::new()));
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
            let err = QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            );
            anyhow::ensure!(err.0 == 0, "QueryDisplayConfig 失败 (code={})", err.0);
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            Ok((paths, modes))
        }
    }

    fn is_parsec_adapter(adapter_id: LUID) -> bool {
        unsafe {
            let mut info = DISPLAYCONFIG_ADAPTER_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                    size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
                    adapterId: adapter_id,
                    id: 0,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                return false;
            }
            let path = utf16_z_to_string(&info.adapterDevicePath).to_ascii_lowercase();
            path.contains("parsec") || path.contains("vda") && path.contains("root#parsec")
        }
    }

    fn is_parsec_target(adapter_id: LUID, target_id: u32) -> bool {
        if is_parsec_adapter(adapter_id) {
            return true;
        }
        unsafe {
            let mut info = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: adapter_id,
                    id: target_id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                return false;
            }
            let friendly = utf16_z_to_string(&info.monitorFriendlyDeviceName).to_ascii_lowercase();
            let dev_path = utf16_z_to_string(&info.monitorDevicePath).to_ascii_lowercase();
            friendly.contains("parsec") || dev_path.contains("parsec") || dev_path.contains("pscdd")
        }
    }

    fn list_available_parsec_targets() -> HashSet<TargetKey> {
        let mut set = HashSet::new();
        let Ok((paths, _)) = query_ccd(QDC_ALL_PATHS) else {
            return set;
        };
        for p in &paths {
            if p.targetInfo.targetAvailable.as_bool()
                && is_parsec_target(p.targetInfo.adapterId, p.targetInfo.id)
            {
                set.insert(TargetKey::from_luid(p.targetInfo.adapterId, p.targetInfo.id));
            }
        }
        set
    }

    fn count_active_non_parsec_paths() -> usize {
        let Ok((paths, _)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return 0;
        };
        paths
            .iter()
            .filter(|p| !is_parsec_target(p.targetInfo.adapterId, p.targetInfo.id))
            .count()
    }

    /// 统计当前具有独立桌面坐标区域的活动显示器数量（复制/镜像屏合并为 1 块，扩展屏按实际数量统计）
    fn count_active_unique_desktops() -> usize {
        let Ok((paths, modes)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return 0;
        };
        let mut origins: HashSet<(i32, i32)> = HashSet::new();
        for p in &paths {
            let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx as usize };
            if let Some(m) = modes.get(idx) {
                if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    let pos = unsafe { m.Anonymous.sourceMode.position };
                    origins.insert((pos.x, pos.y));
                }
            }
        }
        origins.len()
    }

    fn pick_path_for_target(target: TargetKey) -> Option<DISPLAYCONFIG_PATH_INFO> {
        let (paths, _) = query_ccd(QDC_ALL_PATHS).ok()?;
        let mut best: Option<DISPLAYCONFIG_PATH_INFO> = None;
        for p in paths {
            if TargetKey::from_luid(p.targetInfo.adapterId, p.targetInfo.id) != target {
                continue;
            }
            if !p.targetInfo.targetAvailable.as_bool() {
                continue;
            }
            let is_active = (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0;
            let better = match best {
                None => true,
                Some(prev) => {
                    let prev_active = (prev.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0;
                    (is_active && !prev_active)
                        || (is_active == prev_active && p.sourceInfo.id < prev.sourceInfo.id)
                }
            };
            if better {
                best = Some(p);
            }
        }
        best
    }

    fn apply_single_exclusive_path(mut path: DISPLAYCONFIG_PATH_INFO) -> Result<()> {
        path.flags = DISPLAYCONFIG_PATH_ACTIVE;
        path.sourceInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
        path.targetInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
        let paths = [path];
        // 严禁传 SDC_SAVE_TO_DATABASE：仅内存中临时切换拓扑，断电/异常重启自动回归原物理显示器！
        let status = unsafe {
            SetDisplayConfig(
                Some(&paths),
                None,
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        anyhow::ensure!(
            status == 0,
            "SetDisplayConfig 切换独占虚拟屏失败 (code={status})"
        );
        Ok(())
    }

    fn restore_ccd_topology(saved: &SavedDisplayTopology) -> Result<()> {
        if saved.paths.is_empty() {
            return Ok(());
        }
        let status = unsafe {
            SetDisplayConfig(
                Some(&saved.paths),
                Some(&saved.modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if status == 0 {
            return Ok(());
        }
        // 兜底：若模式索引已变化，清空 modeInfoIdx 允许 Windows 自动协商原始路径的合法模式
        let mut relaxed = saved.paths.clone();
        for p in &mut relaxed {
            p.flags |= DISPLAYCONFIG_PATH_ACTIVE;
            p.sourceInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
            p.targetInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
        }
        let status2 = unsafe {
            SetDisplayConfig(
                Some(&relaxed),
                None,
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
            )
        };
        if status2 == 0 {
            return Ok(());
        }
        // 最终兜底：切回系统默认扩展拓扑
        let status3 = unsafe {
            SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES)
        };
        anyhow::ensure!(
            status3 == 0,
            "恢复原始显示器拓扑失败 (codes={status}/{status2}/{status3})"
        );
        Ok(())
    }

    fn ensure_extend_topology() {
        unsafe {
            let _ = SetDisplayConfig(
                None,
                None,
                SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES,
            );
        }
    }

    /// 单个远控会话的虚拟显示器生命周期控制器（支持独占虚拟主屏、动态扩展虚拟副屏与断连自动还原）
    pub struct VirtualDisplaySessionController {
        guards: Vec<VirtualDisplayGuard>,
        exclusive_mode: bool,
        saved_topology: Option<SavedDisplayTopology>,
        driver_installing: bool,
        last_notice: Option<String>,
    }

    impl VirtualDisplaySessionController {
        pub fn new() -> Self {
            Self {
                guards: Vec::new(),
                exclusive_mode: false,
                saved_topology: None,
                driver_installing: false,
                last_notice: None,
            }
        }

        pub fn set_installing(&mut self, installing: bool, notice: Option<String>) {
            self.driver_installing = installing;
            if notice.is_some() {
                self.last_notice = notice;
            }
        }

        pub fn set_notice(&mut self, notice: Option<String>) {
            self.last_notice = notice;
        }

        pub fn snapshot(
            &self,
            auto_fallback_active: bool,
            primary_is_hdr: bool,
        ) -> RemoteVirtualDisplayState {
            let status = query_driver_status();
            let (driver_ready, driver_version) = match status {
                VirtualDisplayDriverStatus::Ready { minor_version } => {
                    (true, Some(format!("v0.{minor_version}")))
                }
                _ => (false, None),
            };
            let mode = if self.exclusive_mode {
                VirtualDisplayMode::Exclusive
            } else if !self.guards.is_empty() {
                VirtualDisplayMode::Extended
            } else if auto_fallback_active {
                VirtualDisplayMode::AutoFallback
            } else {
                VirtualDisplayMode::Off
            };
            let virtual_count = if !self.guards.is_empty() {
                self.guards.len() as u32
            } else if auto_fallback_active {
                1
            } else {
                0
            };
            RemoteVirtualDisplayState {
                supported: true,
                driver_ready,
                driver_installing: self.driver_installing,
                driver_version,
                mode,
                virtual_count,
                max_virtual_displays: MAX_SESSION_VIRTUAL_DISPLAYS,
                can_install_driver: true,
                primary_is_hdr,
                last_notice: self.last_notice.clone(),
            }
        }

        pub fn enable_exclusive(&mut self, auto_fallback_active: bool) -> Result<()> {
            if !query_driver_status().is_ready() {
                let msg = "远端尚未安装虚拟显示器驱动，请先点击一键安装";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            }
            if self.exclusive_mode {
                self.last_notice = Some("当前已处于「仅使用虚拟屏」模式".to_string());
                return Ok(());
            }

            let non_parsec_active = count_active_non_parsec_paths();
            if auto_fallback_active && non_parsec_active == 0 && self.guards.is_empty() {
                self.last_notice = Some("当前已处于无头虚拟屏兜底模式（无活动物理屏）".to_string());
                return Ok(());
            }

            // 快照当前活动物理屏拓扑，供关闭虚拟屏或断开连接时精确还原
            let saved_before = if self.saved_topology.is_none() && non_parsec_active > 0 {
                query_ccd(QDC_ONLY_ACTIVE_PATHS)
                    .ok()
                    .filter(|(p, _)| !p.is_empty())
                    .map(|(paths, modes)| SavedDisplayTopology { paths, modes })
            } else {
                None
            };

            let before_targets = list_available_parsec_targets();
            let plugged_new = if self.guards.is_empty() {
                let guard = VirtualDisplayGuard::plug_in()?;
                self.guards.push(guard);
                true
            } else {
                false
            };

            // 等待 Windows PnP 与 CCD 识别出新的 Parsec 虚拟显示目标
            let deadline = Instant::now() + Duration::from_millis(2800);
            let mut chosen_target: Option<TargetKey> = None;
            while Instant::now() < deadline {
                let cur_targets = list_available_parsec_targets();
                if let Some(&new_t) = cur_targets.difference(&before_targets).next() {
                    chosen_target = Some(new_t);
                    break;
                }
                if !plugged_new {
                    if let Some(&existing) = cur_targets.iter().next() {
                        chosen_target = Some(existing);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            if chosen_target.is_none() {
                chosen_target = list_available_parsec_targets().into_iter().next();
            }

            let Some(target) = chosen_target else {
                if plugged_new {
                    let _ = self.guards.pop();
                }
                let msg = "已挂载虚拟屏但未检测到 Parsec 显示路径，请重试";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            };

            let Some(path) = pick_path_for_target(target) else {
                if plugged_new {
                    let _ = self.guards.pop();
                }
                let msg = "未找到可用的 Parsec 虚拟屏输出路径";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            };

            if let Err(e) = apply_single_exclusive_path(path) {
                if plugged_new {
                    let _ = self.guards.pop();
                }
                self.last_notice = Some(format!("切换「仅使用虚拟屏」失败: {e:#}"));
                return Err(e);
            }

            // 等待 Windows 完成主屏切换并就绪
            let settle_deadline = Instant::now() + Duration::from_millis(2200);
            while Instant::now() < settle_deadline {
                if count_active_unique_desktops() >= 1 && count_active_non_parsec_paths() == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            std::thread::sleep(Duration::from_millis(120));

            if self.saved_topology.is_none() {
                self.saved_topology = saved_before;
            }
            self.exclusive_mode = true;
            self.last_notice = Some(
                "已切入「仅使用虚拟屏」（标准 SDR 画面，原显示器已暂时屏蔽，断开自动恢复）"
                    .to_string(),
            );
            tracing::info!("已切换至独占 Parsec 虚拟主屏模式 (guards={})", self.guards.len());
            Ok(())
        }

        pub fn add_extended(&mut self, preferred_size: Option<(u32, u32)>) -> Result<()> {
            if !query_driver_status().is_ready() {
                let msg = "远端尚未安装虚拟显示器驱动，请先点击一键安装";
                self.last_notice = Some(msg.to_string());
                bail!("{msg}");
            }
            if (self.guards.len() as u32) >= MAX_SESSION_VIRTUAL_DISPLAYS {
                let msg = format!(
                    "单次会话最多挂载 {MAX_SESSION_VIRTUAL_DISPLAYS} 块虚拟显示器"
                );
                self.last_notice = Some(msg.clone());
                bail!("{msg}");
            }

            let before_desktops = count_active_unique_desktops();
            let before_targets = list_available_parsec_targets();
            let before_secondary: HashSet<[u16; 32]> = crate::dxgi::additional_displays()
                .unwrap_or_default()
                .into_iter()
                .map(|(dev, _, _)| dev)
                .collect();
            let guard = VirtualDisplayGuard::plug_in()?;

            let deadline = Instant::now() + Duration::from_millis(2800);
            let mut nudged_extend = false;
            let mut new_secondary_dev: Option<[u16; 32]> = None;
            while Instant::now() < deadline {
                if let Ok(cur_list) = crate::dxgi::additional_displays() {
                    if let Some((dev, _, _)) =
                        cur_list.into_iter().find(|(d, _, _)| !before_secondary.contains(d))
                    {
                        new_secondary_dev = Some(dev);
                        break;
                    }
                }
                let cur_desktops = count_active_unique_desktops();
                if cur_desktops > before_desktops && new_secondary_dev.is_some() {
                    break;
                }
                // 若 Windows 默认把新虚拟屏设成“复制”或“未激活”，主动切到扩展模式
                if !nudged_extend
                    && deadline.saturating_duration_since(Instant::now())
                        < Duration::from_millis(2100)
                {
                    let cur_targets = list_available_parsec_targets();
                    if cur_targets.len() > before_targets.len() || !cur_targets.is_empty() {
                        ensure_extend_topology();
                        nudged_extend = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            std::thread::sleep(Duration::from_millis(120));

            // 若指定了目标分辨率（如主控端本机 2K/4K），自动将新挂载的 Parsec 虚拟副屏从出厂 1080p 升至匹配分辨率
            let mut applied_res: Option<(u32, u32)> = None;
            if let (Some(dev), Some((tw, th))) = (new_secondary_dev, preferred_size) {
                if tw >= 800 && th >= 600 {
                    match crate::display_control::set_device_resolution_by_name(&dev, tw, th) {
                        Ok(mode) => {
                            applied_res = Some((mode.width, mode.height));
                            std::thread::sleep(Duration::from_millis(120));
                        }
                        Err(e) => {
                            tracing::debug!(
                                "自动设置新虚拟副屏目标分辨率 {tw}×{th} 失败（保留默认模式）: {e:#}"
                            );
                        }
                    }
                }
            }

            self.guards.push(guard);
            let total = self.guards.len();
            let res_note = applied_res
                .map(|(w, h)| format!("（{w}×{h}）"))
                .unwrap_or_default();
            self.last_notice = Some(format!(
                "已新增虚拟扩展副屏{res_note}（当前共 {total} 块虚拟屏，顶部标签可切换或在副屏调整分辨率）"
            ));
            tracing::info!(
                "已新增 Parsec 虚拟扩展副屏 (total_guards={total}, applied={:?})",
                applied_res
            );
            Ok(())
        }

        pub fn remove_last_extended(&mut self) -> Result<()> {
            let min_keep = usize::from(self.exclusive_mode);
            if self.guards.len() <= min_keep {
                self.last_notice = Some("当前没有可移除的虚拟扩展副屏".to_string());
                return Ok(());
            }
            let before_desktops = count_active_unique_desktops();
            let _removed = self.guards.pop();
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline {
                if count_active_unique_desktops() < before_desktops {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            std::thread::sleep(Duration::from_millis(80));
            self.last_notice = Some(if self.guards.is_empty() {
                "已移除全部虚拟扩展副屏".to_string()
            } else {
                format!("已移除 1 块虚拟副屏（剩余 {} 块虚拟屏）", self.guards.len())
            });
            Ok(())
        }

        pub fn disable_all(&mut self, force_for_shutdown: bool) -> Result<()> {
            if !self.exclusive_mode && self.guards.is_empty() {
                self.last_notice = None;
                return Ok(());
            }

            if self.exclusive_mode {
                // 若存在额外虚拟副屏，先拔除副屏
                while self.guards.len() > 1 {
                    let _ = self.guards.pop();
                }

                if let Some(saved) = self.saved_topology.as_ref() {
                    if let Err(e) = restore_ccd_topology(saved) {
                        tracing::warn!("恢复原始显示器拓扑返回异常: {e:#}");
                    }
                } else {
                    ensure_extend_topology();
                }

                let deadline = Instant::now() + Duration::from_millis(1600);
                while Instant::now() < deadline {
                    if count_active_non_parsec_paths() > 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }

                // 防黑屏保护：会话运行中若原物理屏确实已拔线/断电不可恢复，绝不拔除最后一块虚拟屏！
                if !force_for_shutdown && count_active_non_parsec_paths() == 0 {
                    self.last_notice = Some(
                        "未检测到可恢复的物理显示器，已保留主虚拟屏以防止黑屏".to_string(),
                    );
                    return Ok(());
                }

                self.exclusive_mode = false;
                self.saved_topology = None;
                self.guards.clear();
                std::thread::sleep(Duration::from_millis(220));
                self.last_notice = Some("已关闭虚拟屏并恢复原始显示器".to_string());
                tracing::info!("已关闭独占虚拟屏并恢复原始物理显示器拓扑");
                return Ok(());
            }

            self.guards.clear();
            std::thread::sleep(Duration::from_millis(200));
            self.last_notice = Some("已卸载全部虚拟显示器".to_string());
            Ok(())
        }
    }

    impl Drop for VirtualDisplaySessionController {
        fn drop(&mut self) {
            if let Err(e) = self.disable_all(true) {
                tracing::warn!("会话结束清理虚拟显示器异常: {e:#}");
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{VirtualDisplayDriverStatus, MAX_SESSION_VIRTUAL_DISPLAYS};
    use anyhow::{bail, Result};
    use my_remote_proto::{RemoteVirtualDisplayState, VirtualDisplayMode};

    pub fn query_driver_status() -> VirtualDisplayDriverStatus {
        VirtualDisplayDriverStatus::Unsupported
    }

    pub struct VirtualDisplayGuard;

    impl VirtualDisplayGuard {
        pub fn plug_in() -> Result<Self> {
            bail!("当前平台不支持 Windows Parsec 虚拟显示器驱动")
        }

        pub fn display_index(&self) -> u32 {
            0
        }
    }

    pub struct VirtualDisplaySessionController;

    impl VirtualDisplaySessionController {
        pub fn new() -> Self {
            Self
        }

        pub fn set_installing(&mut self, _installing: bool, _notice: Option<String>) {}

        pub fn set_notice(&mut self, _notice: Option<String>) {}

        pub fn snapshot(
            &self,
            _auto_fallback_active: bool,
            primary_is_hdr: bool,
        ) -> RemoteVirtualDisplayState {
            RemoteVirtualDisplayState {
                supported: false,
                driver_ready: false,
                driver_installing: false,
                driver_version: None,
                mode: VirtualDisplayMode::Off,
                virtual_count: 0,
                max_virtual_displays: MAX_SESSION_VIRTUAL_DISPLAYS,
                can_install_driver: false,
                primary_is_hdr,
                last_notice: None,
            }
        }

        pub fn enable_exclusive(&mut self, _auto_fallback_active: bool) -> Result<()> {
            bail!("当前远端平台不支持虚拟显示器")
        }

        pub fn add_extended(&mut self, _preferred_size: Option<(u32, u32)>) -> Result<()> {
            bail!("当前远端平台不支持虚拟显示器")
        }

        pub fn remove_last_extended(&mut self) -> Result<()> {
            bail!("当前远端平台不支持虚拟显示器")
        }

        pub fn disable_all(&mut self, _force_for_shutdown: bool) -> Result<()> {
            Ok(())
        }
    }
}

pub use imp::{query_driver_status, VirtualDisplayGuard, VirtualDisplaySessionController};

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_proto::VirtualDisplayMode;

    #[test]
    fn remove_index_encodes_as_big_endian_u16() {
        assert_eq!(encode_remove_index_be(0), [0x00, 0x00]);
        assert_eq!(encode_remove_index_be(1), [0x00, 0x01]);
        assert_eq!(encode_remove_index_be(0x0102), [0x01, 0x02]);
    }

    #[test]
    fn driver_status_probe_is_safe_and_non_panicking() {
        let status = query_driver_status();
        #[cfg(not(windows))]
        assert_eq!(status, VirtualDisplayDriverStatus::Unsupported);
        #[cfg(windows)]
        let _ = status.is_ready();
    }

    #[test]
    fn session_controller_snapshot_reflects_auto_fallback_and_hdr() {
        let ctrl = VirtualDisplaySessionController::new();
        let off = ctrl.snapshot(false, false);
        assert_eq!(off.mode, VirtualDisplayMode::Off);
        assert_eq!(off.virtual_count, 0);
        assert!(!off.primary_is_hdr);

        let auto_hdr = ctrl.snapshot(true, true);
        assert!(auto_hdr.primary_is_hdr);
        #[cfg(windows)]
        {
            assert!(auto_hdr.supported);
            assert_eq!(auto_hdr.mode, VirtualDisplayMode::AutoFallback);
            assert_eq!(auto_hdr.virtual_count, 1);
        }
    }
}
