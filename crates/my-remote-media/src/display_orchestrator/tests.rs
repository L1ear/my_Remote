use super::*;
use crate::display_control::DisplayPanelKind;
use crate::win_vdd::{
    DisplayPathKind, DisplayTopologyProbe, ParsecVddConfigStatus, VirtualDisplayDriverStatus,
    MAX_SESSION_VIRTUAL_DISPLAYS,
};
use anyhow::{bail, Result};
use my_remote_proto::{DisplayModeInfo, RemoteDisplayState, VirtualDisplayMode};

#[derive(Debug, Clone)]
struct MockGuard {
    alive: bool,
    age_ms: u64,
}

#[derive(Debug, Clone)]
struct MockDisplayBackend {
    supports_vdd: bool,
    driver_status: VirtualDisplayDriverStatus,
    presets_ok: bool,
    topology: DisplayTopologyProbe,
    secure_desktop: bool,
    console_display_off: bool,
    initial_panel: DisplayPanelKind,
    current_size: (u32, u32),
    supported_modes: Vec<(u32, u32)>,
    guards: Vec<MockGuard>,
    saved_topology: bool,
    physical_restorable: bool,
    // 行为观测记录
    init_display_calls: usize,
    plug_in_calls: usize,
    replace_plug_in_calls: usize,
    activate_existing_calls: usize,
    restore_topology_calls: usize,
    drop_all_guards_calls: usize,
    apply_config_calls: Vec<(Option<u32>, Option<u32>)>,
    teardown_skip_restore_args: Vec<bool>,
    configure_preset_restarts: usize,
    fail_plug_in: bool,
    fail_configure_presets: bool,
    fail_force_restart_presets: bool,
    restore_original_calls: usize,
}

impl Default for MockDisplayBackend {
    fn default() -> Self {
        Self {
            supports_vdd: true,
            driver_status: VirtualDisplayDriverStatus::Ready { minor_version: 45 },
            presets_ok: true,
            topology: DisplayTopologyProbe {
                active_real_physical_count: 1,
                primary_kind: Some(DisplayPathKind::RealPhysical),
                active_unique_desktops: 1,
                ..Default::default()
            },
            secure_desktop: false,
            console_display_off: false,
            initial_panel: DisplayPanelKind::Physical,
            current_size: (1920, 1080),
            supported_modes: vec![(3840, 2160), (2560, 1440), (1920, 1080)],
            guards: Vec::new(),
            saved_topology: false,
            physical_restorable: true,
            init_display_calls: 0,
            plug_in_calls: 0,
            replace_plug_in_calls: 0,
            activate_existing_calls: 0,
            restore_topology_calls: 0,
            drop_all_guards_calls: 0,
            apply_config_calls: Vec::new(),
            teardown_skip_restore_args: Vec::new(),
            configure_preset_restarts: 0,
            fail_plug_in: false,
            fail_configure_presets: false,
            fail_force_restart_presets: false,
            restore_original_calls: 0,
        }
    }
}

impl MockDisplayBackend {
    fn headless() -> Self {
        Self {
            topology: DisplayTopologyProbe {
                active_real_physical_count: 0,
                primary_kind: None,
                active_unique_desktops: 0,
                ..Default::default()
            },
            initial_panel: DisplayPanelKind::OtherVirtualOrSimulated,
            physical_restorable: false,
            ..Default::default()
        }
    }

    fn ghost_parsec_0x10() -> Self {
        Self {
            topology: DisplayTopologyProbe {
                active_real_physical_count: 0,
                active_ghost_virtual_count: 1,
                primary_kind: Some(DisplayPathKind::GhostVirtual),
                available_live_parsec_targets: 0,
                active_unique_desktops: 1,
                ..Default::default()
            },
            initial_panel: DisplayPanelKind::SessionParsecVirtual,
            physical_restorable: false,
            ..Default::default()
        }
    }

