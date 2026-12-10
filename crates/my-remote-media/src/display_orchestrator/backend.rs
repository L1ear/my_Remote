//! `DisplayBackend` 平台真实实现（Windows 原生 CCD/VDD/GDI + 非 Windows `DisplaySessionController` 包装）

use super::state_machine::{DisplayBackend, VddGuardStatus};
use crate::display_control::{DisplayPanelKind, DisplaySessionController};
use crate::win_vdd::{
    DisplayTopologyProbe, ParsecVddConfigStatus, VirtualDisplayDriverStatus,
};
use anyhow::Result;
use my_remote_proto::RemoteDisplayState;

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::win_vdd::ccd_topology::{self, SavedDisplayTopology, TargetKey};
    use crate::win_vdd::guard::VirtualDisplayGuard;
    use crate::win_vdd::{self};
    use anyhow::bail;
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    pub struct PlatformDisplayBackend {
        display_ctrl: Option<DisplaySessionController>,
        guards: Vec<VirtualDisplayGuard>,
        saved_topology: Option<SavedDisplayTopology>,
    }

    impl PlatformDisplayBackend {
        pub fn new() -> Self {
            Self {
                display_ctrl: None,
                guards: Vec::new(),
                saved_topology: None,
            }
        }

        fn ensure_display_ctrl(&mut self, fallback_size: (u32, u32)) -> &mut DisplaySessionController {
            self.display_ctrl
                .get_or_insert_with(|| DisplaySessionController::new(fallback_size))
        }
    }

    impl Default for PlatformDisplayBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl DisplayBackend for PlatformDisplayBackend {
        fn supports_virtual_display(&self) -> bool {
            true
        }

        fn query_driver_status(&self) -> VirtualDisplayDriverStatus {
            win_vdd::query_driver_status()
        }

        fn inspect_vdd_config(&self, preferred: Option<(u32, u32)>) -> ParsecVddConfigStatus {
            win_vdd::inspect_parsec_vdd_config(preferred)
        }

        fn probe_topology(&self) -> DisplayTopologyProbe {
            win_vdd::probe_display_topology()
        }

        fn is_input_desktop_secure(&self) -> bool {
            my_remote_common::win_desktop::is_input_desktop_secure()
        }

        fn is_console_display_off(&self) -> bool {
            win_vdd::ensure_console_display_power_monitor();
            win_vdd::is_console_display_off()
        }

        fn init_display_controller(&mut self, fallback_size: (u32, u32)) {
            win_vdd::ensure_console_display_power_monitor();
            if self.display_ctrl.is_none() {
                self.display_ctrl = Some(DisplaySessionController::new(fallback_size));
            }
        }

        fn original_panel_kind(&self) -> DisplayPanelKind {
            self.display_ctrl
                .as_ref()
                .map(DisplaySessionController::original_panel_kind)
                .unwrap_or(DisplayPanelKind::OtherVirtualOrSimulated)
        }

        fn primary_supports_mode(&self, width: u32, height: u32) -> bool {
            crate::display_control::primary_supports_mode(width, height)
        }

        fn configure_vdd_presets(
            &mut self,
            preferred_size: Option<(u32, u32)>,
            allow_restart: bool,
            force_restart: bool,
        ) -> Result<()> {
            if force_restart {
                win_vdd::configure_parsec_vdd_driver_force(preferred_size, allow_restart, true)
                    .map(|_| ())
            } else {
                win_vdd::configure_parsec_vdd_driver(preferred_size, allow_restart).map(|_| ())
            }
        }

        fn snapshot_physical_topology(&mut self) -> bool {
            if let Some(saved) = ccd_topology::snapshot_active_topology() {
                self.saved_topology = Some(saved);
                true
            } else {
                false
            }
        }

        fn has_saved_topology(&self) -> bool {
            self.saved_topology.is_some()
        }

        fn clear_saved_topology(&mut self) {
            self.saved_topology = None;
        }

        fn restore_physical_topology(&mut self) -> Result<bool> {
            if let Some(saved) = self.saved_topology.as_ref() {
                ccd_topology::restore_ccd_topology(saved)?;
            } else {
                ccd_topology::ensure_extend_topology();
            }
            let deadline = Instant::now() + Duration::from_millis(1600);
            while Instant::now() < deadline {
                if ccd_topology::count_active_non_parsec_paths() > 0 {
                    return Ok(true);
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Ok(ccd_topology::count_active_non_parsec_paths() > 0)
        }

        fn owned_guard_count(&self) -> usize {
            self.guards.len()
        }

        fn primary_guard_status(&self) -> Option<VddGuardStatus> {
            self.guards.first().map(|g| VddGuardStatus {
                alive: g.is_alive(),
                age_ms: g.age().as_millis() as u64,
            })
        }

        fn prune_dead_guards(&mut self) -> usize {
            let before = self.guards.len();
            self.guards.retain(VirtualDisplayGuard::is_alive);
            before.saturating_sub(self.guards.len())
        }

        fn plug_in_and_activate_primary(&mut self, replace_existing: bool) -> Result<()> {
            let before_targets = ccd_topology::list_available_parsec_targets();
            let need_warmup = self.guards.is_empty();
            let guard = VirtualDisplayGuard::plug_in(need_warmup)?;

            let started = Instant::now();
            let deadline = started + Duration::from_millis(2800);
            let mut chosen_target: Option<TargetKey> = None;
            while Instant::now() < deadline {
                let cur_targets = ccd_topology::list_available_parsec_targets();
                if let Some(&new_t) = cur_targets.difference(&before_targets).next() {
                    chosen_target = Some(new_t);
                    break;
                }
                // 锁屏 Winlogon 桌面下 QueryDisplayConfig 常返回 ERROR_ACCESS_DENIED：
                // 无需白白空等 2.8 秒，短暂稳定 350ms 后即可安全挂起守卫待解锁绑定主屏。
                if my_remote_common::win_desktop::is_input_desktop_secure()
                    && started.elapsed() >= Duration::from_millis(350)
                    && ccd_topology::probe_display_topology().ccd_query_failed
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            if chosen_target.is_none() {
                chosen_target = ccd_topology::list_available_parsec_targets()
                    .into_iter()
                    .next();
            }

            let on_secure = my_remote_common::win_desktop::is_input_desktop_secure();
            let Some(target) = chosen_target else {
                if on_secure {
                    tracing::info!(
                        "锁屏安全桌面下已挂载 Parsec 虚拟屏 (index={})，待解锁返回普通桌面后由 HostDisplayCoordinator 绑定主屏",
                        guard.display_index()
                    );
                    if replace_existing {
                        let old = std::mem::replace(&mut self.guards, vec![guard]);
                        drop(old);
                    } else {
                        self.guards.push(guard);
                    }
                    return Ok(());
                }
                drop(guard);
                bail!("已挂载虚拟屏但未检测到真实在位的 Parsec 显示路径，请重试");
            };

            let Some(path) = ccd_topology::pick_path_for_target(target) else {
                if on_secure {
                    if replace_existing {
                        let old = std::mem::replace(&mut self.guards, vec![guard]);
                        drop(old);
                    } else {
                        self.guards.push(guard);
                    }
                    return Ok(());
                }
                drop(guard);
                bail!("未找到可用的 Parsec 虚拟屏输出路径");
            };

            if let Err(e) = ccd_topology::apply_single_exclusive_path(path) {
                if ccd_topology::has_active_parsec_primary_path() || on_secure {
                    tracing::debug!(
                        "SetDisplayConfig 独占切换返回非致命异常 (secure={on_secure})，保留已挂载 Parsec 守卫: {e:#}"
                    );
                } else {
                    drop(guard);
                    return Err(e);
                }
            } else {
                let settle_deadline = Instant::now() + Duration::from_millis(2200);
                while Instant::now() < settle_deadline {
                    if ccd_topology::count_active_unique_desktops() >= 1
                        && ccd_topology::count_active_non_parsec_paths() == 0
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
                std::thread::sleep(Duration::from_millis(120));
            }

            if replace_existing {
                // 先让新守卫接管独占主屏再卸载旧守卫，实现无闪烁热切换
                let old = std::mem::replace(&mut self.guards, vec![guard]);
                drop(old);
            } else {
                self.guards.push(guard);
            }
            Ok(())
        }

        fn activate_existing_parsec_primary(&mut self) -> bool {
            ccd_topology::activate_existing_parsec_primary()
        }

        fn add_extended_virtual_display(
            &mut self,
            preferred_size: Option<(u32, u32)>,
        ) -> Result<Option<(u32, u32)>> {
            let before_desktops = ccd_topology::count_active_unique_desktops();
            let before_targets = ccd_topology::list_available_parsec_targets();
            let before_secondary: HashSet<[u16; 32]> = crate::dxgi::additional_displays()
                .unwrap_or_default()
                .into_iter()
                .map(|(dev, _, _)| dev)
                .collect();

            let need_warmup = self.guards.is_empty();
            let guard = VirtualDisplayGuard::plug_in(need_warmup)?;

            let deadline = Instant::now() + Duration::from_millis(2800);
            let mut nudged_extend = false;
            let mut new_secondary_dev: Option<[u16; 32]> = None;
            while Instant::now() < deadline {
                if let Ok(cur_list) = crate::dxgi::additional_displays() {
                    if let Some((dev, _, _)) = cur_list
                        .into_iter()
                        .find(|(d, _, _)| !before_secondary.contains(d))
                    {
                        new_secondary_dev = Some(dev);
                        break;
                    }
                }
                let cur_desktops = ccd_topology::count_active_unique_desktops();
                if cur_desktops > before_desktops && new_secondary_dev.is_some() {
                    break;
                }
                if !nudged_extend
                    && deadline.saturating_duration_since(Instant::now())
                        < Duration::from_millis(2100)
                {
                    let cur_targets = ccd_topology::list_available_parsec_targets();
                    if cur_targets.len() > before_targets.len() || !cur_targets.is_empty() {
                        ccd_topology::ensure_extend_topology();
                        nudged_extend = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            std::thread::sleep(Duration::from_millis(120));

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
            Ok(applied_res)
        }

        fn remove_last_extended_virtual_display(&mut self, min_keep: usize) -> Result<bool> {
            if self.guards.len() <= min_keep {
                return Ok(false);
            }
            let before_desktops = ccd_topology::count_active_unique_desktops();
            drop(self.guards.pop());
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline {
                if ccd_topology::count_active_unique_desktops() < before_desktops {
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            std::thread::sleep(Duration::from_millis(80));
            Ok(true)
        }

        fn trim_guards_to(&mut self, keep_count: usize) {
            while self.guards.len() > keep_count {
                drop(self.guards.pop());
            }
        }

        fn drop_all_guards(&mut self) {
            self.guards.clear();
        }

        fn display_snapshot(&self, fallback_size: (u32, u32)) -> RemoteDisplayState {
            match &self.display_ctrl {
                Some(ctrl) => ctrl.snapshot(fallback_size),
                None => DisplaySessionController::new(fallback_size).snapshot(fallback_size),
            }
        }

        fn apply_display_config(
            &mut self,
            width: Option<u32>,
            height: Option<u32>,
            scale_percent: Option<u32>,
            restore_on_disconnect: Option<bool>,
            drag_wireframe: Option<bool>,
            fallback_size: (u32, u32),
        ) -> RemoteDisplayState {
            self.ensure_display_ctrl(fallback_size).apply_config(
                width,
                height,
                scale_percent,
                restore_on_disconnect,
                drag_wireframe,
                fallback_size,
            )
        }

        fn restore_original_display(&mut self, fallback_size: (u32, u32)) -> RemoteDisplayState {
            self.ensure_display_ctrl(fallback_size)
                .restore_original(fallback_size)
        }

        fn teardown_display_controller(&mut self, skip_restore_for_temporary_vdd: bool) {
            if let Some(ctrl) = self.display_ctrl.as_mut() {
                ctrl.teardown_for_disconnect(skip_restore_for_temporary_vdd);
            }
            self.display_ctrl = None;
        }

        fn sleep_ms(&self, ms: u64) {
            if ms > 0 {
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    use anyhow::bail;
    use std::time::Duration;

    pub struct PlatformDisplayBackend {
        display_ctrl: Option<DisplaySessionController>,
    }

    impl PlatformDisplayBackend {
        pub fn new() -> Self {
            Self { display_ctrl: None }
        }

        fn ensure_display_ctrl(&mut self, fallback_size: (u32, u32)) -> &mut DisplaySessionController {
            self.display_ctrl
                .get_or_insert_with(|| DisplaySessionController::new(fallback_size))
        }
    }

    impl Default for PlatformDisplayBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl DisplayBackend for PlatformDisplayBackend {
        fn supports_virtual_display(&self) -> bool {
            false
        }

        fn query_driver_status(&self) -> VirtualDisplayDriverStatus {
            VirtualDisplayDriverStatus::Unsupported
        }

        fn inspect_vdd_config(&self, _preferred: Option<(u32, u32)>) -> ParsecVddConfigStatus {
            ParsecVddConfigStatus::default()
        }

        fn probe_topology(&self) -> DisplayTopologyProbe {
            crate::win_vdd::probe_display_topology()
        }

        fn is_input_desktop_secure(&self) -> bool {
            false
        }

        fn is_console_display_off(&self) -> bool {
            false
        }

        fn init_display_controller(&mut self, fallback_size: (u32, u32)) {
            if self.display_ctrl.is_none() {
                self.display_ctrl = Some(DisplaySessionController::new(fallback_size));
            }
        }

        fn original_panel_kind(&self) -> DisplayPanelKind {
            self.display_ctrl
                .as_ref()
                .map(DisplaySessionController::original_panel_kind)
                .unwrap_or(DisplayPanelKind::Physical)
        }

        fn primary_supports_mode(&self, _width: u32, _height: u32) -> bool {
            true
        }

        fn configure_vdd_presets(
            &mut self,
            _preferred_size: Option<(u32, u32)>,
            _allow_restart: bool,
            _force_restart: bool,
        ) -> Result<()> {
            Ok(())
        }

        fn snapshot_physical_topology(&mut self) -> bool {
            false
        }

        fn has_saved_topology(&self) -> bool {
            false
        }

        fn clear_saved_topology(&mut self) {}

        fn restore_physical_topology(&mut self) -> Result<bool> {
            Ok(true)
        }

        fn owned_guard_count(&self) -> usize {
            0
        }

        fn primary_guard_status(&self) -> Option<VddGuardStatus> {
            None
        }

        fn prune_dead_guards(&mut self) -> usize {
            0
        }

        fn plug_in_and_activate_primary(&mut self, _replace_existing: bool) -> Result<()> {
            bail!("当前远端平台不支持虚拟显示器功能")
        }

        fn activate_existing_parsec_primary(&mut self) -> bool {
            false
        }

        fn add_extended_virtual_display(
            &mut self,
            _preferred_size: Option<(u32, u32)>,
        ) -> Result<Option<(u32, u32)>> {
            bail!("当前远端平台不支持虚拟显示器功能")
        }

        fn remove_last_extended_virtual_display(&mut self, _min_keep: usize) -> Result<bool> {
            Ok(false)
        }

        fn trim_guards_to(&mut self, _keep_count: usize) {}

        fn drop_all_guards(&mut self) {}

        fn display_snapshot(&self, fallback_size: (u32, u32)) -> RemoteDisplayState {
            match &self.display_ctrl {
                Some(ctrl) => ctrl.snapshot(fallback_size),
                None => DisplaySessionController::new(fallback_size).snapshot(fallback_size),
            }
        }

        fn apply_display_config(
            &mut self,
            width: Option<u32>,
            height: Option<u32>,
            scale_percent: Option<u32>,
            restore_on_disconnect: Option<bool>,
            drag_wireframe: Option<bool>,
            fallback_size: (u32, u32),
        ) -> RemoteDisplayState {
            self.ensure_display_ctrl(fallback_size).apply_config(
                width,
                height,
                scale_percent,
                restore_on_disconnect,
                drag_wireframe,
                fallback_size,
            )
        }

        fn restore_original_display(&mut self, fallback_size: (u32, u32)) -> RemoteDisplayState {
            self.ensure_display_ctrl(fallback_size)
                .restore_original(fallback_size)
        }

        fn teardown_display_controller(&mut self, skip_restore_for_temporary_vdd: bool) {
            if let Some(ctrl) = self.display_ctrl.as_mut() {
                ctrl.teardown_for_disconnect(skip_restore_for_temporary_vdd);
            }
            self.display_ctrl = None;
        }

        fn sleep_ms(&self, ms: u64) {
            if ms > 0 {
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
    }
}

pub use imp::PlatformDisplayBackend;
