//! 平台无关的会话隐私屏保与自动锁屏控制器（零 `#[cfg]`，通过 `PrivacyBackend` Trait 隔离 OS FFI）。

use super::{default_platform_backend, CurtainCoverage, PrivacyBackend, PrivacyCurtainHandle};
use my_remote_proto::RemotePrivacyState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 单个已鉴权远控会话的隐私屏保与自动锁屏生命周期管理器
pub struct SessionPrivacyController {
    backend: Box<dyn PrivacyBackend>,
    supports_privacy_curtain: bool,
    supports_auto_lock: bool,
    privacy_curtain_enabled: bool,
    auto_lock_on_disconnect: bool,
    force_lock_now: bool,
    last_notice: Option<String>,
    local_abort_flag: Arc<AtomicBool>,
    finished: bool,
    curtain_runtime: Option<Box<dyn PrivacyCurtainHandle>>,
}

impl SessionPrivacyController {
    pub fn new(
        initial_privacy_curtain: bool,
        initial_auto_lock: bool,
        local_abort_flag: Arc<AtomicBool>,
    ) -> Self {
        Self::with_backend(
            default_platform_backend(),
            initial_privacy_curtain,
            initial_auto_lock,
            local_abort_flag,
        )
    }

    pub(crate) fn with_backend(
        backend: Box<dyn PrivacyBackend>,
        initial_privacy_curtain: bool,
        initial_auto_lock: bool,
        local_abort_flag: Arc<AtomicBool>,
    ) -> Self {
        let supports_privacy_curtain = backend.supports_privacy_curtain();
        let supports_auto_lock = backend.supports_auto_lock();

        let mut ctrl = Self {
            backend,
            supports_privacy_curtain,
            supports_auto_lock,
            privacy_curtain_enabled: false,
            auto_lock_on_disconnect: initial_auto_lock && supports_auto_lock,
            force_lock_now: false,
            last_notice: None,
            local_abort_flag,
            finished: false,
            curtain_runtime: None,
        };

        if initial_privacy_curtain {
            ctrl.set_curtain_internal(true);
        }
        ctrl
    }

    fn set_curtain_internal(&mut self, want: bool) {
        if !want {
            let had_curtain = self.curtain_runtime.is_some();
            if let Some(rt) = self.curtain_runtime.take() {
                rt.shutdown();
            }
            self.privacy_curtain_enabled = false;
            self.last_notice = if had_curtain || self.supports_privacy_curtain {
                Some("已关闭隐私屏保，被控端物理屏幕已恢复显示".to_string())
            } else {
                None
            };
            return;
        }

        if self.curtain_runtime.is_some() {
            self.privacy_curtain_enabled = true;
            return;
        }

        // 实时重探测一次（兼容 macOS 现场授予屏幕录制权限或 Windows DWM 状态变化）
        self.supports_privacy_curtain = self.backend.supports_privacy_curtain();
        if !self.supports_privacy_curtain {
            self.privacy_curtain_enabled = false;
            self.last_notice = Some(self.backend.curtain_unsupported_reason().to_string());
            return;
        }

        match self.backend.start_curtain(self.local_abort_flag.clone()) {
            Ok((rt, notice)) => {
                self.privacy_curtain_enabled = true;
                self.last_notice = Some(notice);
                self.curtain_runtime = Some(rt);
            }
            Err(e) => {
                self.privacy_curtain_enabled = false;
                self.last_notice = Some(format!("开启隐私屏保失败: {e:#}"));
            }
        }
    }

    pub fn apply_config(
        &mut self,
        privacy_curtain: Option<bool>,
        auto_lock_on_disconnect: Option<bool>,
    ) -> RemotePrivacyState {
        if let Some(want_curtain) = privacy_curtain {
            self.set_curtain_internal(want_curtain);
        }
        if let Some(want_lock) = auto_lock_on_disconnect {
            if !self.supports_auto_lock && want_lock {
                self.auto_lock_on_disconnect = false;
                self.last_notice = Some(self.backend.auto_lock_unsupported_reason().to_string());
            } else {
                self.auto_lock_on_disconnect = want_lock;
                if privacy_curtain.is_none() {
                    self.last_notice = Some(if want_lock {
                        "已开启断开后自动锁屏".to_string()
                    } else {
                        "已关闭断开后自动锁屏".to_string()
                    });
                }
            }
        }
        self.snapshot()
    }

    pub fn snapshot(&self) -> RemotePrivacyState {
        let (active, dynamic_notice) = match &self.curtain_runtime {
            Some(rt) => match rt.coverage() {
                CurtainCoverage::Covering => (true, None),
                CurtainCoverage::Suspended { notice } => (false, Some(notice)),
            },
            None => (false, None),
        };

        RemotePrivacyState {
            supports_privacy_curtain: self.supports_privacy_curtain,
            supports_auto_lock: self.supports_auto_lock,
            privacy_curtain_enabled: self.privacy_curtain_enabled,
            privacy_curtain_active: active,
            auto_lock_on_disconnect: self.auto_lock_on_disconnect,
            last_notice: dynamic_notice.or_else(|| self.last_notice.clone()),
        }
    }

    /// 标记本次会话退出时必须立即锁屏（供主控端「锁屏并断开」或被控端现场紧急退出热键调用）
    pub fn arm_immediate_lock_on_exit(&mut self) {
        if self.supports_auto_lock {
            self.force_lock_now = true;
        }
    }