    fn third_party_only() -> Self {
        Self {
            topology: DisplayTopologyProbe {
                active_real_physical_count: 0,
                active_third_party_virtual_count: 1,
                primary_kind: Some(DisplayPathKind::ThirdPartyVirtual),
                active_unique_desktops: 1,
                ..Default::default()
            },
            initial_panel: DisplayPanelKind::OtherVirtualOrSimulated,
            physical_restorable: false,
            ..Default::default()
        }
    }
}

impl DisplayBackend for MockDisplayBackend {
    fn supports_virtual_display(&self) -> bool {
        self.supports_vdd
    }

    fn query_driver_status(&self) -> VirtualDisplayDriverStatus {
        self.driver_status
    }

    fn inspect_vdd_config(&self, _preferred: Option<(u32, u32)>) -> ParsecVddConfigStatus {
        ParsecVddConfigStatus {
            presets_ok: self.presets_ok,
            gpu_binding_ok: true,
            config_rev_ok: true,
            preferred_gpu_vendor: Some(0x10DE),
            preferred_gpu_name: Some("Mock RTX".to_string()),
        }
    }

    fn probe_topology(&self) -> DisplayTopologyProbe {
        self.topology.clone()
    }

    fn is_input_desktop_secure(&self) -> bool {
        self.secure_desktop
    }

    fn is_console_display_off(&self) -> bool {
        self.console_display_off
    }

    fn init_display_controller(&mut self, _fallback_size: (u32, u32)) {
        self.init_display_calls += 1;
    }

    fn original_panel_kind(&self) -> DisplayPanelKind {
        self.initial_panel
    }

    fn primary_supports_mode(&self, width: u32, height: u32) -> bool {
        self.supported_modes.contains(&(width, height))
    }

    fn configure_vdd_presets(
        &mut self,
        preferred_size: Option<(u32, u32)>,
        allow_restart: bool,
        force_restart: bool,
    ) -> Result<()> {
        if self.fail_configure_presets {
            bail!("mock non-admin registry write denied");
        }
        if force_restart && self.fail_force_restart_presets {
            bail!("mock driver restart failed");
        }
        if let Some(sz) = preferred_size {
            if !self.fail_force_restart_presets && !self.supported_modes.contains(&sz) {
                self.supported_modes.push(sz);
            }
            self.presets_ok = true;
        }
        if allow_restart && force_restart {
            self.configure_preset_restarts += 1;
        }
        Ok(())
    }

    fn snapshot_physical_topology(&mut self) -> bool {
        self.saved_topology = true;
        true
    }

    fn has_saved_topology(&self) -> bool {
        self.saved_topology
    }

    fn clear_saved_topology(&mut self) {
        self.saved_topology = false;
    }

