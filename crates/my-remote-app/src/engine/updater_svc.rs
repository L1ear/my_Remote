//! 引擎侧自动更新检查与下载热替换任务编排（受 `TaskTracker` 统一监管）。

use super::{is_process_elevated, lock_unpoisoned, EngineUiSnapshot, GuiWake};
use crate::service;
use crate::updater::{self, AvailableUpdate, UpdateStatus};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::task::TaskTracker;

pub(super) fn spawn_check_for_updates(
    bg_tasks: &TaskTracker,
    state: Arc<Mutex<EngineUiSnapshot>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    repo: String,
    mirror: String,
    manual: bool,
) {
    lock_unpoisoned(&state).update_status = UpdateStatus::Checking;
    (wake)(GuiWake::StateChanged);

    bg_tasks.spawn(async move {
        match updater::check_for_updates(&repo, &mirror).await {
            Ok(Some(upd)) => {
                let ver = upd.version.clone();
                let mut st = lock_unpoisoned(&state);
                st.update_status = UpdateStatus::Available(upd);
                if manual {
                    st.toast = Some((
                        format!("发现新版本 v{ver}，点击即可一键下载并更新"),
                        false,
                    ));
                }
                drop(st);
                (wake)(GuiWake::StateChanged);
            }
            Ok(None) => {
                let mut st = lock_unpoisoned(&state);
                st.update_status = UpdateStatus::UpToDate {
                    checked_version: updater::CURRENT_VERSION.to_string(),
                };
                if manual {
                    st.toast = Some((
                        format!("当前已是最新版本 v{}", updater::CURRENT_VERSION),
                        false,
                    ));
                }
                drop(st);
                (wake)(GuiWake::StateChanged);
            }
            Err(e) => {
                if manual {
                    let msg = format!("检查更新失败: {e:#}");
                    let mut st = lock_unpoisoned(&state);
                    st.update_status = UpdateStatus::Error(msg.clone());
                    st.toast = Some((msg, true));
                } else {
                    tracing::debug!("后台静默检查更新跳过: {e:#}");
                    lock_unpoisoned(&state).update_status = UpdateStatus::Idle;
                }
                (wake)(GuiWake::StateChanged);
            }
        }
    });
}

pub(super) fn spawn_install_available_update(
    bg_tasks: &TaskTracker,
    state: Arc<Mutex<EngineUiSnapshot>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    upd: AvailableUpdate,
    mirror: String,
) {
    let ver = upd.version.clone();
    let total = upd.asset.size;
    {
        let mut st = lock_unpoisoned(&state);
        st.update_status = UpdateStatus::Downloading {
            version: ver.clone(),
            downloaded: 0,
            total,
        };
    }
    (wake)(GuiWake::StateChanged);

    bg_tasks.spawn(async move {
        let last_ui_tick = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(1)));
        let prog_state = state.clone();
        let prog_wake = wake.clone();
        let prog_ver = ver.clone();
        let prog_tick = last_ui_tick.clone();

        let stage_res = updater::download_and_stage_update(
            &upd,
            &mirror,
            move |downloaded, total| {
                let mut last = lock_unpoisoned(&prog_tick);
                if downloaded >= total || last.elapsed() >= Duration::from_millis(90) {
                    *last = Instant::now();
                    drop(last);
                    lock_unpoisoned(&prog_state).update_status = UpdateStatus::Downloading {
                        version: prog_ver.clone(),
                        downloaded,
                        total,
                    };
                    (prog_wake)(GuiWake::StateChanged);
                }
            },
        )
        .await;

        match stage_res {
            Ok(staged) => {
                let svc_probe = tokio::task::spawn_blocking(|| {
                    let st = service::query_service_state();
                    (st.is_installed(), st.is_active(), is_process_elevated())
                })
                .await;

                let (restart_svc, svc_active, elevated) = match svc_probe {
                    Ok(v) => v,
                    Err(e) => {
                        let msg = format!("更新任务异常: {e}");
                        let mut st = lock_unpoisoned(&state);
                        st.update_status = UpdateStatus::Available(upd);
                        st.toast = Some((msg, true));
                        drop(st);
                        (wake)(GuiWake::StateChanged);
                        return;
                    }
                };

                // 优先走已运行的 root/SYSTEM 系统服务免密更新通道（与 UU 远程一致，零密码/UAC 弹窗）；
                // 若当前运行的是旧版守护进程（尚无 IPC）、直连校验不可达或服务未运行，则无缝回退到原提权弹窗流程。
                if restart_svc && svc_active && !elevated {
                    lock_unpoisoned(&state).update_status = UpdateStatus::Installing {
                        version: ver.clone(),
                        stage: "校验通过，正在通过系统服务执行免密更新并重启...".to_string(),
                    };
                    (wake)(GuiWake::StateChanged);

                    match service::update_ipc::request_daemon_update(&staged, true).await {
                        Ok(()) => {
                            lock_unpoisoned(&state).exit_for_update = true;
                            (wake)(GuiWake::StateChanged);
                            return;
                        }
                        Err(e) => {
                            tracing::info!(
                                "系统服务免密更新通道暂不可用，自动回退到标准提权更新: {e:#}"
                            );
                        }
                    }
                }

                lock_unpoisoned(&state).update_status = UpdateStatus::Installing {
                    version: ver.clone(),
                    stage: "校验通过，正在启动原子更新并重启...".to_string(),
                };
                (wake)(GuiWake::StateChanged);

                let launch_res = tokio::task::spawn_blocking(move || {
                    updater::launch_apply_update_helper(&staged, restart_svc, true, elevated)
                })
                .await;

                match launch_res {
                    Ok(Ok(())) => {
                        lock_unpoisoned(&state).exit_for_update = true;
                        (wake)(GuiWake::StateChanged);
                    }
                    Ok(Err(e)) => {
                        let msg = format!("启动更新安装器失败: {e:#}");
                        let mut st = lock_unpoisoned(&state);
                        st.update_status = UpdateStatus::Available(upd);
                        st.toast = Some((msg, true));
                        drop(st);
                        (wake)(GuiWake::StateChanged);
                    }
                    Err(e) => {
                        let msg = format!("更新任务异常: {e}");
                        let mut st = lock_unpoisoned(&state);
                        st.update_status = UpdateStatus::Available(upd);
                        st.toast = Some((msg, true));
                        drop(st);
                        (wake)(GuiWake::StateChanged);
                    }
                }
            }
            Err(e) => {
                let msg = format!("下载或校验更新失败: {e:#}");
                let mut st = lock_unpoisoned(&state);
                st.update_status = UpdateStatus::Available(upd);
                st.toast = Some((msg, true));
                drop(st);
                (wake)(GuiWake::StateChanged);
            }
        }
    });
}
