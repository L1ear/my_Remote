//! Windows CCD 拓扑查询、PnP 核验联合分类、独占主屏切换与物理拓扑恢复
//!
//! 所有拓扑探测均经由 `pnp_presence::classify_ccd_path` 联合 `GUID_DEVCLASS_MONITOR` + `DIGCF_PRESENT` 校验：
//! - 彻底过滤 Parsec `0x10` 强制占位幽灵屏与 PnP 缺席残影；
//! - `list_available_live_parsec_targets()` 仅返回真实在位、无 `0x10` 标志的 Parsec 目标，
//!   彻底消灭 `before_targets` 被幽灵屏污染导致的 2.8 秒等待假死！

use super::pnp_presence::DisplayPathKind;

/// 跨平台 CCD 拓扑摘要（供 `HostDisplayCoordinator` 状态机决策与单元测试使用）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayTopologyProbe {
    /// 真实在位物理活动路径数
    pub active_real_physical_count: usize,
    /// 真实在位 Parsec 活动路径数
    pub active_live_parsec_count: usize,
    /// 第三方虚拟屏活动路径数
    pub active_third_party_virtual_count: usize,
    /// 幽灵虚拟屏（含 Parsec `0x10` / PnP 缺席）活动路径数
    pub active_ghost_virtual_count: usize,
    /// Windows 无头模拟屏活动路径数
    pub active_simulated_headless_count: usize,
    /// 当前 `(0, 0)` 主屏路径类型（无活动主屏路径时为 `None`）
    pub primary_kind: Option<DisplayPathKind>,
    /// 所有可用的真实在位 Parsec 目标数（已过滤幽灵屏）
    pub available_live_parsec_targets: usize,
    /// 独立桌面坐标区域数
    pub active_unique_desktops: usize,
    /// `QueryDisplayConfig` 本次查询是否失败（例如锁屏/Winlogon 桌面切换瞬间返回 `ERROR_ACCESS_DENIED`）：
    /// 为 `true` 时绝不能把空结果误判为“虚拟屏已被系统移除”而误杀健康守卫！
    pub ccd_query_failed: bool,
}

impl DisplayTopologyProbe {
    /// 是否存在真实在位的活动主显示器（真实物理屏或真实在位 Parsec 虚拟屏；排除模拟屏、幽灵屏、第三方冲突虚拟屏）
    pub fn has_live_primary(&self) -> bool {
        self.primary_kind
            .is_some_and(DisplayPathKind::is_live_real_or_parsec)
    }

    /// 主屏当前是否为真实在位 Parsec 虚拟显示器
    pub fn has_live_parsec_primary(&self) -> bool {
        self.primary_kind == Some(DisplayPathKind::LiveParsecVirtual)
    }

    /// 是否处于「无真实物理屏且主屏落入模拟屏 / 幽灵 Parsec 屏 / 第三方虚拟屏 / 无主屏」需要自动切入 Parsec 虚拟屏的状态
    pub fn needs_auto_vdd_takeover(&self) -> bool {
        match self.primary_kind {
            None => true,
            Some(DisplayPathKind::SimulatedHeadless | DisplayPathKind::GhostVirtual) => true,
            Some(DisplayPathKind::ThirdPartyVirtual) => self.active_real_physical_count == 0,
            Some(DisplayPathKind::RealPhysical | DisplayPathKind::LiveParsecVirtual) => false,
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::DisplayTopologyProbe;
    use crate::win_vdd::driver_io::{detect_preferred_hardware_gpu_vendor_id, utf16_z_to_string};
    use crate::win_vdd::pnp_presence::{
        check_pnp_monitor_present, classify_ccd_path, is_parsec_display_descriptor,
        is_third_party_virtual_display_descriptor, is_virtual_display_descriptor,
        query_present_pnp_monitors, CcdPathClassificationInput, DisplayPathKind,
    };
    use anyhow::Result;
    use std::collections::HashSet;
    use std::mem::size_of;
    use std::time::{Duration, Instant};
    use windows::core::PCWSTR;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        SetDisplayConfig, DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
        DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
        DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
        QUERY_DISPLAY_CONFIG_FLAGS, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_TOPOLOGY_EXTEND,
        SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    };
    use windows::Win32::Foundation::LUID;
    use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};