    fn restore_physical_topology(&mut self) -> Result<bool> {
        self.restore_topology_calls += 1;
        if self.physical_restorable {
            self.topology.active_real_physical_count = 1;
            self.topology.active_live_parsec_count = 0;
            self.topology.primary_kind = Some(DisplayPathKind::RealPhysical);
            self.topology.active_unique_desktops = 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn owned_guard_count(&self) -> usize {
        self.guards.len()
    }

    fn primary_guard_status(&self) -> Option<VddGuardStatus> {
        self.guards.first().map(|g| VddGuardStatus {
            alive: g.alive,
            age_ms: g.age_ms,
        })
    }

    fn prune_dead_guards(&mut self) -> usize {
        let before = self.guards.len();
        self.guards.retain(|g| g.alive);
        before - self.guards.len()
    }

    fn plug_in_and_activate_primary(&mut self, replace_existing: bool) -> Result<()> {
        if self.fail_plug_in {
            bail!("mock plug_in failure");
        }
        self.plug_in_calls += 1;
        if replace_existing {
            self.replace_plug_in_calls += 1;
            self.guards = vec![MockGuard {
                alive: true,
                age_ms: 0,
            }];
        } else {
            self.guards.push(MockGuard {
                alive: true,
                age_ms: 0,
            });
        }
        self.topology.active_real_physical_count = 0;
        self.topology.active_third_party_virtual_count = 0;
        self.topology.active_ghost_virtual_count = 0;
        self.topology.active_simulated_headless_count = 0;
        self.topology.active_live_parsec_count = self.guards.len();
        self.topology.available_live_parsec_targets = self.guards.len();
        self.topology.primary_kind = Some(DisplayPathKind::LiveParsecVirtual);
        self.topology.active_unique_desktops = self.guards.len();
        Ok(())
    }

    fn activate_existing_parsec_primary(&mut self) -> bool {
        self.activate_existing_calls += 1;
        if self.topology.available_live_parsec_targets > 0 {
            self.topology.primary_kind = Some(DisplayPathKind::LiveParsecVirtual);
            self.topology.active_live_parsec_count = self.guards.len().max(1);
            true
        } else {
            false
        }
    }

    fn add_extended_virtual_display(
        &mut self,
        preferred_size: Option<(u32, u32)>,
    ) -> Result<Option<(u32, u32)>> {
        self.guards.push(MockGuard {
            alive: true,
            age_ms: 0,
        });
        self.topology.active_live_parsec_count += 1;
        self.topology.available_live_parsec_targets += 1;
        self.topology.active_unique_desktops += 1;
        Ok(preferred_size)
    }

    fn remove_last_extended_virtual_display(&mut self, min_keep: usize) -> Result<bool> {
        if self.guards.len() <= min_keep {
            return Ok(false);
        }
        self.guards.pop();
        self.topology.active_live_parsec_count =
            self.topology.active_live_parsec_count.saturating_sub(1);
        self.topology.available_live_parsec_targets =
            self.topology.available_live_parsec_targets.saturating_sub(1);
        self.topology.active_unique_desktops =
            self.topology.active_unique_desktops.saturating_sub(1).max(1);
        Ok(true)
    }

    fn trim_guards_to(&mut self, keep_count: usize) {
        self.guards.truncate(keep_count);
    }

    fn drop_all_guards(&mut self) {
        self.drop_all_guards_calls += 1;
        self.guards.clear();
        self.topology.active_live_parsec_count = 0;
        self.topology.available_live_parsec_targets = 0;
        if self.topology.primary_kind == Some(DisplayPathKind::LiveParsecVirtual) {
            self.topology.primary_kind = if self.topology.active_real_physical_count > 0 {
                Some(DisplayPathKind::RealPhysical)
            } else {
                None
            };
        }
    }

    fn display_snapshot(&self, _fallback_size: (u32, u32)) -> RemoteDisplayState {
        RemoteDisplayState {
            current_width: self.current_size.0,
            current_height: self.current_size.1,
            current_refresh_hz: 60,
            current_scale_percent: 100,
            available_scales: vec![100, 125, 150],
            available_modes: self
                .supported_modes
                .iter()
                .map(|&(w, h)| DisplayModeInfo {
                    width: w,
                    height: h,
                    refresh_hz: 60,
                })
                .collect(),
            original_width: 1920,
            original_height: 1080,
            original_scale_percent: 100,
            restore_on_disconnect: true,
            supports_drag_wireframe: true,
            drag_wireframe: false,
            last_notice: None,
        }
    }

    fn apply_display_config(
        &mut self,
        width: Option<u32>,
        height: Option<u32>,
        _scale_percent: Option<u32>,
        _restore_on_disconnect: Option<bool>,
        _drag_wireframe: Option<bool>,
        fallback_size: (u32, u32),
    ) -> RemoteDisplayState {
        self.apply_config_calls.push((width, height));
        if let (Some(w), Some(h)) = (width, height) {
            if self.supported_modes.contains(&(w, h)) {
                self.current_size = (w, h);
            }
        }
        self.display_snapshot(fallback_size)
    }

    fn restore_original_display(&mut self, fallback_size: (u32, u32)) -> RemoteDisplayState {
        self.restore_original_calls += 1;
        self.current_size = (1920, 1080);
        self.display_snapshot(fallback_size)
    }

    fn teardown_display_controller(&mut self, skip_restore_for_temporary_vdd: bool) {
        self.teardown_skip_restore_args
            .push(skip_restore_for_temporary_vdd);
    }

    fn sleep_ms(&self, _ms: u64) {}
}

#[test]
fn headless_startup_upgrades_auto_vdd_in_place_and_skips_temporary_restore_on_teardown() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::headless(), true);
    orch.prepare_initial_display((1920, 1080));

