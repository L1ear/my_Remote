//! 被控端显示 / 虚拟屏 / 解锁恢复 / 断连收尾单一权威状态机（平台无关纯逻辑层）
//!
//! 本模块不依赖任何 Win32 / macOS / Linux FFI，也不包含 `#[cfg(windows)]` 分支；
//! 所有 OS 副作用均通过 [`DisplayBackend`] trait 抽象，确保全部状态迁移与回归场景可在任意平台无头单测。

use crate::display_control::DisplayPanelKind;
use crate::win_vdd::{
    decide_stale_vdd_guard_action, DisplayTopologyProbe, ParsecVddConfigStatus,
    StaleVddGuardAction, VirtualDisplayDriverStatus, MAX_SESSION_VIRTUAL_DISPLAYS,
};
use anyhow::{bail, Result};
use my_remote_proto::{RemoteDisplayState, RemoteVirtualDisplayState, VirtualDisplayMode};
use std::time::{Duration, Instant};

/// 处于普通桌面时（或离开安全桌面后需恢复的）基础显示模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseDisplayMode {
    /// 真实物理显示器主导
    PhysicalActive,
    /// 无头 / 模拟屏 / 幽灵屏 / 无物理屏第三方虚拟屏触发的自动兜底 Parsec 虚拟屏
    AutoFallbackVdd,
    /// 用户或自动适配显式启用的独占 Parsec 虚拟主屏
    ExclusiveVdd {
        target_size: Option<(u32, u32)>,
        extra_extended: usize,
    },
    /// 保留物理主屏并叠加若干 Parsec 虚拟扩展副屏
    ExtendedVdd { extended_count: usize },
}

/// `HostDisplayCoordinator` 显式状态机枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayModeState {
    PhysicalActive,
    AutoFallbackVdd,
    ExclusiveVdd {
        target_size: Option<(u32, u32)>,
        extra_extended: usize,
    },
    ExtendedVdd {
        extended_count: usize,
    },
    /// 已切入 Winlogon 锁屏 / 登录页 / UAC 安全桌面
    SecureDesktop {
        resume_mode: BaseDisplayMode,
        deferred_exclusive: Option<Option<(u32, u32)>>,
    },
    /// 刚离开安全桌面，正在重检 PnP+CCD 真实屏并恢复目标模式
    Recovering {
        resume_mode: BaseDisplayMode,
        deferred_exclusive: Option<Option<(u32, u32)>>,
    },
    /// 正在执行 ParsecVDA 驱动安装或 Disable->Enable 热重载（所有会话虚拟屏句柄已清空）
    ReloadingDriver {
        was_exclusive: bool,
        preferred_size: Option<(u32, u32)>,
    },
    /// 会话已进入确定性关闭栅栏，拒绝任何后续虚拟屏挂载或模式切换
    Closed,
}

impl DisplayModeState {
    pub fn is_closed(self) -> bool {
        matches!(self, Self::Closed)
    }

    pub fn is_reloading(self) -> bool {
        matches!(self, Self::ReloadingDriver { .. })
    }

    pub fn is_exclusive(self) -> bool {
        matches!(
            self,
            Self::ExclusiveVdd { .. }
                | Self::SecureDesktop {
                    resume_mode: BaseDisplayMode::ExclusiveVdd { .. },
                    ..
                }
                | Self::Recovering {
                    resume_mode: BaseDisplayMode::ExclusiveVdd { .. },
                    ..
                }
        )
    }

    pub fn is_auto_fallback(self) -> bool {
        matches!(
            self,
            Self::AutoFallbackVdd
                | Self::SecureDesktop {
                    resume_mode: BaseDisplayMode::AutoFallbackVdd,
                    ..
                }
                | Self::Recovering {
                    resume_mode: BaseDisplayMode::AutoFallbackVdd,
                    ..
                }
        )
    }

    pub fn base_mode(self) -> BaseDisplayMode {
        match self {
            Self::PhysicalActive | Self::ReloadingDriver { .. } | Self::Closed => {
                BaseDisplayMode::PhysicalActive
            }
            Self::AutoFallbackVdd => BaseDisplayMode::AutoFallbackVdd,
            Self::ExclusiveVdd {
                target_size,
                extra_extended,
            } => BaseDisplayMode::ExclusiveVdd {
                target_size,
                extra_extended,
            },
            Self::ExtendedVdd { extended_count } => {
                BaseDisplayMode::ExtendedVdd { extended_count }
            }
            Self::SecureDesktop { resume_mode, .. } | Self::Recovering { resume_mode, .. } => {
                resume_mode
            }
        }
    }

    pub fn from_base_mode(base: BaseDisplayMode) -> Self {
        match base {
            BaseDisplayMode::PhysicalActive => Self::PhysicalActive,
            BaseDisplayMode::AutoFallbackVdd => Self::AutoFallbackVdd,
            BaseDisplayMode::ExclusiveVdd {
                target_size,
                extra_extended,
            } => Self::ExclusiveVdd {
                target_size,
                extra_extended,
            },
            BaseDisplayMode::ExtendedVdd { extended_count } => {
                Self::ExtendedVdd { extended_count }
            }
        }
    }
}

/// 虚拟屏守卫运行态快照
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VddGuardStatus {
    pub alive: bool,
    pub age_ms: u64,
}

/// 启用独占虚拟屏的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnableExclusiveOutcome {
    /// 已在普通桌面完成激活或原地升级
    Active,
    /// 当前位于 Winlogon/UAC 安全桌面，已预写注册表并暂存请求待解锁后执行
    DeferredForSecureDesktop,
}

/// 解锁离开安全桌面后 `HostDisplayCoordinator` 给采集层的恢复指令
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockRecoveryAction {
    /// PnP 真实屏或会话活 Parsec 虚拟屏均就绪，采集层可直接单次重建 DXGI
    Ready,
    /// 已清理幽灵/失联虚拟屏并激活或重挂了全新的活 Parsec 虚拟屏，采集层应重建 DXGI 绑定新输出
    RemountedLiveParsec,
    /// 仍处安全桌面、驱动重载中或已关闭，维持 GDI 兜底
    StayGdiFallback,
}

/// 显示与虚拟屏硬件抽象后端（Windows 真实实现 + 跨平台无头 Mock 实现）
pub trait DisplayBackend: Send {
    fn supports_virtual_display(&self) -> bool;
    fn query_driver_status(&self) -> VirtualDisplayDriverStatus;
    fn inspect_vdd_config(&self, preferred: Option<(u32, u32)>) -> ParsecVddConfigStatus;
    fn probe_topology(&self) -> DisplayTopologyProbe;
    fn is_input_desktop_secure(&self) -> bool;
    fn is_console_display_off(&self) -> bool;

