//! Parsec Virtual Display Driver 设备接口 IOCTL、物理 GPU 探测、PnP 节点重载与显示器电源监控

use super::VirtualDisplayDriverStatus;

#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_ADD: u32 = 0x0022_E004;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_REMOVE: u32 = 0x0022_A008;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_UPDATE: u32 = 0x0022_A00C;
#[cfg_attr(not(windows), allow(dead_code))]
pub const VDD_IOCTL_VERSION: u32 = 0x0022_E010;

/// 按 `parsec-vdd.h` 约定编码 `VDD_IOCTL_REMOVE` 的 16-bit 大端索引负载
#[inline]
pub fn encode_remove_index_be(display_index: u32) -> [u8; 2] {
    (display_index as u16).to_be_bytes()
}

#[cfg(windows)]
mod imp {
    use super::{VDD_IOCTL_VERSION, VirtualDisplayDriverStatus};
    use anyhow::{Context, Result};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiCallClassInstaller, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
        SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW, DICS_DISABLE,
        DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
        SPDRP_HARDWAREID, SP_CLASSINSTALL_HEADER, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS,
    };
    use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
        FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Power::{
        PowerSettingRegisterNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
        POWERBROADCAST_SETTING,
    };
    use windows::Win32::System::Threading::CreateEventW;
    use windows::Win32::System::IO::{
        CancelIoEx, DeviceIoControl, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        PBT_POWERSETTINGCHANGE, REGISTER_NOTIFICATION_FLAGS,
    };

    /// Windows 控制台显示器电源状态 GUID (`GUID_CONSOLE_DISPLAY_STATE`):
    /// `{6FE69556-704A-47A0-8F24-C28D936FDA47}` — Data DWORD: `0=Off`, `1=On`, `2=Dimmed`。
    const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_values(
        0x6fe6_9556,
        0x704a,
        0x47a0,
        [0x8f, 0x24, 0xc2, 0x8d, 0x93, 0x6f, 0xda, 0x47],
    );
    const DEVICE_NOTIFY_CALLBACK_FLAG: u32 = 2;
    const CONSOLE_DISPLAY_STATE_UNKNOWN: u8 = 255;
    const CONSOLE_DISPLAY_STATE_OFF: u8 = 0;

    static CONSOLE_DISPLAY_STATE: AtomicU8 = AtomicU8::new(CONSOLE_DISPLAY_STATE_UNKNOWN);
    static CONSOLE_DISPLAY_OFF_SINCE_MS: AtomicU64 = AtomicU64::new(0);
    static POWER_MONITOR_EPOCH: OnceLock<Instant> = OnceLock::new();
    static POWER_MONITOR_INIT: OnceLock<isize> = OnceLock::new();

    /// Display adapter device setup class GUID: `{4d36e968-e325-11ce-bfc1-08002be10318}`
    const GUID_DEVCLASS_DISPLAY: GUID = GUID::from_values(
        0x4d36_e968,
        0xe325,
        0x11ce,
        [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
    );

    /// Parsec Virtual Display Adapter 设备接口 GUID: `{00b41627-04c4-429e-a26e-0265cf50c8fa}`
    const VDD_ADAPTER_GUID: GUID = GUID::from_values(
        0x00b4_1627,
        0x04c4,
        0x429e,
        [0xa2, 0x6e, 0x02, 0x65, 0xcf, 0x50, 0xc8, 0xfa],
    );

    const GENERIC_READ_ACCESS: u32 = 0x8000_0000;
    const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;

    pub(crate) fn utf16_z_to_string(slice: &[u16]) -> String {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len])
    }

    fn power_monitor_now_ms() -> u64 {
        let epoch = POWER_MONITOR_EPOCH.get_or_init(Instant::now);
        (epoch.elapsed().as_millis() as u64).max(1)
    }

    unsafe extern "system" fn console_display_power_callback(
        _context: *const c_void,
        event_type: u32,
        setting_ptr: *const c_void,
    ) -> u32 {
        if event_type == PBT_POWERSETTINGCHANGE && !setting_ptr.is_null() {
            let setting = &*(setting_ptr.cast::<POWERBROADCAST_SETTING>());
            if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && setting.DataLength >= 4 {
                let data_ptr = std::ptr::addr_of!(setting.Data).cast::<u8>();
                let bytes = std::slice::from_raw_parts(data_ptr, 4);
                let state = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let state_u8 = state.min(2) as u8;
                CONSOLE_DISPLAY_STATE.store(state_u8, Ordering::Release);
                if state_u8 == CONSOLE_DISPLAY_STATE_OFF {
                    let now_ms = power_monitor_now_ms();
                    let _ = CONSOLE_DISPLAY_OFF_SINCE_MS.compare_exchange(
                        0,
                        now_ms,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                } else {
                    CONSOLE_DISPLAY_OFF_SINCE_MS.store(0, Ordering::Release);
                }
            }
        }
        0
    }

    /// 进程级单次注册 Windows `GUID_CONSOLE_DISPLAY_STATE` 电源状态回调（无需 HWND 消息循环）。
    pub fn ensure_console_display_power_monitor() {
        let _ = POWER_MONITOR_INIT.get_or_init(|| {
            let _ = POWER_MONITOR_EPOCH.get_or_init(Instant::now);
            let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(console_display_power_callback),
                Context: std::ptr::null_mut(),
            }));
            let mut handle: *mut c_void = std::ptr::null_mut();
            let err = unsafe {
                PowerSettingRegisterNotification(
                    &GUID_CONSOLE_DISPLAY_STATE,
                    REGISTER_NOTIFICATION_FLAGS(DEVICE_NOTIFY_CALLBACK_FLAG),
                    HANDLE((params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast::<c_void>()),
                    &mut handle,
                )
            };
            if err.0 != 0 {
                tracing::debug!(
                    "注册 GUID_CONSOLE_DISPLAY_STATE 电源通知未成功 (code={})，将依靠 DXGI/CCD 检测",
                    err.0
                );
                0
            } else {
                handle as isize
            }
        });
    }

    pub fn is_console_display_off() -> bool {
        ensure_console_display_power_monitor();
        CONSOLE_DISPLAY_STATE.load(Ordering::Acquire) == CONSOLE_DISPLAY_STATE_OFF
    }

    pub fn console_display_off_duration() -> Option<Duration> {
        ensure_console_display_power_monitor();
        if CONSOLE_DISPLAY_STATE.load(Ordering::Acquire) != CONSOLE_DISPLAY_STATE_OFF {
            return None;
        }
        let since = CONSOLE_DISPLAY_OFF_SINCE_MS.load(Ordering::Acquire);
        if since == 0 {
            return Some(Duration::ZERO);
        }
        let now = power_monitor_now_ms();
        Some(Duration::from_millis(now.saturating_sub(since)))
    }

    pub(crate) fn open_device_handle() -> Option<HANDLE> {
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

    pub(crate) fn vdd_io_control(handle: HANDLE, code: u32, payload: &[u8]) -> Option<u32> {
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

            let mut transferred = 0u32;
            let io_res = DeviceIoControl(
                handle,
                code,
                Some(in_buf.as_ptr().cast::<c_void>()),
                in_buf.len() as u32,
                Some((&mut out_buf as *mut u32).cast::<c_void>()),
                size_of::<u32>() as u32,
                Some(&mut transferred),
                Some(&mut overlapped),
            );

            let ok = match io_res {
                Ok(()) => true,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    if GetOverlappedResultEx(handle, &overlapped, &mut transferred, 5000, false)
                        .is_ok()
                    {
                        true
                    } else {
                        // 超时或等待失败时必须先取消挂起 IRP 并阻塞等待驱动释放指针，防止栈 UAF！
                        let _ = CancelIoEx(handle, Some(&overlapped));
                        let _ = GetOverlappedResult(handle, &overlapped, &mut transferred, true);
                        false
                    }
                }
                Err(_) => false,
            };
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

    /// 检测本机首选物理硬件 GPU 的 PCI Vendor ID 与名称（忽略 WARP 软件适配器）
    pub fn detect_preferred_hardware_gpu_info() -> Option<(u32, String)> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut best: Option<(u32, String, u64, u8)> = None;
            for idx in 0.. {
                let adapter = match factory.EnumAdapters1(idx) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                let Ok(desc) = adapter.GetDesc1() else {
                    continue;
                };
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0
                    || desc.VendorId == 0
                    || desc.VendorId == 0x1414
                {
                    continue;
                }
                let name = utf16_z_to_string(&desc.Description);
                let vram = desc.DedicatedVideoMemory as u64;
                let vendor_rank: u8 = match desc.VendorId {
                    0x10DE => 3, // NVIDIA
                    0x1002 => 2, // AMD
                    0x8086 => 1, // Intel
                    _ => 0,
                };
                let better = match &best {
                    None => true,
                    Some((_, _, best_vram, best_rank)) => {
                        vram > *best_vram || (vram == *best_vram && vendor_rank > *best_rank)
                    }
                };
                if better {
                    best = Some((desc.VendorId, name, vram, vendor_rank));
                }
            }
            best.map(|(vid, name, _, _)| (vid, name))
        }
    }

    pub fn detect_preferred_hardware_gpu_vendor_id() -> Option<u32> {
        detect_preferred_hardware_gpu_info().map(|(vid, _)| vid)
    }

    fn wait_for_stable_vdd() -> bool {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if query_driver_status().is_ready() {
                // IddCx 初始化期间接口可能短暂出现后又消失。
                std::thread::sleep(Duration::from_millis(350));
                if query_driver_status().is_ready() {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        false
    }

    /// 只恢复本次重载的设备。全局 Enable 返回成功后，设备仍可能处于 Code 22。
    fn recover_disabled_node(dev_inst: u32) -> Result<bool> {
        use windows::Win32::Devices::DeviceAndDriverInstallation::{
            CM_Enable_DevNode, CM_Get_DevNode_Status, CM_PROB_DISABLED, CR_SUCCESS,
        };
        let mut flags = Default::default();
        let mut problem = Default::default();
        let status = unsafe { CM_Get_DevNode_Status(&mut flags, &mut problem, dev_inst, 0) };
        if status != CR_SUCCESS || problem != CM_PROB_DISABLED {
            return Ok(false);
        }
        tracing::warn!("ParsecVDA 仍处于禁用状态 (Code 22)，尝试直接启用设备节点");
        let rc = unsafe { CM_Enable_DevNode(dev_inst, 0) };
        anyhow::ensure!(rc == CR_SUCCESS, "CM_Enable_DevNode 失败: {rc:?}");
        Ok(true)
    }

    pub(crate) fn restart_parsec_vda_device() -> Result<()> {
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                Some(&GUID_DEVCLASS_DISPLAY),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT,
            )
            .context("枚举显示适配器设备节点失败")?;

            let mut result = Err(anyhow::anyhow!("未找到 ParsecVDA 设备节点"));
            let mut idx = 0u32;
            loop {
                let mut dev_data = SP_DEVINFO_DATA {
                    cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInfo(dev_info, idx, &mut dev_data).is_err() {
                    break;
                }
                idx += 1;

                let mut raw = [0u8; 512];
                let mut required = 0u32;
                if SetupDiGetDeviceRegistryPropertyW(
                    dev_info,
                    &dev_data,
                    SPDRP_HARDWAREID,
                    None,
                    Some(&mut raw),
                    Some(&mut required),
                )
                .is_err()
                {
                    continue;
                }
                let u16_len = (required as usize).min(raw.len()) / 2;
                let wide: Vec<u16> = raw[..u16_len * 2]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let hwid = String::from_utf16_lossy(&wide).to_ascii_lowercase();
                if !(hwid.contains("root\\parsec\\vda")
                    || hwid.contains("parsec\\vda")
                    || hwid.contains("parsec"))
                {
                    continue;
                }

                let apply_state =
                    |state: windows::Win32::Devices::DeviceAndDriverInstallation::SETUP_DI_STATE_CHANGE| -> Result<()> {
                        let params = SP_PROPCHANGE_PARAMS {
                            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                                cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                                InstallFunction: DIF_PROPERTYCHANGE,
                            },
                            StateChange: state,
                            Scope: DICS_FLAG_GLOBAL,
                            HwProfile: 0,
                        };
                        SetupDiSetClassInstallParamsW(
                            dev_info,
                            Some(&dev_data),
                            Some(&params.ClassInstallHeader),
                            size_of::<SP_PROPCHANGE_PARAMS>() as u32,
                        )?;
                        SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, dev_info, Some(&dev_data))?;
                        Ok(())
                    };

                // UMDF 2 驱动必须执行 Disable -> Enable 才会真正卸载 mm.dll 并重读注册表参数
                result = apply_state(DICS_DISABLE)
                    .context("禁用 ParsecVDA 失败")
                    .and_then(|()| {
                        std::thread::sleep(Duration::from_millis(500));
                        crate::win_vdd::reload::enable_and_verify(
                            |retry| {
                                if retry {
                                    std::thread::sleep(Duration::from_millis(300));
                                    if recover_disabled_node(dev_data.DevInst)? {
                                        return Ok(());
                                    }
                                }
                                apply_state(DICS_ENABLE)
                            },
                            wait_for_stable_vdd,
                        )
                    });
                break;
            }
            let _ = SetupDiDestroyDeviceInfoList(dev_info);
            result
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::VirtualDisplayDriverStatus;
    use std::time::Duration;

    pub fn ensure_console_display_power_monitor() {}

    pub fn is_console_display_off() -> bool {
        false
    }

    pub fn console_display_off_duration() -> Option<Duration> {
        None
    }

    pub fn query_driver_status() -> VirtualDisplayDriverStatus {
        VirtualDisplayDriverStatus::Unsupported
    }

    pub fn detect_preferred_hardware_gpu_info() -> Option<(u32, String)> {
        None
    }

    pub fn detect_preferred_hardware_gpu_vendor_id() -> Option<u32> {
        None
    }
}

#[cfg(windows)]
pub(crate) use imp::{open_device_handle, restart_parsec_vda_device, utf16_z_to_string, vdd_io_control};

pub use imp::{
    console_display_off_duration, detect_preferred_hardware_gpu_info,
    detect_preferred_hardware_gpu_vendor_id, ensure_console_display_power_monitor,
    is_console_display_off, query_driver_status,
};