    assert_eq!(orch.state(), DisplayModeState::AutoFallbackVdd);
    assert!(!orch.original_was_physical());
    assert_eq!(orch.backend().init_display_calls, 1);
    assert_eq!(orch.backend().plug_in_calls, 1);
    assert_eq!(orch.backend().owned_guard_count(), 1);

    // 升级到 2560x1440 独占虚拟屏：已在模式表中，必须原地复用同一块虚拟屏，严禁重复 plug_in！
    let out = orch.enable_exclusive(Some((2560, 1440))).unwrap();
    assert_eq!(out, EnableExclusiveOutcome::Active);
    assert_eq!(
        orch.state(),
        DisplayModeState::ExclusiveVdd {
            target_size: Some((2560, 1440)),
            extra_extended: 0,
        }
    );
    assert_eq!(orch.backend().plug_in_calls, 1);
    assert_eq!(orch.backend().owned_guard_count(), 1);
    assert!(!orch.backend().has_saved_topology());

    let snap = orch.apply_display_config(Some(2560), Some(1440), None, None, None, (1920, 1080));
    assert_eq!((snap.current_width, snap.current_height), (2560, 1440));

    // 会话结束确定性关闭：卸载虚拟屏并明确告知跳过临时虚拟屏 1920x1080 回滚
    orch.teardown_for_shutdown();
    assert_eq!(orch.state(), DisplayModeState::Closed);
    assert_eq!(orch.backend().owned_guard_count(), 0);
    assert_eq!(orch.backend().restore_topology_calls, 0);
    assert_eq!(orch.backend().teardown_skip_restore_args, vec![true]);

    // 幂等验证：二次调用不再重复触发任何副作用
    orch.teardown_for_shutdown();
    assert_eq!(orch.backend().teardown_skip_restore_args, vec![true]);
}

#[test]
fn ghost_parsec_0x10_on_startup_is_replaced_with_live_auto_vdd() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::ghost_parsec_0x10(), true);
    orch.prepare_initial_display((1920, 1080));

    // 幽灵 0x10 Parsec 屏绝不能被误判为物理屏或活 Parsec 屏，必须立刻挂载真实活守卫
    assert!(!orch.original_was_physical());
    assert_eq!(orch.state(), DisplayModeState::AutoFallbackVdd);
    assert_eq!(orch.backend().plug_in_calls, 1);
    assert_eq!(orch.backend().owned_guard_count(), 1);
    assert_eq!(
        orch.vdd_snapshot(false).mode,
        VirtualDisplayMode::AutoFallback
    );

    orch.teardown_for_shutdown();
    assert_eq!(orch.backend().teardown_skip_restore_args, vec![true]);
}

#[test]
fn third_party_virtual_display_only_is_taken_over_without_saving_as_physical_topology() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::third_party_only(), true);
    orch.prepare_initial_display((1920, 1080));

    assert!(!orch.original_was_physical());
    assert_eq!(orch.state(), DisplayModeState::AutoFallbackVdd);
    assert_eq!(orch.backend().plug_in_calls, 1);
    assert!(!orch.backend().has_saved_topology());

    orch.enable_exclusive(Some((2560, 1440))).unwrap();
    assert!(!orch.backend().has_saved_topology());

    orch.teardown_for_shutdown();
    assert_eq!(orch.backend().restore_topology_calls, 0);
    assert_eq!(orch.backend().teardown_skip_restore_args, vec![true]);
}