    /// 在挂载任何会话虚拟屏前初始化底层显示控制器，准确记录初始主屏是否为真实物理屏
    fn init_display_controller(&mut self, fallback_size: (u32, u32));
    fn original_panel_kind(&self) -> DisplayPanelKind;
    fn primary_supports_mode(&self, width: u32, height: u32) -> bool;

    fn configure_vdd_presets(
        &mut self,
        preferred_size: Option<(u32, u32)>,
        allow_restart: bool,
        force_restart: bool,
    ) -> Result<()>;

    fn snapshot_physical_topology(&mut self) -> bool;
    fn has_saved_topology(&self) -> bool;
    fn clear_saved_topology(&mut self);
    fn restore_physical_topology(&mut self) -> Result<bool>;

    fn owned_guard_count(&self) -> usize;
    fn primary_guard_status(&self) -> Option<VddGuardStatus>;
    fn prune_dead_guards(&mut self) -> usize;

    /// 挂载一块活 Parsec 虚拟屏并设为独占主屏；`replace_existing == true` 时先切到新屏再释放旧守卫（零物理屏闪烁）
    fn plug_in_and_activate_primary(&mut self, replace_existing: bool) -> Result<()>;
    /// 将当前已存在的真实在位 Parsec 目标（已过滤幽灵屏）提升为主屏
    fn activate_existing_parsec_primary(&mut self) -> bool;

    fn add_extended_virtual_display(
        &mut self,
        preferred_size: Option<(u32, u32)>,
    ) -> Result<Option<(u32, u32)>>;
    fn remove_last_extended_virtual_display(&mut self, min_keep: usize) -> Result<bool>;
    fn trim_guards_to(&mut self, keep_count: usize);
    fn drop_all_guards(&mut self);

    fn display_snapshot(&self, fallback_size: (u32, u32)) -> RemoteDisplayState;
    fn apply_display_config(
        &mut self,
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
        fallback_size: (u32, u32),
    ) -> RemoteDisplayState;
    fn restore_original_display(&mut self, fallback_size: (u32, u32)) -> RemoteDisplayState;
    fn teardown_display_controller(&mut self, skip_restore_for_temporary_vdd: bool);

    fn sleep_ms(&self, ms: u64);
}

fn validate_preferred_size(size: Option<(u32, u32)>) -> Option<(u32, u32)> {
    size.filter(|&(w, h)| (800..=7680).contains(&w) && (600..=4320).contains(&h))
}

/// 纯逻辑单一权威显示/虚拟屏协调状态机
pub struct DisplayOrchestrator<B: DisplayBackend> {
    backend: B,
    auto_virtual_display: bool,
    state: DisplayModeState,
    original_was_physical: bool,
    initialized: bool,
    driver_installing: bool,
    last_notice: Option<String>,
    last_preferred_size: Option<(u32, u32)>,
    pending_deferred_exclusive: Option<Option<(u32, u32)>>,
    last_auto_vdd_attempt: Option<Instant>,
    last_auto_reload_at: Option<Instant>,
    last_parsec_activate_attempt: Option<Instant>,
}

impl<B: DisplayBackend> DisplayOrchestrator<B> {
    pub fn new(backend: B, auto_virtual_display: bool) -> Self {
        Self {
            backend,
            auto_virtual_display,
            state: DisplayModeState::PhysicalActive,
            original_was_physical: false,
            initialized: false,
            driver_installing: false,
            last_notice: None,
            last_preferred_size: None,
            pending_deferred_exclusive: None,
            last_auto_vdd_attempt: None,
            last_auto_reload_at: None,
            last_parsec_activate_attempt: None,
        }
    }