    /// 显示器拓扑发生主动切换后立即同步遮罩窗口，确保虚拟屏免于遮罩开销且物理屏无缝复盖。
    pub fn refresh_curtain_now(&self) {
        if let Some(rt) = &self.curtain_runtime {
            rt.refresh_now();
        }
    }

    /// 执行会话退出收尾：若需锁屏，先保持隐私遮罩不撤除，确认系统进入锁屏后再销毁遮罩窗，彻底杜绝桌面闪现。
    pub fn finish_session(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;

        let should_lock = self.supports_auto_lock
            && (self.auto_lock_on_disconnect
                || self.force_lock_now
                || self.local_abort_flag.load(Ordering::Relaxed));

        if should_lock {
            if let Some(rt) = &self.curtain_runtime {
                rt.prepare_for_system_lock();
            }
            match self.backend.lock_and_confirm() {
                Ok(confirmed) => {
                    tracing::info!(
                        "远控会话结束自动锁屏执行完毕 (confirmed_lock_state={})",
                        confirmed
                    );
                }
                Err(e) => {
                    tracing::warn!("远控会话结束自动锁屏异常: {e:#}");
                }
            }
        }
        if let Some(rt) = self.curtain_runtime.take() {
            rt.shutdown();
        }
    }
}

impl Drop for SessionPrivacyController {
    fn drop(&mut self) {
        self.finish_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::sync::Mutex;

    struct MockCurtain {
        events: Arc<Mutex<Vec<&'static str>>>,
        suspended: Arc<AtomicBool>,
    }

    impl PrivacyCurtainHandle for MockCurtain {
        fn coverage(&self) -> CurtainCoverage {
            if self.suspended.load(Ordering::Relaxed) {
                CurtainCoverage::Suspended {
                    notice: "安全桌面已挂起".to_string(),
                }
            } else {
                CurtainCoverage::Covering
            }
        }

        fn prepare_for_system_lock(&self) {
            self.events.lock().unwrap().push("prepare_lock");
        }

        fn refresh_now(&self) {
            self.events.lock().unwrap().push("refresh");
        }

        fn shutdown(self: Box<Self>) {
            self.events.lock().unwrap().push("shutdown_curtain");
        }
    }

    struct MockBackend {
        supports_curtain: bool,
        supports_lock: bool,
        events: Arc<Mutex<Vec<&'static str>>>,
        suspended: Arc<AtomicBool>,
    }

    impl PrivacyBackend for MockBackend {
        fn supports_privacy_curtain(&self) -> bool {
            self.supports_curtain
        }

        fn supports_auto_lock(&self) -> bool {
            self.supports_lock
        }

        fn curtain_unsupported_reason(&self) -> &'static str {
            "mock_curtain_unsupported"
        }

        fn auto_lock_unsupported_reason(&self) -> &'static str {
            "mock_lock_unsupported"
        }

        fn start_curtain(
            &self,
            _local_abort: Arc<AtomicBool>,
        ) -> Result<(Box<dyn PrivacyCurtainHandle>, String)> {
            self.events.lock().unwrap().push("start_curtain");
            Ok((
                Box::new(MockCurtain {
                    events: self.events.clone(),
                    suspended: self.suspended.clone(),
                }),
                "mock_curtain_started".to_string(),
            ))
        }

        fn lock_and_confirm(&self) -> Result<bool> {
            self.events.lock().unwrap().push("lock_and_confirm");
            Ok(true)
        }
    }

    #[test]
    fn finish_session_locks_before_removing_curtain_and_is_idempotent() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let suspended = Arc::new(AtomicBool::new(false));
        let abort = Arc::new(AtomicBool::new(false));
        let backend = Box::new(MockBackend {
            supports_curtain: true,
            supports_lock: true,
            events: events.clone(),
            suspended: suspended.clone(),
        });

        let mut ctrl = SessionPrivacyController::with_backend(backend, true, true, abort);
        assert!(ctrl.snapshot().privacy_curtain_active);

        suspended.store(true, Ordering::Relaxed);
        let snap = ctrl.snapshot();
        assert!(!snap.privacy_curtain_active);
        assert_eq!(snap.last_notice.as_deref(), Some("安全桌面已挂起"));

        ctrl.refresh_curtain_now();
        ctrl.finish_session();
        // 二次调用与 Drop 必须严格幂等，不可重复锁屏或重复销毁
        ctrl.finish_session();
        drop(ctrl);

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "start_curtain",
                "refresh",
                "prepare_lock",
                "lock_and_confirm",
                "shutdown_curtain"
            ]
        );
    }

    #[test]
    fn emergency_abort_flag_triggers_lock_even_when_auto_lock_off() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let abort = Arc::new(AtomicBool::new(false));
        let backend = Box::new(MockBackend {
            supports_curtain: true,
            supports_lock: true,
            events: events.clone(),
            suspended: Arc::new(AtomicBool::new(false)),
        });

        let mut ctrl = SessionPrivacyController::with_backend(backend, true, false, abort.clone());
        abort.store(true, Ordering::SeqCst);
        ctrl.finish_session();

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "start_curtain",
                "prepare_lock",
                "lock_and_confirm",
                "shutdown_curtain"
            ]
        );
    }
}