#[test]
fn lock_defer_and_unlock_recovery_restores_bounced_resolution_and_replaces_dead_guard() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::headless(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.enable_exclusive(Some((2560, 1440))).unwrap();
    orch.apply_display_config(Some(2560), Some(1440), None, None, None, (1920, 1080));

    // 1. 切入锁屏安全桌面
    orch.backend_mut().secure_desktop = true;
    orch.on_enter_secure_desktop();
    assert!(matches!(
        orch.state(),
        DisplayModeState::SecureDesktop {
            resume_mode: BaseDisplayMode::ExclusiveVdd {
                target_size: Some((2560, 1440)),
                ..
            },
            ..
        }
    ));

    // 2. 锁屏期主控端下发新目标分辨率 -> 仅暂存，不调用 plug_in
    let plug_before = orch.backend().plug_in_calls;
    let out = orch.enable_exclusive(Some((3420, 2214))).unwrap();
    assert_eq!(out, EnableExclusiveOutcome::DeferredForSecureDesktop);
    assert!(orch.has_deferred_exclusive());
    assert!(orch.is_deferred_for_secure_desktop());
    assert_eq!(orch.backend().plug_in_calls, plug_before);

    // 3. 模拟解锁回 Default 桌面，且 Windows 在锁屏/解锁期间把虚拟屏分辨率回弹成了 1920x1080
    orch.backend_mut().secure_desktop = false;
    orch.backend_mut().current_size = (1920, 1080);
    let action = orch.on_exit_secure_desktop((1920, 1080));
    assert_eq!(action, UnlockRecoveryAction::Ready);
    // 自动检测回弹并立即恢复 2560x1440！
    assert_eq!(orch.backend().current_size, (2560, 1440));
    // 锁屏期间暂存的自定义分辨率请求仍保留给解锁稳定后执行
    assert_eq!(orch.take_deferred_exclusive(), Some(Some((3420, 2214))));

    // 4. 再次锁屏，并模拟锁屏期间 Parsec 虚拟屏意外死掉回落为 0x10 幽灵屏
    orch.backend_mut().secure_desktop = true;
    orch.on_enter_secure_desktop();
    orch.backend_mut().guards[0].alive = false;
    orch.backend_mut().topology = DisplayTopologyProbe {
        active_ghost_virtual_count: 1,
        primary_kind: Some(DisplayPathKind::GhostVirtual),
        available_live_parsec_targets: 0,
        active_unique_desktops: 1,
        ..Default::default()
    };
    orch.backend_mut().current_size = (1920, 1080);
    orch.backend_mut().secure_desktop = false;

    let action2 = orch.on_exit_secure_desktop((1920, 1080));
    assert_eq!(action2, UnlockRecoveryAction::RemountedLiveParsec);
    assert_eq!(orch.backend().owned_guard_count(), 1);
    assert_eq!(orch.backend().current_size, (2560, 1440));
    assert_eq!(
        orch.state(),
        DisplayModeState::ExclusiveVdd {
            target_size: Some((2560, 1440)),
            extra_extended: 0,
        }
    );
}

#[test]
fn physical_monitor_snapshots_and_restores_topology_and_allows_physical_display_teardown() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::default(), true);
    orch.prepare_initial_display((1920, 1080));

    assert!(orch.original_was_physical());
    assert_eq!(orch.state(), DisplayModeState::PhysicalActive);
    assert_eq!(orch.backend().plug_in_calls, 0);

    // 切入独占虚拟屏必须快照物理拓扑
    orch.enable_exclusive(Some((2560, 1440))).unwrap();
    assert!(orch.backend().has_saved_topology());
    assert_eq!(orch.backend().owned_guard_count(), 1);

    // 关闭独占虚拟屏恢复原物理拓扑
    orch.disable_all(false).unwrap();
    assert_eq!(orch.state(), DisplayModeState::PhysicalActive);
    assert_eq!(orch.backend().owned_guard_count(), 0);
    assert_eq!(orch.backend().restore_topology_calls, 1);

    // 再次切入独占虚拟屏并直接断连关闭 -> 确定性关闭栅栏必须先恢复物理拓扑再卸载虚拟屏，
    // 且 original_was_physical == true 传 skip_restore = false（由 DisplaySessionController 按物理屏修改标志决定是否还原）
    orch.enable_exclusive(Some((2560, 1440))).unwrap();
    orch.teardown_for_shutdown();
    assert_eq!(orch.state(), DisplayModeState::Closed);
    assert_eq!(orch.backend().owned_guard_count(), 0);
    assert_eq!(orch.backend().restore_topology_calls, 2);
    assert_eq!(orch.backend().teardown_skip_restore_args, vec![false]);
}