    pub fn state(&self) -> DisplayModeState {
        self.state
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn auto_virtual_display_enabled(&self) -> bool {
        self.auto_virtual_display
    }

    pub fn original_was_physical(&self) -> bool {
        self.original_was_physical
    }

    pub fn is_closed(&self) -> bool {
        self.state.is_closed()
    }

    pub fn is_reloading(&self) -> bool {
        self.state.is_reloading()
    }

    pub fn is_installing(&self) -> bool {
        self.driver_installing
    }

    pub fn is_exclusive(&self) -> bool {
        self.state.is_exclusive()
    }

    pub fn is_auto_fallback(&self) -> bool {
        self.state.is_auto_fallback()
    }

    pub fn has_owned_guards(&self) -> bool {
        self.backend.owned_guard_count() > 0
    }

    pub fn primary_guard_status(&self) -> Option<VddGuardStatus> {
        self.backend.primary_guard_status()
    }

    pub fn last_preferred_size(&self) -> Option<(u32, u32)> {
        self.last_preferred_size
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

    pub fn has_deferred_exclusive(&self) -> bool {
        self.pending_deferred_exclusive.is_some()
            || matches!(
                self.state,
                DisplayModeState::SecureDesktop {
                    deferred_exclusive: Some(_),
                    ..
                } | DisplayModeState::Recovering {
                    deferred_exclusive: Some(_),
                    ..
                }
            )
    }

    pub fn is_deferred_for_secure_desktop(&self) -> bool {
        matches!(
            self.state,
            DisplayModeState::SecureDesktop {
                deferred_exclusive: Some(_),
                ..
            }
        )
    }

    pub fn take_deferred_exclusive(&mut self) -> Option<Option<(u32, u32)>> {
        if let Some(req) = self.pending_deferred_exclusive.take() {
            return Some(req);
        }
        match &mut self.state {
            DisplayModeState::SecureDesktop {
                deferred_exclusive, ..
            }
            | DisplayModeState::Recovering {
                deferred_exclusive, ..
            } => deferred_exclusive.take(),
            _ => None,
        }
    }

    fn sync_extra_extended_count(&mut self) {
        let count = self.backend.owned_guard_count();
        match &mut self.state {
            DisplayModeState::ExclusiveVdd { extra_extended, .. } => {
                *extra_extended = count.saturating_sub(1);
            }
            DisplayModeState::ExtendedVdd { extended_count } => {
                if count == 0 {
                    self.state = DisplayModeState::PhysicalActive;
                } else {
                    *extended_count = count;
                }
            }
            DisplayModeState::SecureDesktop { resume_mode, .. }
            | DisplayModeState::Recovering { resume_mode, .. } => match resume_mode {
                BaseDisplayMode::ExclusiveVdd { extra_extended, .. } => {
                    *extra_extended = count.saturating_sub(1);
                }
                BaseDisplayMode::ExtendedVdd { extended_count } => {
                    if count == 0 {
                        *resume_mode = BaseDisplayMode::PhysicalActive;
                    } else {
                        *extended_count = count;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// 会话启动第一步：必须在创建 `DxgiCapturer` 之前调用！
    /// 先采样主机原始显示器状态（物理屏 vs 无头/幽灵屏/第三方虚拟屏），再决定是否挂载 `AutoFallbackVdd`。
    pub fn prepare_initial_display(&mut self, fallback_size: (u32, u32)) {
        if self.state.is_closed() || self.initialized {
            return;
        }
        self.initialized = true;
        self.backend.init_display_controller(fallback_size);

        let probe = self.backend.probe_topology();
        let on_secure = self.backend.is_input_desktop_secure();
        self.original_was_physical = probe.active_real_physical_count > 0
            && self.backend.original_panel_kind() == DisplayPanelKind::Physical;

        let should_mount_auto = self.auto_virtual_display
            && self.backend.supports_virtual_display()
            && self.backend.query_driver_status().is_ready()
            && (probe.needs_auto_vdd_takeover()
                || (on_secure
                    && (!probe.has_live_primary() || self.backend.is_console_display_off())));

        let mut base = BaseDisplayMode::PhysicalActive;
        if should_mount_auto {
            tracing::info!(
                "HostDisplayCoordinator 启动初始化：检测到主机无真实物理主屏或处于幽灵/模拟/关屏态 (probe={:?}, secure={})，立即挂载并激活活 Parsec 虚拟屏...",
                probe,
                on_secure
            );
            match self.backend.plug_in_and_activate_primary(false) {
                Ok(()) => {
                    base = BaseDisplayMode::AutoFallbackVdd;
                }
                Err(e) => {
                    tracing::warn!("启动初始化自动挂载 Parsec 虚拟屏失败: {e:#}");
                }
            }
        }

        self.state = if on_secure {
            DisplayModeState::SecureDesktop {
                resume_mode: base,
                deferred_exclusive: None,
            }
        } else {
            DisplayModeState::from_base_mode(base)
        };
    }

    /// 采集层请求在无输出/熄屏/模拟屏/幽灵屏/第三方虚拟屏时挂载 `AutoFallbackVdd`
    pub fn request_auto_fallback_vdd(&mut self, reason: &str) -> bool {
        if !self.auto_virtual_display
            || self.state.is_closed()
            || self.state.is_reloading()
            || !self.backend.supports_virtual_display()
            || !self.backend.query_driver_status().is_ready()
        {
            return false;
        }
        if self.backend.owned_guard_count() > 0 {
            return false;
        }
        if self
            .last_auto_vdd_attempt
            .is_some_and(|t| t.elapsed() < Duration::from_secs(4))
        {
            return false;
        }
        self.last_auto_vdd_attempt = Some(Instant::now());

        tracing::info!("{reason}，HostDisplayCoordinator 正在挂载并激活 Parsec 60fps 虚拟显示器...");
        match self.backend.plug_in_and_activate_primary(false) {
            Ok(()) => {
                self.state = match self.state {
                    DisplayModeState::SecureDesktop {
                        deferred_exclusive, ..
                    } => DisplayModeState::SecureDesktop {
                        resume_mode: BaseDisplayMode::AutoFallbackVdd,
                        deferred_exclusive,
                    },
                    DisplayModeState::Recovering {
                        deferred_exclusive, ..
                    } => DisplayModeState::Recovering {
                        resume_mode: BaseDisplayMode::AutoFallbackVdd,
                        deferred_exclusive,
                    },
                    _ => DisplayModeState::AutoFallbackVdd,
                };
                true
            }
            Err(e) => {
                tracing::warn!("HostDisplayCoordinator 自动挂载 Parsec 虚拟显示器失败: {e:#}");
                false
            }
        }
    }

    /// 采集层检测到切入安全桌面（Winlogon 锁屏 / 登录页 / UAC）时调用
    pub fn on_enter_secure_desktop(&mut self) {
        if self.state.is_closed() || self.state.is_reloading() {
            return;
        }
        if !matches!(self.state, DisplayModeState::SecureDesktop { .. }) {
            let resume_mode = self.state.base_mode();
            let deferred = self.pending_deferred_exclusive.take();
            tracing::info!(
                "HostDisplayCoordinator 状态迁移: {:?} -> SecureDesktop (resume={:?})",
                self.state,
                resume_mode
            );
            self.state = DisplayModeState::SecureDesktop {
                resume_mode,
                deferred_exclusive: deferred,
            };
        }

        // 锁屏期间若无真实在位主屏或显示器熄屏，且尚无虚拟屏守卫，立即挂载兜底虚拟屏防黑屏
        if self.auto_virtual_display
            && self.backend.supports_virtual_display()
            && self.backend.query_driver_status().is_ready()
            && self.backend.owned_guard_count() == 0
        {
            let probe = self.backend.probe_topology();
            let display_off = self.backend.is_console_display_off();
            if !probe.has_live_primary() || display_off {
                let reason = if display_off {
                    "锁屏安全桌面期间检测到远端显示器处于熄屏/关闭态"
                } else {
                    "锁屏安全桌面期间检测到远端无真实在位主显示器"
                };
                let _ = self.request_auto_fallback_vdd(reason);
            }
        }
    }

    /// 采集层检测到离开安全桌面（Winlogon -> Default）时调用：
    /// 统一完成 PnP+CCD 重检、幽灵屏清理/重建、以及独占虚拟屏目标分辨率防 1080p 回弹恢复。
    pub fn on_exit_secure_desktop(&mut self, fallback_size: (u32, u32)) -> UnlockRecoveryAction {
        if self.state.is_closed() || self.state.is_reloading() {
            return UnlockRecoveryAction::StayGdiFallback;
        }
        if self.backend.is_input_desktop_secure() {
            return UnlockRecoveryAction::StayGdiFallback;
        }

        let (resume_mode, deferred_exclusive) = match self.state {
            DisplayModeState::SecureDesktop {
                resume_mode,
                deferred_exclusive,
            }
            | DisplayModeState::Recovering {
                resume_mode,
                deferred_exclusive,
            } => (resume_mode, deferred_exclusive),
            other => (other.base_mode(), self.pending_deferred_exclusive.take()),
        };

        // 显式进入 Recovering 状态，统一收敛解锁后的拓扑与分辨率
        self.state = DisplayModeState::Recovering {
            resume_mode,
            deferred_exclusive,
        };
        if let Some(req) = deferred_exclusive {
            self.pending_deferred_exclusive = Some(req);
        }

        let _ = self.backend.prune_dead_guards();
        let probe = self.backend.probe_topology();
        let expects_parsec = matches!(
            resume_mode,
            BaseDisplayMode::AutoFallbackVdd | BaseDisplayMode::ExclusiveVdd { .. }
        );
        let need_parsec_recovery = expects_parsec || probe.needs_auto_vdd_takeover();

        let (final_mode, action) = if need_parsec_recovery {
            if probe.has_live_parsec_primary() && self.backend.owned_guard_count() > 0 {
                // 活 Parsec 虚拟屏在锁屏/解锁期间保持完好：仅校验分辨率是否被 Windows 回弹到 1080p
                self.reapply_session_target_if_bounced(resume_mode, fallback_size);
                (resume_mode, UnlockRecoveryAction::Ready)
            } else if self.backend.owned_guard_count() > 0
                && self.backend.activate_existing_parsec_primary()
            {
                self.reapply_session_target_if_bounced(resume_mode, fallback_size);
                (resume_mode, UnlockRecoveryAction::RemountedLiveParsec)
            } else if (self.auto_virtual_display || expects_parsec)
                && self.backend.supports_virtual_display()
                && self.backend.query_driver_status().is_ready()
            {
                // 锁屏解锁后发现 Parsec 守卫失效或落入 0x10 幽灵屏/模拟屏：立即释放死守卫并重挂活虚拟屏
                tracing::warn!(
                    "HostDisplayCoordinator 解锁恢复：检测到缺失活 Parsec 主屏或落入幽灵/模拟屏 (probe={:?}, guards={})，正在重建活虚拟屏...",
                    probe,
                    self.backend.owned_guard_count()
                );
                self.backend.drop_all_guards();
                match self.backend.plug_in_and_activate_primary(false) {
                    Ok(()) => {
                        let recovered_mode = match resume_mode {
                            BaseDisplayMode::ExclusiveVdd { target_size, .. } => {
                                BaseDisplayMode::ExclusiveVdd {
                                    target_size,
                                    extra_extended: 0,
                                }
                            }
                            _ => BaseDisplayMode::AutoFallbackVdd,
                        };
                        self.reapply_session_target_if_bounced(recovered_mode, fallback_size);
                        (recovered_mode, UnlockRecoveryAction::RemountedLiveParsec)
                    }
                    Err(e) => {
                        tracing::warn!("解锁恢复重建 Parsec 虚拟屏失败: {e:#}");
                        (BaseDisplayMode::PhysicalActive, UnlockRecoveryAction::Ready)
                    }
                }
            } else {
                (BaseDisplayMode::PhysicalActive, UnlockRecoveryAction::Ready)
            }
        } else {
            (resume_mode, UnlockRecoveryAction::Ready)
        };

        self.state = DisplayModeState::from_base_mode(final_mode);
        self.sync_extra_extended_count();
        tracing::info!(
            "HostDisplayCoordinator 解锁恢复完成: Recovering -> {:?} (action={:?})",
            self.state,
            action
        );
        action
    }

    fn reapply_session_target_if_bounced(
        &mut self,
        mode: BaseDisplayMode,
        fallback_size: (u32, u32),
    ) {
        let target = match mode {
            BaseDisplayMode::ExclusiveVdd { target_size, .. } => {
                target_size.or(self.last_preferred_size)
            }
            BaseDisplayMode::AutoFallbackVdd => self.last_preferred_size,
            _ => None,
        };
        if let Some((tw, th)) = target {
            let snap = self.backend.display_snapshot(fallback_size);
            if (snap.current_width, snap.current_height) != (tw, th)
                && self.backend.primary_supports_mode(tw, th)
            {
                tracing::info!(
                    "解锁恢复检测到会话虚拟屏分辨率由 {}×{} 回弹，立即恢复会话目标分辨率 {tw}×{th}",
                    snap.current_width,
                    snap.current_height
                );
                let _ = self.backend.apply_display_config(
                    Some(tw),
                    Some(th),
                    None,
                    None,
                    None,
                    fallback_size,
                );
            }
        }
    }

    /// 采集层在 DXGI 恢复持续无输出时调用：统一处理死守卫释放与温和激活，绝不绕过状态机直接拆守卫
    pub fn handle_stale_vdd_guard(
        &mut self,
        continuous_no_output_ms: u64,
        since_secure_exit_ms: Option<u64>,
        confirmed_default_desktop: bool,
    ) -> bool {
        if self.state.is_closed() || self.state.is_reloading() {
            return false;
        }
        let Some(st) = self.backend.primary_guard_status() else {
            return false;
        };
        match decide_stale_vdd_guard_action(
            st.alive,
            st.age_ms,
            continuous_no_output_ms,
            since_secure_exit_ms,
        ) {
            StaleVddGuardAction::DropDead => {
                tracing::info!("HostDisplayCoordinator 检测到虚拟屏心跳已断开，释放死守卫准备重连");
                self.backend.drop_all_guards();
                self.backend.clear_saved_topology();
                self.state = match self.state {
                    DisplayModeState::SecureDesktop {
                        deferred_exclusive, ..
                    } => DisplayModeState::SecureDesktop {
                        resume_mode: BaseDisplayMode::PhysicalActive,
                        deferred_exclusive,
                    },
                    _ => DisplayModeState::PhysicalActive,
                };
                true
            }
            StaleVddGuardAction::Keep => {
                if confirmed_default_desktop
                    && continuous_no_output_ms >= 1_500
                    && !self.backend.probe_topology().has_live_parsec_primary()
                    && self
                        .last_parsec_activate_attempt
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
                {
                    self.last_parsec_activate_attempt = Some(Instant::now());
                    return self.backend.activate_existing_parsec_primary();
                }
                false
            }
            StaleVddGuardAction::TryActivateOrReset => {
                if self.backend.activate_existing_parsec_primary() {
                    return true;
                }
                tracing::warn!(
                    "HostDisplayCoordinator 检测到虚拟屏在普通桌面持续无输出超过 6 秒且无法激活，释放陈旧守卫准备重新挂载..."
                );
                self.backend.drop_all_guards();
                self.backend.clear_saved_topology();
                self.state = DisplayModeState::PhysicalActive;
                true
            }
        }
    }

    /// 清理因驱动重载/热插拔失效的心跳守卫并对齐系统真实 CCD 状态
    pub fn reconcile_live_state(&mut self) -> bool {
        if self.driver_installing || self.state.is_reloading() || self.state.is_closed() {
            return false;
        }
        let prev_state = self.state;
        let prev_guards = self.backend.owned_guard_count();
        let pruned = self.backend.prune_dead_guards();

        if pruned > 0 && self.backend.owned_guard_count() == 0 {
            self.backend.clear_saved_topology();
            self.state = match self.state {
                DisplayModeState::SecureDesktop {
                    deferred_exclusive, ..
                } => DisplayModeState::SecureDesktop {
                    resume_mode: BaseDisplayMode::PhysicalActive,
                    deferred_exclusive,
                },
                _ => DisplayModeState::PhysicalActive,
            };
            if prev_state.is_exclusive() {
                self.last_notice = Some(
                    "检测到虚拟显示器心跳已断开，已同步重置状态；可重新点击「仅用虚拟屏」"
                        .to_string(),
                );
            }
            return true;
        }

        if let Some(st) = self.backend.primary_guard_status() {
            let on_secure = matches!(self.state, DisplayModeState::SecureDesktop { .. })
                || self.backend.is_input_desktop_secure();
            if st.age_ms >= 3_500 && !on_secure {
                let probe = self.backend.probe_topology();
                if !probe.ccd_query_failed {
                    let targets_gone = probe.available_live_parsec_targets == 0;
                    let exclusive_lost = self.state.is_exclusive()
                        && !probe.has_live_parsec_primary()
                        && self.backend.owned_guard_count() == 1;
                    if targets_gone || exclusive_lost {
                        tracing::warn!(
                            "HostDisplayCoordinator 巡检发现 Parsec 虚拟屏已从真实 CCD 拓扑中消失 (state={:?}, guards={}, targets_gone={})，自动释放残留句柄",
                            self.state,
                            self.backend.owned_guard_count(),
                            targets_gone
                        );
                        self.backend.drop_all_guards();
                        self.backend.clear_saved_topology();
                        self.state = DisplayModeState::PhysicalActive;
                        self.last_notice = Some(
                            "检测到虚拟显示器已被系统意外移除，已同步重置状态；可重新点击「仅用虚拟屏」"
                                .to_string(),
                        );
                        return true;
                    }
                }
            }
        }

        self.sync_extra_extended_count();
        prev_state != self.state || prev_guards != self.backend.owned_guard_count()
    }

    fn auto_reload_and_replug_exclusive(&mut self, pw: u32, ph: u32) -> Result<bool> {
        if self.state.is_closed()
            || self
                .last_auto_reload_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(30))
        {
            return Ok(false);
        }
        self.last_auto_reload_at = Some(Instant::now());
        tracing::info!(
            "Parsec 虚拟屏尚未暴露目标模式 {pw}×{ph}，由 HostDisplayCoordinator 执行安全驱动热重载..."
        );
        self.state = DisplayModeState::ReloadingDriver {
            was_exclusive: true,
            preferred_size: Some((pw, ph)),
        };
        // 单一拥有者优势：立即释放全部虚拟屏句柄，零全局 AtomicUsize 轮询！
        self.backend.drop_all_guards();
        let cfg_res = self.backend.configure_vdd_presets(Some((pw, ph)), true, true);
        if self.state.is_closed() {
            return Ok(false);
        }
        if let Err(e) = cfg_res {
            self.state = DisplayModeState::PhysicalActive;
            return Err(e);
        }
        if let Err(e) = self.backend.plug_in_and_activate_primary(false) {
            if !self.state.is_closed() {
                self.state = DisplayModeState::PhysicalActive;
            }
            return Err(e);
        }
        self.state = DisplayModeState::ExclusiveVdd {
            target_size: Some((pw, ph)),
            extra_extended: 0,
        };
        Ok(true)
    }

    /// 启用或升级「仅用虚拟屏」独占主屏模式：
    /// - 若当前处于 `AutoFallbackVdd` 且目标分辨率已支持，原地零闪烁升级为 `ExclusiveVdd`（不重复挂载第二块虚拟屏！）；
    /// - 若当前处于安全桌面，仅预写注册表并暂存请求待解锁进入普通桌面后自动执行。
    pub fn enable_exclusive(
        &mut self,
        preferred_size: Option<(u32, u32)>,
    ) -> Result<EnableExclusiveOutcome> {
        if self.state.is_closed() {
            bail!("远控会话已结束，取消启用独占虚拟屏");
        }
        if self.state.is_reloading() {
            bail!("虚拟显示器驱动正在重载中，请稍候再试");
        }
        if !self.backend.supports_virtual_display() {
            bail!("当前远端平台不支持虚拟显示器功能");
        }

        let valid_preferred = validate_preferred_size(preferred_size);
        if let Some(sz) = valid_preferred {
            self.last_preferred_size = Some(sz);
        }
        let _ = self.reconcile_live_state();

        if !self.backend.query_driver_status().is_ready() {
            let msg = "远端虚拟屏驱动未就绪，请检查设备是否被禁用或尚未安装";
            self.last_notice = Some(msg.to_string());
            bail!("{msg}");
        }

        // 锁屏 / UAC 安全桌面期间绝不调用 SetDisplayConfig 或热插第二块虚拟屏
        if self.backend.is_input_desktop_secure()
            || matches!(self.state, DisplayModeState::SecureDesktop { .. })
        {
            if let Some(sz) = valid_preferred {
                if let Err(e) = self.backend.configure_vdd_presets(Some(sz), false, false) {
                    tracing::debug!("锁屏期间预写 Parsec VDD 分辨率注册表失败: {e:#}");
                }
            }
            let resume_mode = self.state.base_mode();
            self.pending_deferred_exclusive = Some(valid_preferred);
            self.state = DisplayModeState::SecureDesktop {
                resume_mode,
                deferred_exclusive: Some(valid_preferred),
            };
            self.last_notice = Some(
                "远端正处于锁屏界面，已暂存虚拟屏分辨率适配，解锁进入桌面后自动生效".to_string(),
            );
            return Ok(EnableExclusiveOutcome::DeferredForSecureDesktop);
        }
        self.pending_deferred_exclusive = None;

        // 仅当当前活动主屏尚不支持目标分辨率时才需要写入预置并热插/重载；若已直接支持则原地复用零闪烁！
        let need_refresh_for_preferred =
            valid_preferred.is_some_and(|(w, h)| !self.backend.primary_supports_mode(w, h));

        let probe = self.backend.probe_topology();

        // 1. 已处于独占虚拟屏模式
        if let DisplayModeState::ExclusiveVdd {
            target_size: prev_target,
            extra_extended,
        } = self.state
        {
            if probe.has_live_parsec_primary() && self.backend.owned_guard_count() > 0 {
                if !need_refresh_for_preferred {
                    self.state = DisplayModeState::ExclusiveVdd {
                        target_size: valid_preferred.or(prev_target),
                        extra_extended,
                    };
                    self.last_notice = Some("当前已处于「仅使用虚拟屏」模式".to_string());
                    return Ok(EnableExclusiveOutcome::Active);
                }
                let Some((pw, ph)) = valid_preferred else {
                    return Ok(EnableExclusiveOutcome::Active);
                };
                if let Err(e) = self
                    .backend
                    .configure_vdd_presets(Some((pw, ph)), false, false)
                {
                    tracing::warn!("刷新自定义虚拟屏预置 {pw}×{ph} 失败: {e:#}");
                    if !self.backend.inspect_vdd_config(Some((pw, ph))).presets_ok {
                        return Ok(EnableExclusiveOutcome::Active);
                    }
                }
                if let Err(e) = self.backend.plug_in_and_activate_primary(true) {
                    self.last_notice = Some(format!("刷新虚拟屏分辨率挂载失败: {e:#}"));
                    return Err(e);
                }
                self.state = DisplayModeState::ExclusiveVdd {
                    target_size: Some((pw, ph)),
                    extra_extended: 0,
                };
                if !self.backend.primary_supports_mode(pw, ph)
                    && self.backend.inspect_vdd_config(Some((pw, ph))).presets_ok
                {
                    if let Err(e) = self.auto_reload_and_replug_exclusive(pw, ph) {
                        tracing::warn!("刷新独占虚拟屏后自动热重载驱动失败: {e:#}");
                        self.last_notice = Some(format!("自动热重载虚拟屏驱动失败: {e:#}"));
                        return Err(e);
                    }
                }
                self.last_notice = Some(format!(
                    "已更新虚拟屏分辨率预置并适配 {pw}×{ph}（断开自动恢复原显示器）"
                ));
                return Ok(EnableExclusiveOutcome::Active);
            }
            // 状态与系统真实主屏不一致，清空残留守卫重新挂载
            self.backend.drop_all_guards();
            self.backend.clear_saved_topology();
            self.state = DisplayModeState::PhysicalActive;
        }

        // 2. 从 AutoFallbackVdd 原地无闪烁升级为 ExclusiveVdd（同一守卫、绝不重复挂第二块屏！）
        if self.state == DisplayModeState::AutoFallbackVdd
            && self.backend.owned_guard_count() > 0
            && probe.has_live_parsec_primary()
            && probe.active_real_physical_count == 0
            && probe.active_third_party_virtual_count == 0
        {
            if !need_refresh_for_preferred {
                let extra = self.backend.owned_guard_count().saturating_sub(1);
                self.state = DisplayModeState::ExclusiveVdd {
                    target_size: valid_preferred,
                    extra_extended: extra,
                };
                self.last_notice = Some(
                    "已切入「仅使用虚拟屏」（标准 SDR 画面，已复用当前无头虚拟屏）".to_string(),
                );
                return Ok(EnableExclusiveOutcome::Active);
            }
            if let Err(e) = self
                .backend
                .configure_vdd_presets(valid_preferred, false, false)
            {
                tracing::debug!("升级 AutoFallbackVdd 时预写 Parsec VDD 预置表失败: {e:#}");
            }
            if let Some((pw, ph)) = valid_preferred {
                if self.backend.inspect_vdd_config(Some((pw, ph))).presets_ok {
                    if let Err(e) = self.backend.plug_in_and_activate_primary(true) {
                        self.last_notice = Some(format!("刷新虚拟屏分辨率挂载失败: {e:#}"));
                        return Err(e);
                    }
                    self.state = DisplayModeState::ExclusiveVdd {
                        target_size: Some((pw, ph)),
                        extra_extended: 0,
                    };
                    if !self.backend.primary_supports_mode(pw, ph) {
                        if let Err(e) = self.auto_reload_and_replug_exclusive(pw, ph) {
                            tracing::warn!("升级独占虚拟屏后自动热重载驱动失败: {e:#}");
                            self.last_notice = Some(format!("自动热重载虚拟屏驱动失败: {e:#}"));
                            return Err(e);
                        }
                    }
                    self.last_notice = Some(format!(
                        "已更新虚拟屏分辨率预置并适配 {pw}×{ph}（断开自动恢复原显示器）"
                    ));
                    return Ok(EnableExclusiveOutcome::Active);
                }
                // 无管理员权限写入自定义预置：仍将当前无头虚拟屏原地升级为 ExclusiveVdd 以便走就近模式适配
                let extra = self.backend.owned_guard_count().saturating_sub(1);
                self.state = DisplayModeState::ExclusiveVdd {
                    target_size: valid_preferred,
                    extra_extended: extra,
                };
                self.last_notice = Some(
                    "当前处于无头虚拟屏兜底模式，且虚拟屏尚未写入自定义分辨率预置，请点击「修复/重载驱动」"
                        .to_string(),
                );
                return Ok(EnableExclusiveOutcome::Active);
            }
        }

        // 3. 从 PhysicalActive / ExtendedVdd / 无头状态切换为独占 Parsec 虚拟屏
        let can_restart =
            self.backend.owned_guard_count() == 0 && probe.available_live_parsec_targets == 0;
        if let Err(e) = self
            .backend
            .configure_vdd_presets(valid_preferred, can_restart, false)
        {
            tracing::warn!("预配置 Parsec VDD 注册表/重载未成功: {e:#}");
        }

        // 仅当主机存在真实物理屏时才快照原物理拓扑（绝不将第三方虚拟屏或幽灵屏当作“待恢复物理屏”）
        if !self.backend.has_saved_topology() && probe.active_real_physical_count > 0 {
            let _ = self.backend.snapshot_physical_topology();
        }

        let activated = if self.backend.owned_guard_count() == 0 {
            self.backend.plug_in_and_activate_primary(false)
        } else if !self.backend.activate_existing_parsec_primary() {
            self.backend.plug_in_and_activate_primary(true)
        } else {
            Ok(())
        };

        if let Err(e) = activated {
            self.last_notice = Some(format!("切换「仅使用虚拟屏」失败: {e:#}"));
            return Err(e);
        }

        let extra = self.backend.owned_guard_count().saturating_sub(1);
        self.state = DisplayModeState::ExclusiveVdd {
            target_size: valid_preferred,
            extra_extended: extra,
        };

        if let Some((pw, ph)) = valid_preferred {
            if !self.backend.primary_supports_mode(pw, ph)
                && self.backend.inspect_vdd_config(Some((pw, ph))).presets_ok
            {
                if let Err(e) = self.auto_reload_and_replug_exclusive(pw, ph) {
                    tracing::warn!("首次切换虚拟屏后自动热重载驱动失败: {e:#}");
                    self.last_notice = Some(format!("自动热重载虚拟屏驱动失败: {e:#}"));
                    return Err(e);
                }
            }
        }

        self.last_notice = Some(
            "已切入「仅使用虚拟屏」（标准 SDR 画面，原显示器已暂时屏蔽，断开自动恢复）"
                .to_string(),
        );
        Ok(EnableExclusiveOutcome::Active)
    }

    pub fn add_extended(&mut self, preferred_size: Option<(u32, u32)>) -> Result<()> {
        if self.state.is_closed() {
            bail!("远控会话已结束，取消新增虚拟副屏");
        }
        if self.state.is_reloading() {
            bail!("虚拟显示器驱动正在重载中，请稍候再试");
        }
        if !self.backend.supports_virtual_display() {
            bail!("当前远端平台不支持虚拟显示器功能");
        }
        let valid_preferred = validate_preferred_size(preferred_size);
        if let Some(sz) = valid_preferred {
            self.last_preferred_size = Some(sz);
        }
        let _ = self.reconcile_live_state();
        if !self.backend.query_driver_status().is_ready() {
            let msg = "远端虚拟屏驱动未就绪，请检查设备是否被禁用或尚未安装";
            self.last_notice = Some(msg.to_string());
            bail!("{msg}");
        }
        if (self.backend.owned_guard_count() as u32) >= MAX_SESSION_VIRTUAL_DISPLAYS {
            let msg = format!(
                "单次会话最多挂载 {MAX_SESSION_VIRTUAL_DISPLAYS} 块虚拟显示器"
            );
            self.last_notice = Some(msg.clone());
            bail!("{msg}");
        }

        let probe = self.backend.probe_topology();
        let can_restart =
            self.backend.owned_guard_count() == 0 && probe.available_live_parsec_targets == 0;
        if let Err(e) = self
            .backend
            .configure_vdd_presets(valid_preferred, can_restart, false)
        {
            tracing::debug!("预配置 Parsec VDD 注册表未写入（可能非管理员进程）: {e:#}");
        }

        let applied_res = match self.backend.add_extended_virtual_display(valid_preferred) {
            Ok(res) => res,
            Err(e) => {
                self.last_notice = Some(format!("挂载虚拟扩展副屏失败: {e:#}"));
                return Err(e);
            }
        };

        let total = self.backend.owned_guard_count();
        match &mut self.state {
            DisplayModeState::PhysicalActive => {
                self.state = DisplayModeState::ExtendedVdd {
                    extended_count: total,
                };
            }
            DisplayModeState::ExtendedVdd { extended_count } => {
                *extended_count = total;
            }
            DisplayModeState::ExclusiveVdd { extra_extended, .. } => {
                *extra_extended = total.saturating_sub(1);
            }
            _ => {
                self.sync_extra_extended_count();
            }
        }
        let res_note = applied_res
            .map(|(w, h)| format!("（{w}×{h}）"))
            .unwrap_or_default();
        self.last_notice = Some(format!(
            "已新增虚拟扩展副屏{res_note}（当前共 {total} 块虚拟屏，顶部标签可切换或在副屏调整分辨率）"
        ));
        Ok(())
    }

    pub fn remove_last_extended(&mut self) -> Result<()> {
        if self.state.is_closed() || !self.backend.supports_virtual_display() {
            return Ok(());
        }
        let min_keep = usize::from(self.state.is_exclusive() || self.state.is_auto_fallback());
        if self.backend.owned_guard_count() <= min_keep {
            self.last_notice = Some("当前没有可移除的虚拟扩展副屏".to_string());
            return Ok(());
        }
        let _ = self.backend.remove_last_extended_virtual_display(min_keep)?;
        self.sync_extra_extended_count();
        let remaining = self.backend.owned_guard_count();
        self.last_notice = Some(if remaining == 0 {
            "已移除全部虚拟扩展副屏".to_string()
        } else {
            format!("已移除 1 块虚拟副屏（剩余 {remaining} 块虚拟屏）")
        });
        Ok(())
    }

    pub fn disable_all(&mut self, force_for_shutdown: bool) -> Result<()> {
        self.pending_deferred_exclusive = None;
        if let DisplayModeState::SecureDesktop {
            deferred_exclusive, ..
        }
        | DisplayModeState::Recovering {
            deferred_exclusive, ..
        } = &mut self.state
        {
            *deferred_exclusive = None;
        }

        if !self.state.is_exclusive() && self.backend.owned_guard_count() == 0 {
            self.last_notice = None;
            return Ok(());
        }

        if self.state.is_exclusive() || self.backend.has_saved_topology() {
            // 先拔除额外扩展虚拟副屏，仅留主虚拟屏等待原物理拓扑恢复
            if self.backend.owned_guard_count() > 1 {
                self.backend.trim_guards_to(1);
            }

            let physical_restored = match self.backend.restore_physical_topology() {
                Ok(restored) => restored,
                Err(e) => {
                    tracing::warn!("恢复原始显示器拓扑返回异常: {e:#}");
                    false
                }
            };

            // 会话运行中若确实没有可恢复的物理屏，保留主虚拟屏防黑屏
            if !force_for_shutdown && !physical_restored {
                let probe = self.backend.probe_topology();
                if probe.active_real_physical_count == 0
                    && probe.active_third_party_virtual_count == 0
                {
                    self.last_notice = Some(
                        "未检测到可恢复的物理显示器，已保留主虚拟屏以防止黑屏".to_string(),
                    );
                    self.sync_extra_extended_count();
                    return Ok(());
                }
            }

            self.backend.clear_saved_topology();
            self.backend.drop_all_guards();
            self.backend.sleep_ms(200);
            if !self.state.is_closed() {
                self.state = if matches!(self.state, DisplayModeState::SecureDesktop { .. }) {
                    DisplayModeState::SecureDesktop {
                        resume_mode: BaseDisplayMode::PhysicalActive,
                        deferred_exclusive: None,
                    }
                } else {
                    DisplayModeState::PhysicalActive
                };
            }
            self.last_notice = Some("已关闭虚拟屏并恢复原始显示器".to_string());
            return Ok(());
        }

        // 处于 AutoFallbackVdd 且非 shutdown 时防黑屏：无物理屏则保留
        if !force_for_shutdown && self.state.is_auto_fallback() {
            let probe = self.backend.probe_topology();
            if probe.active_real_physical_count == 0 {
                self.last_notice = Some(
                    "未检测到可恢复的物理显示器，已保留无头虚拟屏以防止黑屏".to_string(),
                );
                return Ok(());
            }
        }

        self.backend.drop_all_guards();
        self.backend.sleep_ms(180);
        if !self.state.is_closed() {
            self.state = if matches!(self.state, DisplayModeState::SecureDesktop { .. }) {
                DisplayModeState::SecureDesktop {
                    resume_mode: BaseDisplayMode::PhysicalActive,
                    deferred_exclusive: None,
                }
            } else {
                DisplayModeState::PhysicalActive
            };
        }
        self.last_notice = Some("已卸载全部虚拟显示器".to_string());
        Ok(())
    }

    /// 驱动安装/修复重载前调用：标记 `ReloadingDriver` 并立即同步释放所有会话虚拟屏句柄
    pub fn begin_driver_reload(&mut self) -> (bool, Option<(u32, u32)>) {
        let was_exclusive = self.state.is_exclusive();
        let preferred = self.last_preferred_size;
        if let Err(e) = self.disable_all(true) {
            tracing::warn!("重载驱动前释放会话虚拟屏句柄异常: {e:#}");
        }
        if !self.state.is_closed() {
            self.state = DisplayModeState::ReloadingDriver {
                was_exclusive,
                preferred_size: preferred,
            };
        }
        (was_exclusive, preferred)
    }

    /// 驱动安装/修复重载完成后退出 `ReloadingDriver` 状态（若会话已关闭则保持 `Closed`）
    pub fn finish_driver_reload(&mut self) {
        if let DisplayModeState::ReloadingDriver { .. } = self.state {
            self.state = DisplayModeState::PhysicalActive;
        }
    }

    /// 确定性断连收尾（幂等，由会话关闭栅栏在视频采集工作线程彻底 join 后调用）：
    /// 1. 置为 `Closed`，阻断任何异步任务再启用虚拟屏；
    /// 2. 还原物理 CCD 拓扑并卸载所有会话虚拟屏守卫；
    /// 3. 调用显示控制器 `teardown_for_disconnect(skip_restore_for_temporary_vdd)`：
    ///    若主机初始无真实物理屏，跳过无意义的临时虚拟屏 `restore(1920×1080)`。
    pub fn teardown_for_shutdown(&mut self) {
        if self.state.is_closed() {
            return;
        }
        let had_guards = self.backend.owned_guard_count() > 0;
        let had_exclusive_or_saved =
            self.state.is_exclusive() || self.backend.has_saved_topology();
        self.state = DisplayModeState::Closed;
        self.pending_deferred_exclusive = None;

        if had_exclusive_or_saved {
            if self.backend.owned_guard_count() > 1 {
                self.backend.trim_guards_to(1);
            }
            if self.original_was_physical && self.backend.has_saved_topology() {
                if let Err(e) = self.backend.restore_physical_topology() {
                    tracing::warn!("会话关闭恢复原始物理显示器拓扑异常: {e:#}");
                }
            }
            self.backend.clear_saved_topology();
        }

        if had_guards || self.backend.owned_guard_count() > 0 {
            self.backend.drop_all_guards();
            self.backend.sleep_ms(180);
        }

        let skip_restore_for_temporary_vdd = !self.original_was_physical;
        self.backend
            .teardown_display_controller(skip_restore_for_temporary_vdd);
    }

    pub fn display_snapshot(&self, fallback_size: (u32, u32)) -> RemoteDisplayState {
        self.backend.display_snapshot(fallback_size)
    }

    pub fn apply_display_config(
        &mut self,
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
        fallback_size: (u32, u32),
    ) -> RemoteDisplayState {
        if self.state.is_closed() {
            return self.backend.display_snapshot(fallback_size);
        }
        let snap = self.backend.apply_display_config(
            width,
            height,
            scale_percent,
            restore_on_disconnect,
            drag_wireframe,
            fallback_size,
        );
        // 若在独占/自动虚拟屏状态下成功切换分辨率，同步更新目标分辨率记忆，确保锁屏解锁后防 1080p 回弹！
        if let (Some(w), Some(h)) = (width, height) {
            if (snap.current_width, snap.current_height) == (w, h) {
                self.last_preferred_size = Some((w, h));
                match &mut self.state {
                    DisplayModeState::ExclusiveVdd { target_size, .. } => {
                        *target_size = Some((w, h));
                    }
                    DisplayModeState::SecureDesktop {
                        resume_mode: BaseDisplayMode::ExclusiveVdd { target_size, .. },
                        ..
                    }
                    | DisplayModeState::Recovering {
                        resume_mode: BaseDisplayMode::ExclusiveVdd { target_size, .. },
                        ..
                    } => {
                        *target_size = Some((w, h));
                    }
                    _ => {}
                }
            }
        }
        snap
    }

    pub fn restore_original_display(&mut self, fallback_size: (u32, u32)) -> RemoteDisplayState {
        if self.state.is_closed() {
            return self.backend.display_snapshot(fallback_size);
        }
        self.backend.restore_original_display(fallback_size)
    }

    pub fn vdd_snapshot(&self, primary_is_hdr: bool) -> RemoteVirtualDisplayState {
        if !self.backend.supports_virtual_display() {
            return RemoteVirtualDisplayState {
                supported: false,
                driver_ready: false,
                driver_installing: false,
                driver_version: None,
                mode: VirtualDisplayMode::Off,
                virtual_count: 0,
                max_virtual_displays: MAX_SESSION_VIRTUAL_DISPLAYS,
                can_install_driver: false,
                primary_is_hdr,
                last_notice: self.last_notice.clone(),
            };
        }
        let status = self.backend.query_driver_status();
        let (driver_ready, driver_version) = match status {
            VirtualDisplayDriverStatus::Ready { minor_version } => {
                (true, Some(format!("v0.{minor_version}")))
            }
            _ => (false, None),
        };
        let owned = self.backend.owned_guard_count();
        let mode = if self.state.is_exclusive() {
            VirtualDisplayMode::Exclusive
        } else if self.state.is_auto_fallback() {
            VirtualDisplayMode::AutoFallback
        } else if owned > 0 {
            VirtualDisplayMode::Extended
        } else {
            VirtualDisplayMode::Off
        };
        let virtual_count = owned as u32;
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
}