    const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
    const MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;

    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    pub struct TargetKey {
        pub adapter_low: u32,
        pub adapter_high: i32,
        pub target_id: u32,
    }

    impl TargetKey {
        pub fn from_luid(luid: LUID, target_id: u32) -> Self {
            Self {
                adapter_low: luid.LowPart,
                adapter_high: luid.HighPart,
                target_id,
            }
        }
    }

    pub struct SavedDisplayTopology {
        pub paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        pub modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    }

    pub fn query_ccd(
        flags: QUERY_DISPLAY_CONFIG_FLAGS,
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

    pub fn snapshot_active_topology() -> Option<SavedDisplayTopology> {
        query_ccd(QDC_ONLY_ACTIVE_PATHS)
            .ok()
            .filter(|(p, _)| !p.is_empty())
            .map(|(paths, modes)| SavedDisplayTopology { paths, modes })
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
            path.contains("parsec") || (path.contains("vda") && path.contains("root#parsec"))
        }
    }

    fn is_microsoft_basic_display_adapter(adapter_id: LUID) -> bool {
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
            path.contains("basicdisplay") || path.contains("msbdd") || path.contains("ven_1414")
        }
    }

    fn path_source_gdi_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
        unsafe {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                return None;
            }
            let name = utf16_z_to_string(&src.viewGdiDeviceName);
            (!name.is_empty()).then_some(name)
        }
    }

    fn gdi_name_to_fixed_32(gdi: &str) -> [u16; 32] {
        let mut buf = [0u16; 32];
        for (dst, ch) in buf.iter_mut().zip(gdi.encode_utf16()) {
            *dst = ch;
        }
        buf
    }

    fn classify_live_ccd_path(
        path: &DISPLAYCONFIG_PATH_INFO,
        present_monitors: Option<&HashSet<String>>,
        has_hardware_gpu: bool,
    ) -> DisplayPathKind {
        let parsec_adapter = is_parsec_adapter(path.targetInfo.adapterId);
        let basic_adapter = is_microsoft_basic_display_adapter(path.targetInfo.adapterId);
        let target_available = path.targetInfo.targetAvailable.as_bool();
        let output_tech_is_other =
            path.targetInfo.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER;

        let gdi_is_third_party = path_source_gdi_name(path)
            .map(|gdi| {
                let buf = gdi_name_to_fixed_32(&gdi);
                is_third_party_virtual_display_device_name(&buf)
            })
            .unwrap_or(false);

        unsafe {
            let mut info = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                return classify_ccd_path(&CcdPathClassificationInput {
                    is_parsec_adapter: parsec_adapter,
                    is_basic_display_adapter: basic_adapter,
                    has_hardware_gpu,
                    target_available,
                    status_flags: path.targetInfo.statusFlags,
                    output_technology_is_other: output_tech_is_other,
                    edid_manufacture_id: 0,
                    edid_product_code_id: 0,
                    friendly_name: "",
                    device_path: "",
                    adapter_or_gdi_is_third_party: gdi_is_third_party,
                    pnp_monitor_present: None,
                });
            }
            let friendly = utf16_z_to_string(&info.monitorFriendlyDeviceName);
            let dev_path = utf16_z_to_string(&info.monitorDevicePath);
            let pnp_present = check_pnp_monitor_present(present_monitors, &dev_path);
            classify_ccd_path(&CcdPathClassificationInput {
                is_parsec_adapter: parsec_adapter,
                is_basic_display_adapter: basic_adapter,
                has_hardware_gpu,
                target_available,
                status_flags: path.targetInfo.statusFlags,
                output_technology_is_other: output_tech_is_other,
                edid_manufacture_id: info.edidManufactureId,
                edid_product_code_id: info.edidProductCodeId,
                friendly_name: &friendly,
                device_path: &dev_path,
                adapter_or_gdi_is_third_party: gdi_is_third_party,
                pnp_monitor_present: pnp_present,
            })
        }
    }

    fn path_is_primary(
        path: &DISPLAYCONFIG_PATH_INFO,
        modes: &[DISPLAYCONFIG_MODE_INFO],
    ) -> bool {
        let idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx as usize };
        modes.get(idx).is_some_and(|m| {
            m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && {
                let pos = unsafe { m.Anonymous.sourceMode.position };
                pos.x == 0 && pos.y == 0
            }
        })
    }

    /// 一次性采集完整 CCD + PnP 拓扑摘要（零冗余系统调用）
    pub fn probe_display_topology() -> DisplayTopologyProbe {
        let present = query_present_pnp_monitors();
        let has_hw_gpu = detect_preferred_hardware_gpu_vendor_id().is_some();

        let mut probe = DisplayTopologyProbe::default();
        match query_ccd(QDC_ONLY_ACTIVE_PATHS) {
            Ok((paths, modes)) => {
                let mut origins: HashSet<(i32, i32)> = HashSet::new();
                for p in &paths {
                    let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx as usize };
                    if let Some(m) = modes.get(idx) {
                        if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                            let pos = unsafe { m.Anonymous.sourceMode.position };
                            origins.insert((pos.x, pos.y));
                        }
                    }
                    let kind = classify_live_ccd_path(p, present.as_ref(), has_hw_gpu);
                    match kind {
                        DisplayPathKind::RealPhysical => probe.active_real_physical_count += 1,
                        DisplayPathKind::LiveParsecVirtual => probe.active_live_parsec_count += 1,
                        DisplayPathKind::ThirdPartyVirtual => {
                            probe.active_third_party_virtual_count += 1
                        }
                        DisplayPathKind::GhostVirtual => probe.active_ghost_virtual_count += 1,
                        DisplayPathKind::SimulatedHeadless => {
                            probe.active_simulated_headless_count += 1
                        }
                    }
                    if path_is_primary(p, &modes) {
                        // 若 `(0, 0)` 上存在克隆路径，优先保留真实在位路径类型（LiveParsec > RealPhysical > ThirdParty > Ghost/Simulated）
                        probe.primary_kind = Some(match (probe.primary_kind, kind) {
                            (Some(DisplayPathKind::LiveParsecVirtual), _)
                            | (_, DisplayPathKind::LiveParsecVirtual) => {
                                DisplayPathKind::LiveParsecVirtual
                            }
                            (Some(DisplayPathKind::RealPhysical), _)
                            | (_, DisplayPathKind::RealPhysical) => DisplayPathKind::RealPhysical,
                            (Some(DisplayPathKind::ThirdPartyVirtual), _)
                            | (_, DisplayPathKind::ThirdPartyVirtual) => {
                                DisplayPathKind::ThirdPartyVirtual
                            }
                            (Some(DisplayPathKind::GhostVirtual), _)
                            | (_, DisplayPathKind::GhostVirtual) => DisplayPathKind::GhostVirtual,
                            _ => DisplayPathKind::SimulatedHeadless,
                        });
                    }
                }
                probe.active_unique_desktops = origins.len();
            }
            Err(_) => {
                probe.ccd_query_failed = true;
            }
        }
        match list_available_live_parsec_targets_with_pnp_checked(present.as_ref(), has_hw_gpu) {
            Some(targets) => probe.available_live_parsec_targets = targets.len(),
            None => probe.ccd_query_failed = true,
        }
        probe
    }

    /// 列出所有**真实在位**的 Parsec 虚拟屏目标（彻底排除 `0x10` 幽灵屏与 PnP 缺席残影！）
    pub fn list_available_parsec_targets() -> HashSet<TargetKey> {
        let present = query_present_pnp_monitors();
        let has_hw_gpu = detect_preferred_hardware_gpu_vendor_id().is_some();
        list_available_live_parsec_targets_with_pnp_checked(present.as_ref(), has_hw_gpu)
            .unwrap_or_default()
    }

    fn list_available_live_parsec_targets_with_pnp_checked(
        present_monitors: Option<&HashSet<String>>,
        has_hardware_gpu: bool,
    ) -> Option<HashSet<TargetKey>> {
        let (paths, _) = query_ccd(QDC_ALL_PATHS).ok()?;
        let mut set = HashSet::new();
        for p in &paths {
            if classify_live_ccd_path(p, present_monitors, has_hardware_gpu)
                == DisplayPathKind::LiveParsecVirtual
            {
                set.insert(TargetKey::from_luid(p.targetInfo.adapterId, p.targetInfo.id));
            }
        }
        Some(set)
    }

    pub fn is_virtual_display_device_name(device_name: &[u16; 32]) -> bool {
        let target_str = utf16_z_to_string(device_name);
        if target_str.is_empty() {
            return false;
        }
        unsafe {
            let mut idx = 0u32;
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                    break;
                }
                idx += 1;
                let name = utf16_z_to_string(&dd.DeviceName);
                if !name.eq_ignore_ascii_case(&target_str) {
                    continue;
                }
                let adapter_str = utf16_z_to_string(&dd.DeviceString);
                let adapter_id = utf16_z_to_string(&dd.DeviceID);
                if is_virtual_display_descriptor(&adapter_str)
                    || is_virtual_display_descriptor(&adapter_id)
                {
                    return true;
                }
                let mut mon_idx = 0u32;
                loop {
                    let mut mon = DISPLAY_DEVICEW {
                        cb: size_of::<DISPLAY_DEVICEW>() as u32,
                        ..Default::default()
                    };
                    if !EnumDisplayDevicesW(PCWSTR(dd.DeviceName.as_ptr()), mon_idx, &mut mon, 0)
                        .as_bool()
                    {
                        break;
                    }
                    mon_idx += 1;
                    let mon_str = utf16_z_to_string(&mon.DeviceString);
                    let mon_id = utf16_z_to_string(&mon.DeviceID);
                    if is_virtual_display_descriptor(&mon_str)
                        || is_virtual_display_descriptor(&mon_id)
                    {
                        return true;
                    }
                }
                break;
            }
        }
        false
    }

    pub fn third_party_virtual_display_name(device_name: &[u16; 32]) -> Option<String> {
        let target_str = utf16_z_to_string(device_name);
        if target_str.is_empty() {
            return None;
        }
        unsafe {
            let mut idx = 0u32;
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                    break;
                }
                idx += 1;
                let name = utf16_z_to_string(&dd.DeviceName);
                if !name.eq_ignore_ascii_case(&target_str) {
                    continue;
                }
                let adapter_str = utf16_z_to_string(&dd.DeviceString);
                let adapter_id = utf16_z_to_string(&dd.DeviceID);
                if is_parsec_display_descriptor(&adapter_str)
                    || is_parsec_display_descriptor(&adapter_id)
                {
                    return None;
                }
                if is_third_party_virtual_display_descriptor(&adapter_str)
                    || is_third_party_virtual_display_descriptor(&adapter_id)
                {
                    return Some(if !adapter_str.is_empty() {
                        adapter_str
                    } else {
                        adapter_id
                    });
                }
                let mut mon_idx = 0u32;
                loop {
                    let mut mon = DISPLAY_DEVICEW {
                        cb: size_of::<DISPLAY_DEVICEW>() as u32,
                        ..Default::default()
                    };
                    if !EnumDisplayDevicesW(PCWSTR(dd.DeviceName.as_ptr()), mon_idx, &mut mon, 0)
                        .as_bool()
                    {
                        break;
                    }
                    mon_idx += 1;
                    let mon_str = utf16_z_to_string(&mon.DeviceString);
                    let mon_id = utf16_z_to_string(&mon.DeviceID);
                    if is_parsec_display_descriptor(&mon_str)
                        || is_parsec_display_descriptor(&mon_id)
                    {
                        return None;
                    }
                    if is_third_party_virtual_display_descriptor(&mon_str)
                        || is_third_party_virtual_display_descriptor(&mon_id)
                    {
                        return Some(if !adapter_str.is_empty() {
                            adapter_str
                        } else if !mon_str.is_empty() {
                            mon_str
                        } else {
                            mon_id
                        });
                    }
                }
                break;
            }
        }
        None
    }

    pub fn is_parsec_display_device_name(device_name: &[u16; 32]) -> bool {
        let target_str = utf16_z_to_string(device_name);
        if target_str.is_empty() {
            return false;
        }
        unsafe {
            let mut idx = 0u32;
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                    break;
                }
                idx += 1;
                let name = utf16_z_to_string(&dd.DeviceName);
                if !name.eq_ignore_ascii_case(&target_str) {
                    continue;
                }
                let adapter_str = utf16_z_to_string(&dd.DeviceString);
                let adapter_id = utf16_z_to_string(&dd.DeviceID);
                if is_parsec_display_descriptor(&adapter_str)
                    || is_parsec_display_descriptor(&adapter_id)
                {
                    return true;
                }
                let mut mon_idx = 0u32;
                loop {
                    let mut mon = DISPLAY_DEVICEW {
                        cb: size_of::<DISPLAY_DEVICEW>() as u32,
                        ..Default::default()
                    };
                    if !EnumDisplayDevicesW(PCWSTR(dd.DeviceName.as_ptr()), mon_idx, &mut mon, 0)
                        .as_bool()
                    {
                        break;
                    }
                    mon_idx += 1;
                    let mon_str = utf16_z_to_string(&mon.DeviceString);
                    let mon_id = utf16_z_to_string(&mon.DeviceID);
                    if is_parsec_display_descriptor(&mon_str)
                        || is_parsec_display_descriptor(&mon_id)
                    {
                        return true;
                    }
                }
                break;
            }
        }
        false
    }

    pub fn is_third_party_virtual_display_device_name(device_name: &[u16; 32]) -> bool {
        third_party_virtual_display_name(device_name).is_some()
    }

    /// 判断指定 Windows GDI 显示器是否为 Windows 模拟屏或失效的幽灵虚拟屏（已结合 PnP 在位校验）
    pub fn is_simulated_display_device_name(device_name: &[u16; 32]) -> bool {
        let target_str = utf16_z_to_string(device_name);
        if target_str.is_empty() {
            return false;
        }
        let Ok((paths, _)) = query_ccd(QDC_ONLY_ACTIVE_PATHS) else {
            return false;
        };
        let present = query_present_pnp_monitors();
        let has_hw_gpu = detect_preferred_hardware_gpu_vendor_id().is_some();
        let mut matched_any = false;
        for p in &paths {
            if let Some(gdi) = path_source_gdi_name(p) {
                if gdi.eq_ignore_ascii_case(&target_str) {
                    matched_any = true;
                    let kind = classify_live_ccd_path(p, present.as_ref(), has_hw_gpu);
                    if !matches!(
                        kind,
                        DisplayPathKind::SimulatedHeadless | DisplayPathKind::GhostVirtual
                    ) {
                        return false;
                    }
                }
            }
        }
        matched_any
    }

    pub fn is_primary_display_simulated_headless() -> bool {
        matches!(
            probe_display_topology().primary_kind,
            Some(DisplayPathKind::SimulatedHeadless | DisplayPathKind::GhostVirtual)
        )
    }

    pub fn is_primary_display_third_party_virtual_only() -> bool {
        let probe = probe_display_topology();
        probe.active_real_physical_count == 0
            && probe.primary_kind == Some(DisplayPathKind::ThirdPartyVirtual)
    }

    pub fn has_active_ccd_primary_path() -> bool {
        probe_display_topology().primary_kind.is_some()
    }

    pub fn has_active_parsec_primary_path() -> bool {
        probe_display_topology().has_live_parsec_primary()
    }

    pub fn should_auto_replace_primary_with_parsec_vdd() -> bool {
        probe_display_topology().needs_auto_vdd_takeover()
    }

    pub fn count_active_real_physical_paths() -> usize {
        probe_display_topology().active_real_physical_count
    }

    pub fn count_active_non_parsec_paths() -> usize {
        let probe = probe_display_topology();
        probe.active_real_physical_count + probe.active_third_party_virtual_count
    }

    pub fn count_active_unique_desktops() -> usize {
        probe_display_topology().active_unique_desktops
    }

    pub fn pick_path_for_target(target: TargetKey) -> Option<DISPLAYCONFIG_PATH_INFO> {
        let (paths, _) = query_ccd(QDC_ALL_PATHS).ok()?;
        let present = query_present_pnp_monitors();
        let has_hw_gpu = detect_preferred_hardware_gpu_vendor_id().is_some();
        let mut best: Option<DISPLAYCONFIG_PATH_INFO> = None;
        for p in paths {
            if TargetKey::from_luid(p.targetInfo.adapterId, p.targetInfo.id) != target {
                continue;
            }
            if classify_live_ccd_path(&p, present.as_ref(), has_hw_gpu)
                != DisplayPathKind::LiveParsecVirtual
            {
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

    pub fn apply_single_exclusive_path(mut path: DISPLAYCONFIG_PATH_INFO) -> Result<()> {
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

    pub fn restore_ccd_topology(saved: &SavedDisplayTopology) -> Result<()> {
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
        let status3 = unsafe {
            SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES)
        };
        anyhow::ensure!(
            status3 == 0,
            "恢复原始显示器拓扑失败 (codes={status}/{status2}/{status3})"
        );
        Ok(())
    }

    pub fn ensure_extend_topology() {
        unsafe {
            let _ = SetDisplayConfig(
                None,
                None,
                SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES,
            );
        }
    }

    /// 若当前已存在真实在位（非幽灵）的 Parsec 目标但尚未独占接管 `(0, 0)` 主屏（或仍有物理/第三方虚拟屏残留），
    /// 直接通过 CCD 将其提升为独占主屏
    pub fn activate_existing_parsec_primary() -> bool {
        let probe = probe_display_topology();
        if probe.has_live_parsec_primary()
            && probe.active_real_physical_count == 0
            && probe.active_third_party_virtual_count == 0
        {
            return true;
        }
        let Some(target) = list_available_parsec_targets().into_iter().next() else {
            return false;
        };
        let Some(path) = pick_path_for_target(target) else {
            return false;
        };
        if let Err(e) = apply_single_exclusive_path(path) {
            tracing::warn!("将已挂载的 Parsec 虚拟屏提升为主屏失败: {e:#}");
            return false;
        }
        let settle_deadline = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < settle_deadline {
            if has_active_parsec_primary_path() {
                std::thread::sleep(Duration::from_millis(100));
                return true;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        has_active_parsec_primary_path()
    }
}

#[cfg(not(windows))]
mod imp {
    use super::DisplayTopologyProbe;

    pub fn probe_display_topology() -> DisplayTopologyProbe {
        DisplayTopologyProbe {
            active_real_physical_count: 1,
            primary_kind: Some(super::DisplayPathKind::RealPhysical),
            active_unique_desktops: 1,
            ..Default::default()
        }
    }

    pub fn is_virtual_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn is_parsec_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn third_party_virtual_display_name(_device_name: &[u16; 32]) -> Option<String> {
        None
    }

    pub fn is_third_party_virtual_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn is_simulated_display_device_name(_device_name: &[u16; 32]) -> bool {
        false
    }

    pub fn is_primary_display_simulated_headless() -> bool {
        false
    }

    pub fn is_primary_display_third_party_virtual_only() -> bool {
        false
    }

    pub fn has_active_ccd_primary_path() -> bool {
        true
    }

    pub fn has_active_parsec_primary_path() -> bool {
        false
    }

    pub fn activate_existing_parsec_primary() -> bool {
        false
    }

    pub fn should_auto_replace_primary_with_parsec_vdd() -> bool {
        false
    }
}

#[cfg(windows)]
pub use imp::{
    apply_single_exclusive_path, count_active_non_parsec_paths, count_active_real_physical_paths,
    count_active_unique_desktops, ensure_extend_topology, list_available_parsec_targets,
    pick_path_for_target, query_ccd, restore_ccd_topology, snapshot_active_topology,
    SavedDisplayTopology, TargetKey,
};

pub use imp::{
    activate_existing_parsec_primary, has_active_ccd_primary_path, has_active_parsec_primary_path,
    is_parsec_display_device_name, is_primary_display_simulated_headless,
    is_primary_display_third_party_virtual_only, is_simulated_display_device_name,
    is_third_party_virtual_display_device_name, is_virtual_display_device_name,
    probe_display_topology, should_auto_replace_primary_with_parsec_vdd,
    third_party_virtual_display_name,
};