#[test]
fn extended_displays_enforce_cap_and_preserve_primary_vdd_guard() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::default(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.enable_exclusive(Some((2560, 1440))).unwrap();

    // 已有 1 块独占主屏，再加 2 块扩展副屏达到上限 3
    orch.add_extended(Some((1920, 1080))).unwrap();
    orch.add_extended(Some((1920, 1080))).unwrap();
    assert_eq!(
        orch.backend().owned_guard_count(),
        MAX_SESSION_VIRTUAL_DISPLAYS as usize
    );
    assert_eq!(
        orch.state(),
        DisplayModeState::ExclusiveVdd {
            target_size: Some((2560, 1440)),
            extra_extended: 2,
        }
    );
    // 第 4 块应被拒绝
    assert!(orch.add_extended(Some((1920, 1080))).is_err());

    // 移除扩展副屏绝不能误删独占主屏守卫 #0
    orch.remove_last_extended().unwrap();
    orch.remove_last_extended().unwrap();
    orch.remove_last_extended().unwrap();
    assert_eq!(orch.backend().owned_guard_count(), 1);
    assert!(orch.is_exclusive());
}

#[test]
fn driver_reload_synchronously_releases_all_guards_and_closed_session_blocks_reenable() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::headless(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.enable_exclusive(Some((2560, 1440))).unwrap();
    assert_eq!(orch.backend().owned_guard_count(), 1);

    // 1. 开始驱动热重载：所有守卫立即可见清零，期间拒绝一切挂载请求
    let (was_excl, pref) = orch.begin_driver_reload();
    assert!(was_excl);
    assert_eq!(pref, Some((2560, 1440)));
    assert_eq!(orch.backend().owned_guard_count(), 0);
    assert!(orch.is_reloading());
    assert!(!orch.request_auto_fallback_vdd("test during reload"));
    assert!(orch.enable_exclusive(pref).is_err());

    // 2. 重载期间如果会话断开 -> 状态迁移至 Closed，finish_driver_reload 后依然保持 Closed 且拒绝重新挂载
    orch.teardown_for_shutdown();
    assert!(orch.is_closed());
    orch.finish_driver_reload();
    assert!(orch.is_closed());
    assert!(orch.enable_exclusive(pref).is_err());
    assert!(orch.add_extended(None).is_err());
    assert!(!orch.request_auto_fallback_vdd("after close"));
}

#[test]
fn reconcile_live_state_cleans_dead_guard_and_resets_exclusive_mode() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::default(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.enable_exclusive(Some((2560, 1440))).unwrap();

    // 模拟驱动重启/异常导致心跳断开
    orch.backend_mut().guards[0].alive = false;
    assert!(orch.reconcile_live_state());
    assert_eq!(orch.state(), DisplayModeState::PhysicalActive);
    assert_eq!(orch.backend().owned_guard_count(), 0);
    assert!(!orch.backend().has_saved_topology());
}

#[test]
fn handle_stale_vdd_guard_protects_pin_unlock_window_and_drops_dead_guard() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::headless(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.backend_mut().guards[0].age_ms = 10_000;

    // 刚退出安全桌面 1.2s 内：绝不拆守卫
    assert!(!orch.handle_stale_vdd_guard(10_000, Some(1_200), true));
    assert_eq!(orch.backend().owned_guard_count(), 1);

    // 离开安全桌面 >= 5s 且持续无输出 >= 6s，且 CCD 中已无活目标 -> 释放陈旧守卫
    orch.backend_mut().topology.available_live_parsec_targets = 0;
    assert!(orch.handle_stale_vdd_guard(6_500, Some(5_500), true));
    assert_eq!(orch.backend().owned_guard_count(), 0);
    assert_eq!(orch.state(), DisplayModeState::PhysicalActive);
}

