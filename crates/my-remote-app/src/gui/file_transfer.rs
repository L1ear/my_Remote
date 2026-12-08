use super::ipc::{self, WebIpcCommand};
use super::state::AppearanceState;
use super::webview_hub::{escape_json_for_script, WebViewHub};
use crate::engine::GuiWake;
use crate::file_transfer::{Client, TransferProgress};
use anyhow::Result;
use my_remote_proto::file_transfer::{Directory, EntryKey};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::{CancellationToken, DropGuard};
use winit::dpi::LogicalSize;
use winit::event_loop::EventLoopWindowTarget;
use winit::window::{Window, WindowBuilder};

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Command {
    List {
        id: u32,
        remote: bool,
        path: Option<String>,
        after: Option<EntryKey>,
    },
    CreateDirectory {
        id: u32,
        remote: bool,
        directory: String,
        name: String,
    },
    Start {
        id: u32,
        upload: bool,
        local: String,
        remote: String,
        name: String,
    },
    SetPaused {
        id: u32,
        paused: bool,
    },
    Cancel {
        id: u32,
    },
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Update {
    Listed {
        id: u32,
        result: Result<Directory, String>,
    },
    DirectoryCreated {
        id: u32,
        result: Result<(), String>,
    },
    Progress {
        id: u32,
        done: u64,
        size: u64,
    },
    Finished {
        id: u32,
        outcome: Outcome,
    },
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Outcome {
    Complete,
    Failed { message: String },
    Canceled,
}

#[derive(Clone)]
struct Reporter {
    updates: mpsc::UnboundedSender<Update>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
}

impl Reporter {
    fn send(&self, update: Update) {
        if self.updates.send(update).is_ok() {
            (self.wake)(GuiWake::FileTransferUpdated);
        }
    }
}

struct Task {
    id: u32,
    pause: watch::Sender<bool>,
    cancel: CancellationToken,
}

pub(super) struct FileTransferWindow {
    pub(super) webview: WebViewHub,
    pub(super) window: Window,
    pub(super) client: Client,
    updates: mpsc::UnboundedReceiver<Update>,
    reporter: Reporter,
    cancel: CancellationToken,
    _cancel_on_drop: DropGuard,
    active: Option<Task>,
}

impl FileTransferWindow {
    pub(super) fn new(
        target: &EventLoopWindowTarget<GuiWake>,
        client: Client,
        host_name: &str,
        appearance: AppearanceState,
        wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    ) -> Result<Self> {
        let window = WindowBuilder::new()
            .with_title("Lucidesk · 文件传输")
            .with_inner_size(LogicalSize::new(1120.0, 680.0))
            .with_min_inner_size(LogicalSize::new(760.0, 490.0))
            .with_window_icon(super::load_window_icon())
            .with_visible(false)
            .build(target)?;
        let light = appearance.effective_light();
        let labels = serde_json::to_string(&[crate::config::local_hostname().as_str(), host_name])?;
        let html = include_str!("../../assets/file_transfer.html")
            .replace("{{THEME}}", if light { "light" } else { "dark" })
            .replace("{{ACCENT}}", ipc::accent_key(appearance.accent))
            .replace("{{DEVICE_NAMES}}", &escape_json_for_script(&labels));
        let webview =
            WebViewHub::with_html(&window, html, light, "webview2_transfer_data", wake.clone())?;
        let (tx, updates) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let view = Self {
            webview,
            window,
            client,
            updates,
            reporter: Reporter { updates: tx, wake },
            _cancel_on_drop: cancel.clone().drop_guard(),
            cancel,
            active: None,
        };
        view.apply_theme(appearance);
        view.show();
        Ok(view)
    }

    pub(super) fn show(&self) {
        self.window.set_minimized(false);
        self.window.set_visible(true);
        self.webview.set_visible(true);
        self.window.focus_window();
        self.webview.focus();
    }

    pub(super) fn hide(&self) {
        self.webview.set_visible(false);
        self.window.set_visible(false);
    }

    pub(super) fn apply_theme(&self, appearance: AppearanceState) {
        let light = appearance.effective_light();
        super::sync_window_theme(&self.window, appearance.theme_mode, light);
        self.webview.set_background_light(light);
        self.webview.evaluate_script(&format!(
            "document.documentElement.dataset.theme='{}';document.documentElement.dataset.accent='{}';",
            if light { "light" } else { "dark" },
            ipc::accent_key(appearance.accent),
        ));
    }

    pub(super) fn process_commands(&mut self, runtime: &Handle) {
        for command in self.webview.drain_commands() {
            let WebIpcCommand::FileTransfer { request } = command else {
                continue;
            };
            let client = self.client.clone();
            let out = self.reporter.clone();
            match request {
                Command::List {
                    id,
                    remote,
                    path,
                    after,
                } => {
                    let stop = self.cancel.clone();
                    runtime.spawn(async move {
                        tokio::select! {
                            _ = stop.cancelled() => {}
                            result = client.list(remote, path, after) => out.send(Update::Listed {
                                id,
                                result: result.map_err(|error| format!("{error:#}")),
                            }),
                        }
                    });
                }
                Command::CreateDirectory {
                    id,
                    remote,
                    directory,
                    name,
                } => {
                    let stop = self.cancel.clone();
                    runtime.spawn(async move {
                        tokio::select! {
                            _ = stop.cancelled() => {}
                            result = client.create_directory(remote, directory, name) => out.send(
                                Update::DirectoryCreated {
                                    id,
                                    result: result.map_err(|error| format!("{error:#}")),
                                },
                            ),
                        }
                    });
                }
                Command::Start {
                    id,
                    upload,
                    local,
                    remote,
                    name,
                } => {
                    if self.active.is_some() {
                        out.send(Update::Finished {
                            id,
                            outcome: Outcome::Failed {
                                message: "已有传输正在进行".into(),
                            },
                        });
                        continue;
                    }
                    let (pause, paused) = watch::channel(false);
                    let cancel = self.cancel.child_token();
                    self.active = Some(Task {
                        id,
                        pause,
                        cancel: cancel.clone(),
                    });
                    runtime.spawn(async move {
                        let progress_out = out.clone();
                        let mut previous = None::<Instant>;
                        let progress = TransferProgress::new(paused, move |done, size| {
                            if done == size
                                || previous
                                    .is_none_or(|last| last.elapsed() >= Duration::from_millis(100))
                            {
                                previous = Some(Instant::now());
                                progress_out.send(Update::Progress { id, done, size });
                            }
                        });
                        let result = client
                            .transfer(upload, local, remote, name, cancel.clone(), progress)
                            .await;
                        let outcome = match result {
                            Ok(()) => Outcome::Complete,
                            Err(_) if cancel.is_cancelled() => Outcome::Canceled,
                            Err(error) => Outcome::Failed {
                                message: format!("{error:#}"),
                            },
                        };
                        out.send(Update::Finished { id, outcome });
                    });
                }
                Command::SetPaused { id, paused } => {
                    if let Some(active) = self.active.as_ref().filter(|task| task.id == id) {
                        let _ = active.pause.send(paused);
                    }
                }
                Command::Cancel { id } => {
                    if let Some(active) = self.active.as_ref().filter(|task| task.id == id) {
                        active.cancel.cancel();
                    }
                }
            }
        }
    }

    pub(super) fn push_updates(&mut self) {
        while let Ok(update) = self.updates.try_recv() {
            if let Update::Finished { id, .. } = &update {
                if self.active.as_ref().is_some_and(|task| task.id == *id) {
                    self.active = None;
                }
            }
            if let Ok(json) = serde_json::to_string(&update) {
                self.webview.evaluate_script(&format!(
                    "window.__lucideskTransferReceive?.({});",
                    escape_json_for_script(&json),
                ));
            }
        }
    }
}
