//! Windows 虚拟显示器驱动控制（Parsec Virtual Display Driver / WDDM IddCx）：
//!
//! 解决远端 Windows 主机物理关闭显示器（尤其 DP 断开 HPD）、合盖或无头主机无任何物理输出时，
//! DXGI Desktop Duplication 无法采集而黑屏的问题：
//! - 通过标准 Win32 `SetupDi*` + `CreateFileW` + `DeviceIoControl` 直接与已签名的
//!   `Root\Parsec\VDA` 驱动通信，零第三方常驻托盘进程；
//! - `VirtualDisplayGuard` 采用 RAII + 80ms 心跳保活线程：远控会话检测到无活动输出时动态挂载虚拟屏，
//!   会话结束或进程异常退出时驱动自动卸载虚拟屏，绝不残留幽灵副屏。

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
        encode_remove_index_be, VirtualDisplayDriverStatus, VDD_IOCTL_ADD, VDD_IOCTL_REMOVE,
        VDD_IOCTL_UPDATE, VDD_IOCTL_VERSION,
    };
    use anyhow::{bail, Context, Result};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::Duration;
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
        SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
        SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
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
}

#[cfg(not(windows))]
mod imp {
    use super::VirtualDisplayDriverStatus;
    use anyhow::{bail, Result};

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
}

pub use imp::{query_driver_status, VirtualDisplayGuard};

#[cfg(test)]
mod tests {
    use super::*;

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
}