#[test]
fn reconcile_live_state_protects_live_guard_on_secure_desktop_and_ccd_query_failure() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::headless(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.enable_exclusive(Some((2560, 1440))).unwrap();
    orch.backend_mut().guards[0].age_ms = 10_000;

    // 1. 处于 Winlogon 安全桌面期间，即使 QueryDisplayConfig 返回空目标列表也绝不能误杀活守卫！
    orch.backend_mut().secure_desktop = true;
    orch.on_enter_secure_desktop();
    orch.backend_mut().topology.available_live_parsec_targets = 0;
    orch.backend_mut().topology.primary_kind = None;
    assert!(!orch.reconcile_live_state());
    assert_eq!(orch.backend().owned_guard_count(), 1);
    assert!(matches!(
        orch.state(),
        DisplayModeState::SecureDesktop {
            resume_mode: BaseDisplayMode::ExclusiveVdd { .. },
            ..
        }
    ));

    // 2. 即使在普通桌面下，若 QueryDisplayConfig 返回 ERROR_ACCESS_DENIED (ccd_query_failed=true) 同样绝不误杀！
    orch.backend_mut().secure_desktop = false;
    orch.backend_mut().topology.available_live_parsec_targets = 1;
    orch.backend_mut().topology.primary_kind = Some(DisplayPathKind::LiveParsecVirtual);
    let _ = orch.on_exit_secure_desktop((1920, 1080));
    orch.backend_mut().topology.available_live_parsec_targets = 0;
    orch.backend_mut().topology.primary_kind = None;
    orch.backend_mut().topology.ccd_query_failed = true;
    assert!(!orch.reconcile_live_state());
    assert_eq!(orch.backend().owned_guard_count(), 1);
    assert!(orch.is_exclusive());
}

#[test]
fn closed_orchestrator_rejects_late_display_config_and_restore_mutations() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::default(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.teardown_for_shutdown();
    assert!(orch.is_closed());

    let _ = orch.apply_display_config(Some(2560), Some(1440), None, None, None, (1920, 1080));
    let _ = orch.restore_original_display((1920, 1080));
    assert!(
        orch.backend().apply_config_calls.is_empty(),
        "Closed 状态绝不能再调用底层 apply_display_config"
    );
    assert_eq!(
        orch.backend().restore_original_calls,
        0,
        "Closed 状态绝不能再调用底层 restore_original_display"
    );
}

#[test]
fn auto_fallback_restores_bounced_resolution_and_explicit_exclusive_recovers_without_auto_vdd() {
    // 1. 无头主机处于 AutoFallbackVdd，用户直接 SetDisplayConfig 切到 2560x1440，锁屏解锁被弹回 1080p 后必须恢复 2560x1440
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::headless(), true);
    orch.prepare_initial_display((1920, 1080));
    assert_eq!(orch.state(), DisplayModeState::AutoFallbackVdd);
    orch.apply_display_config(Some(2560), Some(1440), None, None, None, (1920, 1080));
    assert_eq!(orch.backend().current_size, (2560, 1440));

    orch.backend_mut().secure_desktop = true;
    orch.on_enter_secure_desktop();
    orch.backend_mut().current_size = (1920, 1080);
    orch.backend_mut().secure_desktop = false;
    let act = orch.on_exit_secure_desktop((1920, 1080));
    assert_eq!(act, UnlockRecoveryAction::Ready);
    assert_eq!(orch.backend().current_size, (2560, 1440));

    // 2. auto_virtual_display=false 但用户显式开启了 ExclusiveVdd：锁屏期间守卫死亡，解锁后仍应自动重建用户显式独占屏
    let mut manual = DisplayOrchestrator::new(MockDisplayBackend::default(), false);
    manual.prepare_initial_display((1920, 1080));
    manual.enable_exclusive(Some((2560, 1440))).unwrap();
    manual.apply_display_config(Some(2560), Some(1440), None, None, None, (1920, 1080));

    manual.backend_mut().secure_desktop = true;
    manual.on_enter_secure_desktop();
    manual.backend_mut().guards[0].alive = false;
    manual.backend_mut().topology = DisplayTopologyProbe {
        active_ghost_virtual_count: 1,
        primary_kind: Some(DisplayPathKind::GhostVirtual),
        available_live_parsec_targets: 0,
        active_unique_desktops: 1,
        ..Default::default()
    };
    manual.backend_mut().current_size = (1920, 1080);
    manual.backend_mut().secure_desktop = false;

    let act2 = manual.on_exit_secure_desktop((1920, 1080));
    assert_eq!(act2, UnlockRecoveryAction::RemountedLiveParsec);
    assert_eq!(manual.backend().owned_guard_count(), 1);
    assert_eq!(manual.backend().current_size, (2560, 1440));
    assert!(manual.is_exclusive());
}

