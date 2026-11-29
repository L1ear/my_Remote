//! 主工作台原生系统 WebView 宿主（基于 `wry`：Windows WebView2 / macOS WKWebView / Linux WebKitGTK）。
//!
//! 关键工程细节：
//! 1. 静态内嵌 `assets/hub.html` 与 `assets/icon.svg`，首帧注入初始状态 JSON 与主题/平台类名，杜绝白屏闪烁（FOUC）；
//! 2. Windows 下显式指定用户目录 `%APPDATA%\my_Remote\webview2_data` 作为 `WebContext` 数据目录，
//!    确保安装在 `C:\Program Files\...` 只读目录时普通用户进程也能正常创建 WebView2 缓存；
//! 3. 字段声明顺序保持 `webview` 在前、`_web_context` 在后，确保 Drop 时先销毁 `WebView` 再释放 `WebContext`；
//! 4. 状态推送内置 JSON 字符串去重与 `</` 安全转义，远控 60fps 串流期间零多余 IPC 开销。

use super::ipc::{HubUiPayload, WebIpcCommand};
use crate::config::AppConfig;
use crate::engine::GuiWake;
use anyhow::{Context, Result};
use base64::Engine as _;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use winit::window::Window;

const HUB_HTML_TEMPLATE: &str = include_str!("../../assets/hub.html");
const BRAND_ICON_SVG: &[u8] = include_bytes!("../../assets/icon.svg");

/// 转义嵌入 HTML `<script>` 或 JS 字符串字面量中的危险闭合序列与行分隔符
pub fn escape_json_for_script(json: &str) -> String {
    json.replace("</", "<\\/")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// 生成首帧零闪烁完整 HTML 文档
pub fn render_initial_hub_html(payload: &HubUiPayload) -> String {
    let theme_cls = if payload.effective_theme == "light" {
        "t-light"
    } else {
        "t-dark"
    };
    let accent_cls = format!("ac-{}", payload.accent);
    let plat_cls = format!("p-{}", payload.platform);
    let icon_b64 = base64::engine::general_purpose::STANDARD.encode(BRAND_ICON_SVG);
    let icon_uri = format!("data:image/svg+xml;base64,{icon_b64}");
    let raw_json = serde_json::to_string(payload).unwrap_or_else(|_| "null".to_string());
    let safe_json = escape_json_for_script(&raw_json);

    HUB_HTML_TEMPLATE
        .replace("{{INIT_THEME_CLASS}}", theme_cls)
        .replace("{{INIT_ACCENT_CLASS}}", &accent_cls)
        .replace("{{INIT_PLAT_CLASS}}", &plat_cls)
        .replace("{{BRAND_ICON_URI}}", &icon_uri)
        .replace("{{INITIAL_STATE_JSON}}", &safe_json)
}

fn canvas_rgba(light: bool) -> (u8, u8, u8, u8) {
    if light {
        (245, 247, 250, 255) // #F5F7FA
    } else {
        (9, 12, 18, 255) // #090C12
    }
}

pub struct WebViewHub {
    // 注意：webview 必须声明在 _web_context 之前，保证 Drop 时先销毁 WebView 实例
    webview: wry::WebView,
    _web_context: wry::WebContext,
    ipc_queue: Arc<Mutex<VecDeque<WebIpcCommand>>>,
    last_pushed_json: String,
}

impl WebViewHub {
    pub fn new(
        window: &Window,
        initial_payload: &HubUiPayload,
        wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync>,
    ) -> Result<Self> {
        let data_dir = AppConfig::config_path().with_file_name("webview2_data");
        if let Some(parent) = data_dir.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut web_context = wry::WebContext::new(Some(data_dir));

        let ipc_queue: Arc<Mutex<VecDeque<WebIpcCommand>>> = Arc::new(Mutex::new(VecDeque::new()));
        let ipc_queue_cb = ipc_queue.clone();

        let initial_html = render_initial_hub_html(initial_payload);
        let initial_json = serde_json::to_string(initial_payload).unwrap_or_default();
        let is_light = initial_payload.effective_theme == "light";

        let sz = window.inner_size();
        let bounds = wry::Rect {
            position: wry::dpi::PhysicalPosition::new(0, 0).into(),
            size: wry::dpi::PhysicalSize::new(sz.width.max(1), sz.height.max(1)).into(),
        };

        let webview = wry::WebViewBuilder::with_web_context(&mut web_context)
            .with_bounds(bounds)
            .with_background_color(canvas_rgba(is_light))
            .with_devtools(cfg!(debug_assertions))
            .with_html(initial_html)
            .with_ipc_handler(move |req: wry::http::Request<String>| {
                match serde_json::from_str::<WebIpcCommand>(req.body()) {
                    Ok(cmd) => {
                        if let Ok(mut q) = ipc_queue_cb.lock() {
                            q.push_back(cmd);
                        }
                        (wake_fn)(GuiWake::WebIpc);
                    }
                    Err(e) => {
                        tracing::warn!("忽略无法解析的 WebView IPC 指令: {e}");
                    }
                }
            })
            .build(window)
            .context(
                "初始化系统原生 WebView 失败（Windows 需 Edge WebView2 Runtime，Linux 需 libwebkit2gtk-4.1）",
            )?;

        Ok(Self {
            webview,
            _web_context: web_context,
            ipc_queue,
            last_pushed_json: initial_json,
        })
    }

    /// 取出全部待处理的前端 IPC 命令
    pub fn drain_commands(&self) -> Vec<WebIpcCommand> {
        let Ok(mut q) = self.ipc_queue.lock() else {
            return Vec::new();
        };
        q.drain(..).collect()
    }

    /// 向前端推送最新 UI 状态快照（内置去重；`force = true` 时强制下发）
    pub fn push_state(&mut self, payload: &HubUiPayload, force: bool) {
        let Ok(raw_json) = serde_json::to_string(payload) else {
            return;
        };
        if !force && raw_json == self.last_pushed_json {
            return;
        }
        let safe_json = escape_json_for_script(&raw_json);
        let script = format!(
            "if(window.__LUCIDESK_PUSH__)window.__LUCIDESK_PUSH__({safe_json});"
        );
        if self.webview.evaluate_script(&script).is_ok() {
            self.last_pushed_json = raw_json;
        }
    }

    /// 同步宿主窗口客户区物理尺寸到 WebView（跨 DPI 缩放与 Linux X11 尺寸变更时保持严丝合缝）
    pub fn sync_bounds(&self, window: &Window) {
        let sz = window.inner_size();
        if sz.width == 0 || sz.height == 0 {
            return;
        }
        let _ = self.webview.set_bounds(wry::Rect {
            position: wry::dpi::PhysicalPosition::new(0, 0).into(),
            size: wry::dpi::PhysicalSize::new(sz.width, sz.height).into(),
        });
    }

    /// 同步 WebView 可见性（隐藏到系统托盘时挂起合成器，降低后台内存与功耗）
    pub fn set_visible(&self, visible: bool) {
        let _ = self.webview.set_visible(visible);
    }

    /// 同步 WebView 原生底色（切换深浅主题时防止边缘缩放露出异色底）
    pub fn set_background_light(&self, light: bool) {
        let _ = self.webview.set_background_color(canvas_rgba(light));
    }
}