#[test]
fn enable_exclusive_handles_non_admin_presets_and_propagates_auto_reload_error() {
    // 1. AutoFallbackVdd 已原生支持 2560x1440，即使 presets_ok=false 也不应冗余拔插或重载驱动
    let mut b1 = MockDisplayBackend::headless();
    b1.presets_ok = false;
    let mut orch1 = DisplayOrchestrator::new(b1, true);
    orch1.prepare_initial_display((1920, 1080));
    assert_eq!(orch1.backend().plug_in_calls, 1);
    let out1 = orch1.enable_exclusive(Some((2560, 1440))).unwrap();
    assert_eq!(out1, EnableExclusiveOutcome::Active);
    assert_eq!(orch1.backend().plug_in_calls, 1);
    assert_eq!(orch1.backend().configure_preset_restarts, 0);

    // 2. 非管理员在 AutoFallbackVdd 下请求未支持自定义分辨率 (3420x2214) 且无权写注册表：
    //    原地升级为 ExclusiveVdd 并提示用户点击「修复/重载驱动」，不拔掉现有无头虚拟屏
    let mut b2 = MockDisplayBackend::headless();
    b2.presets_ok = false;
    b2.fail_configure_presets = true;
    let mut orch2 = DisplayOrchestrator::new(b2, true);
    orch2.prepare_initial_display((1920, 1080));
    let out2 = orch2.enable_exclusive(Some((3420, 2214))).unwrap();
    assert_eq!(out2, EnableExclusiveOutcome::Active);
    assert_eq!(orch2.backend().owned_guard_count(), 1);
    assert_eq!(orch2.backend().plug_in_calls, 1);
    assert!(orch2
        .vdd_snapshot(false)
        .last_notice
        .as_deref()
        .is_some_and(|n| n.contains("修复/重载驱动")));

    // 3. 若 auto_reload_and_replug_exclusive 失败（已释放全部守卫并回退 PhysicalActive），
    //    绝不能吞掉错误伪报 Ok(Active)！
    let mut b3 = MockDisplayBackend::headless();
    b3.presets_ok = false;
    b3.fail_force_restart_presets = true;
    let mut orch3 = DisplayOrchestrator::new(b3, true);
    orch3.prepare_initial_display((1920, 1080));
    let err3 = orch3.enable_exclusive(Some((3420, 2214)));
    assert!(err3.is_err(), "driver reload failure must propagate as Err");
    assert_eq!(orch3.state(), DisplayModeState::PhysicalActive);
    assert_eq!(orch3.backend().owned_guard_count(), 0);
}

#[test]
fn driver_reload_finish_allows_reconcile_and_disable_all_preserves_secure_desktop() {
    let mut orch = DisplayOrchestrator::new(MockDisplayBackend::default(), true);
    orch.prepare_initial_display((1920, 1080));
    orch.enable_exclusive(Some((2560, 1440))).unwrap();

    let _ = orch.begin_driver_reload();
    assert!(orch.is_reloading());
    orch.finish_driver_reload();
    assert!(!orch.is_reloading());
    assert!(!orch.is_installing());

    // 重新启用独占屏并切入安全桌面后调用 disable_all(false)，应保持 SecureDesktop 而非丢失锁屏状态
    orch.enable_exclusive(Some((2560, 1440))).unwrap();
    orch.backend_mut().secure_desktop = true;
    orch.on_enter_secure_desktop();
    orch.disable_all(false).unwrap();
    assert_eq!(
        orch.state(),
        DisplayModeState::SecureDesktop {
            resume_mode: BaseDisplayMode::PhysicalActive,
            deferred_exclusive: None,
        }
    );
}
