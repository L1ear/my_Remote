//! 主工作台原生系统 WebView 宿主（基于 `wry`：Windows WebView2 / macOS WKWebView / Linux WebKitGTK）。
//!
//! 关键工程细节：
//! 1. 静态内嵌 `assets/hub.html` 与 `assets/icon.svg`，首帧注入初始状态 JSON 与主题/平台类名，杜绝白屏闪烁（FOUC）；
//! 2. Windows 下显式指定用户目录 `%APPDATA%\my_Remote\webview2_data` 作为 `WebContext` 数据目录，
//!    确保安装在 `C:\Program Files\...` 只读目录时普通用户进程也能正常创建 WebView2 缓存；
//! 3. **macOS 关键防崩**：`winit 0.29` 强假设 `WinitWindow.contentView` 始终为 `WinitView`（失焦回调
//!    `windowDidResignKey:` 会将其强转为 `WinitView` 读取 `_state` ivar）。`wry::WebViewBuilder::build`
//!    会调用 `setContentView` 覆盖 `WinitView`，导致弹出 `osascript` 管理员密码框或 `Cmd+Tab` 失焦瞬间触发
//!    `panic_cannot_unwind` -> `SIGABRT` 闪退！因此在 macOS 下必须使用 `build_as_child` 将 `WKWebView`
//!    作为 `WinitView` 的子视图挂载，并挂载原生 `Edit` 菜单保障 `Cmd+C/V/X/A/Z` 输入框快捷键；
//! 4. 字段声明顺序保持 `webview` 在前、`_web_context` 在后，确保 Drop 时先销毁 `WebView` 再释放 `WebContext`；
//! 5. 状态推送内置 JSON 字符串去重与 `</` 安全转义，远控 60fps 串流期间零多余 IPC 开销。

use super::ipc::{HubUiPayload, WebIpcCommand};
use crate::assistance::QrGrid;
use crate::config::AppConfig;
use crate::engine::GuiWake;
use anyhow::{Context, Result};
use base64::Engine as _;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use winit::window::Window;

const HUB_HTML_TEMPLATE: &str = include_str!("../../assets/hub.html");
const BRAND_ICON_SVG: &[u8] = include_bytes!("../../assets/icon.svg");
const ANDROID_RELEASES_URL: &str = "https://github.com/L1ear/my_Remote/releases";

#[derive(serde::Serialize)]
struct AndroidDownload {
    url: String,
    #[serde(flatten)]
    qr: QrGrid,
    releases_page: bool,
}

fn android_download(configured_url: Option<&str>) -> AndroidDownload {
    let configured = configured_url.and_then(|input| {
        let url = reqwest::Url::parse(input.trim()).ok()?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let qr = QrGrid::encode(url.as_str()).ok()?;
        Some((url.to_string(), qr, false))
    });
    let (url, qr, releases_page) = configured.unwrap_or_else(|| {
        (
            ANDROID_RELEASES_URL.to_owned(),
            QrGrid::encode(ANDROID_RELEASES_URL).expect("the release URL fits in a QR code"),
            true,
        )
    });
    AndroidDownload {
        url,
        qr,
        releases_page,
    }
}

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
    let download = android_download(option_env!("LUCIDESK_ANDROID_DOWNLOAD_URL"));
    let download_json = serde_json::to_string(&download).expect("Android QR data is serializable");
    let initial_script = format!(
        "window.__INITIAL_STATE__ = {safe_json};\nwindow.__ANDROID_DOWNLOAD__ = {};",
        escape_json_for_script(&download_json),
    );

    HUB_HTML_TEMPLATE
        .replace("{{INIT_THEME_CLASS}}", theme_cls)
        .replace("{{INIT_ACCENT_CLASS}}", &accent_cls)
        .replace("{{INIT_PLAT_CLASS}}", &plat_cls)
        .replace("{{BRAND_ICON_URI}}", &icon_uri)
        .replace("{{INITIAL_SCRIPT}}", &initial_script)
}

#[cfg(test)]
#[test]
fn android_download_uses_releases_unless_an_https_url_is_provided() {
    for invalid in [
        None,
        Some("http://example.com/app.apk"),
        Some("https://user@example.com/app.apk"),
    ] {
        let download = android_download(invalid);
        assert_eq!(download.url, ANDROID_RELEASES_URL);
        assert!(download.releases_page);
    }

    let download = android_download(Some(" https://example.com/app.apk "));
    assert_eq!(download.url, "https://example.com/app.apk");
    assert!(!download.releases_page);
    assert_eq!(download.qr.modules.len(), download.qr.size * download.qr.size);
    assert!(download.qr.modules.contains('1'));
    assert!(download.qr.modules.contains('0'));
}

fn canvas_rgba(light: bool) -> (u8, u8, u8, u8) {
    // 与 hub.html 的 `--canvas` 保持一致，避免首帧底色闪烁
    if light {
        (246, 247, 249, 255) // #F6F7F9
    } else {
        (30, 30, 33, 255) // #1E1E21
    }
}

pub struct WebViewHub {
    #[cfg(windows)]
    windows_dpi: Option<windows_dpi::WebViewDpi>,
    // 注意：webview 必须声明在 _web_context 之前，保证 Drop 时先销毁 WebView 实例
    webview: wry::WebView,
    _web_context: wry::WebContext,
    ipc_queue: Arc<Mutex<VecDeque<WebIpcCommand>>>,
    last_pushed_json: String,
    last_bounds: Cell<Option<(u32, u32, u64)>>,
}

impl WebViewHub {
    pub fn new(
        window: &Window,
        initial_payload: &HubUiPayload,
        wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync>,
    ) -> Result<Self> {
        let mut hub = Self::with_html(
            window,
            render_initial_hub_html(initial_payload),
            initial_payload.effective_theme == "light",
            "webview2_data",
            wake_fn,
        )?;
        hub.last_pushed_json = serde_json::to_string(initial_payload).unwrap_or_default();
        Ok(hub)
    }

    pub(super) fn with_html(
        window: &Window,
        html: String,
        is_light: bool,
        data_dir_name: &str,
        wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync>,
    ) -> Result<Self> {
        #[cfg(target_os = "macos")]
        macos_webview_support::ensure_edit_menu();

        let data_dir = AppConfig::config_path().with_file_name(data_dir_name);
        if let Some(parent) = data_dir.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut web_context = wry::WebContext::new(Some(data_dir));

        let ipc_queue: Arc<Mutex<VecDeque<WebIpcCommand>>> = Arc::new(Mutex::new(VecDeque::new()));
        let ipc_queue_cb = ipc_queue.clone();
        let ipc_wake_fn = Arc::clone(&wake_fn);

        let sz = window.inner_size();
        let bounds = wry::Rect {
            position: wry::dpi::PhysicalPosition::new(0, 0).into(),
            size: wry::dpi::PhysicalSize::new(sz.width.max(1), sz.height.max(1)).into(),
        };

        let builder = wry::WebViewBuilder::with_web_context(&mut web_context)
            .with_bounds(bounds)
            .with_accept_first_mouse(true)
            .with_background_color(canvas_rgba(is_light))
            .with_devtools(cfg!(debug_assertions))
            .with_html(html)
            .with_ipc_handler(move |req: wry::http::Request<String>| {
                match serde_json::from_str::<WebIpcCommand>(req.body()) {
                    Ok(cmd) => {
                        if let Ok(mut q) = ipc_queue_cb.lock() {
                            q.push_back(cmd);
                        }
                        ipc_wake_fn(GuiWake::WebIpc);
                    }
                    Err(e) => {
                        tracing::warn!("忽略无法解析的 WebView IPC 指令: {e}");
                    }
                }
            });

        #[cfg(target_os = "macos")]
        let webview = {
            let wv = builder.build_as_child(window).context(
                "初始化 macOS WKWebView 子视图失败",
            )?;
            macos_webview_support::enable_child_autoresize(window);
            let _ = wv.focus();
            wv
        };

        #[cfg(not(target_os = "macos"))]
        let webview = builder.build(window).context(
            "初始化系统原生 WebView 失败（Windows 需 Edge WebView2 Runtime，Linux 需 libwebkit2gtk-4.1）",
        )?;

        #[cfg(windows)]
        if let Err(error) = windows_dpi::disable_browser_accelerator_keys(&webview) {
            tracing::warn!(%error, "无法关闭 WebView2 浏览器内置快捷键（F1/F3/F5）");
        }

        #[cfg(windows)]
        let windows_dpi = match windows_dpi::WebViewDpi::new(&webview, window.scale_factor(), wake_fn) {
            Ok(dpi) => Some(dpi),
            Err(error) => {
                tracing::warn!(%error, "无法接管 WebView2 DPI 缩放，使用自动检测");
                None
            }
        };

        Ok(Self {
            #[cfg(windows)]
            windows_dpi,
            webview,
            _web_context: web_context,
            ipc_queue,
            last_pushed_json: String::new(),
            last_bounds: Cell::new(None),
        })
    }

    pub(super) fn evaluate_script(&self, script: &str) {
        let _ = self.webview.evaluate_script(script);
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

    /// 独立脚本通道推送桌面缩略图预览（不参与状态快照去重，避免大幅 Base64 图片反复序列化比较）
    pub fn push_desktop_previews(&self, updates: &[crate::engine::DesktopPreviewUpdate]) {
        for update in updates {
            let Ok(raw_json) = serde_json::to_string(update) else {
                continue;
            };
            let safe_json = escape_json_for_script(&raw_json);
            let script = format!(
                "if(window.__LUCIDESK_PREVIEW__)window.__LUCIDESK_PREVIEW__({safe_json});"
            );
            let _ = self.webview.evaluate_script(&script);
        }
    }

    /// 同步宿主窗口客户区物理尺寸到 WebView（跨 DPI 缩放与 Linux X11 尺寸变更时保持严丝合缝；内置尺寸/DPI 去重）
    pub fn sync_bounds(&self, window: &Window) {
        let sz = window.inner_size();
        if sz.width == 0 || sz.height == 0 {
            return;
        }
        let key = (sz.width, sz.height, window.scale_factor().to_bits());
        if self.last_bounds.get() == Some(key) {
            return;
        }
        if self
            .webview
            .set_bounds(wry::Rect {
                position: wry::dpi::PhysicalPosition::new(0, 0).into(),
                size: wry::dpi::PhysicalSize::new(sz.width, sz.height).into(),
            })
            .is_ok()
        {
            self.last_bounds.set(Some(key));
        }
    }

    pub fn sync_window_metrics(&self, window: &Window) {
        self.sync_bounds(window);
        self.sync_scale_hint(window.scale_factor());
    }

    /// 按指定显示器缩放因子幂等更新 WebView2 `RasterizationScale`（跨屏拖拽瞬间即时生效）
    pub fn sync_scale_hint(&self, monitor_scale: f64) {
        #[cfg(not(windows))]
        let _ = monitor_scale;
        #[cfg(windows)]
        if let Some(dpi) = &self.windows_dpi {
            if let Err(error) = dpi.sync_scale(monitor_scale) {
                tracing::warn!(%error, "同步 WebView2 DPI 缩放失败");
            }
        }
    }

    /// 同步 WebView 可见性（隐藏到系统托盘时挂起合成器，降低后台内存与功耗）
    pub fn set_visible(&self, visible: bool) {
        let _ = self.webview.set_visible(visible);
    }

    /// 将输入焦点交还给 WebView（macOS 子视图模式下确保 `WKWebView` 成为 `firstResponder`）
    pub fn focus(&self) {
        let _ = self.webview.focus();
    }

    /// 同步 WebView 原生底色（切换深浅主题时防止边缘缩放露出异色底）
    pub fn set_background_light(&self, light: bool) {
        let _ = self.webview.set_background_color(canvas_rgba(light));
    }
}

#[cfg(windows)]
mod windows_dpi {
    use super::{GuiWake, Result};
    use std::cell::Cell;
    use std::sync::Arc;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2Controller3, ICoreWebView2Settings3, COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS,
    };
    use windows::{
        core::IInspectable, Foundation::TypedEventHandler, UI::ViewManagement::UISettings,
    };
    use windows_core::Interface;
    use wry::WebViewExtWindows;

    /// 关闭 Edge WebView2 浏览器专属快捷键（F1 帮助 / F3 查找 / F5 刷新 / Ctrl+P 打印等），
    /// 保留标准文本编辑快捷键与前端 DOM 快捷键（Ctrl+K / Esc），防止拦截外部工具热键或触发意外浏览器行为。
    pub(super) fn disable_browser_accelerator_keys(webview: &wry::WebView) -> Result<()> {
        let core_webview = unsafe { webview.controller().CoreWebView2()? };
        let settings = unsafe { core_webview.Settings()? };
        let settings3: ICoreWebView2Settings3 = settings.cast()?;
        unsafe {
            settings3.SetAreBrowserAcceleratorKeysEnabled(false)?;
        }
        Ok(())
    }

    pub(super) struct WebViewDpi {
        controller: ICoreWebView2Controller3,
        settings: Option<(UISettings, i64)>,
        last_rasterization_scale: Cell<f64>,
    }

    impl WebViewDpi {
        pub(super) fn new(
            webview: &wry::WebView,
            monitor_scale: f64,
            wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
        ) -> Result<Self> {
            let controller: ICoreWebView2Controller3 = webview.controller().cast()?;
            // UISettings 用于叠加系统无障碍「文本大小」倍率；若精简系统不支持 WinRT UISettings，仍保留多屏 DPI 接管能力
            let settings = UISettings::new().ok().and_then(|s| {
                let on_changed =
                    TypedEventHandler::<UISettings, IInspectable>::new(move |_, _| {
                        wake(GuiWake::SyncHubDpi);
                        Ok(())
                    });
                s.TextScaleFactorChanged(&on_changed)
                    .ok()
                    .map(|tok| (s, tok))
            });
            let dpi = Self {
                controller,
                settings,
                last_rasterization_scale: Cell::new(0.0),
            };
            unsafe {
                dpi.controller
                    .SetBoundsMode(COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS)?;
                dpi.controller.SetShouldDetectMonitorScaleChanges(false)?;
            }
            if let Err(error) = dpi.sync_scale(monitor_scale) {
                let _ = unsafe { dpi.controller.SetShouldDetectMonitorScaleChanges(true) };
                return Err(error);
            }
            Ok(dpi)
        }

        pub(super) fn sync_scale(&self, monitor_scale: f64) -> Result<()> {
            if !monitor_scale.is_finite() || monitor_scale <= 0.0 {
                return Ok(());
            }
            let text_scale = self
                .settings
                .as_ref()
                .and_then(|(s, _)| s.TextScaleFactor().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(1.0)
                .clamp(0.5, 4.0);
            let rasterization_scale = (monitor_scale * text_scale).clamp(0.25, 8.0);
            if (rasterization_scale - self.last_rasterization_scale.get()).abs() < 1e-4 {
                return Ok(());
            }
            unsafe { self.controller.SetRasterizationScale(rasterization_scale)? };
            self.last_rasterization_scale.set(rasterization_scale);
            tracing::debug!(
                monitor_scale,
                text_scale,
                rasterization_scale,
                "已同步 WebView2 DPI 缩放"
            );
            Ok(())
        }
    }

    impl Drop for WebViewDpi {
        fn drop(&mut self) {
            if let Some((settings, token)) = &self.settings {
                let _ = settings.RemoveTextScaleFactorChanged(*token);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_webview_support {
    use std::ffi::{c_char, c_void};
    use std::sync::Once;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *const c_void;
        fn sel_registerName(name: *const c_char) -> *const c_void;
        fn objc_msgSend();
    }

    unsafe fn msg0_id(obj: *const c_void, sel_name: &[u8]) -> *const c_void {
        if obj.is_null() {
            return std::ptr::null();
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel)
    }

    unsafe fn msg0_bool(obj: *const c_void, sel_name: &[u8]) -> bool {
        if obj.is_null() {
            return false;
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void) -> i8 =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel) != 0
    }

    unsafe fn msg0_void(obj: *const c_void, sel_name: &[u8]) {
        if obj.is_null() {
            return;
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel);
    }

    unsafe fn msg1_void_id(obj: *const c_void, sel_name: &[u8], a0: *const c_void) {
        if obj.is_null() || a0.is_null() {
            return;
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void, *const c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel, a0);
    }

    unsafe fn msg1_void_usize(obj: *const c_void, sel_name: &[u8], a0: usize) {
        if obj.is_null() {
            return;
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void, usize) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel, a0);
    }

    unsafe fn msg1_void_isize(obj: *const c_void, sel_name: &[u8], a0: isize) {
        if obj.is_null() {
            return;
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void, isize) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel, a0);
    }

    unsafe fn msg1_void_bool(obj: *const c_void, sel_name: &[u8], a0: i8) {
        if obj.is_null() {
            return;
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void, i8) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel, a0);
    }

    unsafe fn msg1_id_id(obj: *const c_void, sel_name: &[u8], a0: *const c_void) -> *const c_void {
        if obj.is_null() {
            return std::ptr::null();
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void, *const c_void) -> *const c_void =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel, a0)
    }

    unsafe fn responds_to_selector(obj: *const c_void, sel_name: &[u8]) -> bool {
        if obj.is_null() {
            return false;
        }
        let target_sel = sel_registerName(sel_name.as_ptr().cast());
        let check_sel = sel_registerName(b"respondsToSelector:\0".as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void, *const c_void) -> i8 =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, check_sel, target_sel) != 0
    }

    unsafe fn ns_string(utf8_nul: &[u8]) -> *const c_void {
        let cls = objc_getClass(b"NSString\0".as_ptr().cast());
        if cls.is_null() {
            return std::ptr::null();
        }
        let sel = sel_registerName(b"stringWithUTF8String:\0".as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void, *const c_char) -> *const c_void =
            std::mem::transmute(objc_msgSend as *const ());
        f(cls, sel, utf8_nul.as_ptr().cast())
    }

    unsafe fn new_menu_item(
        title_nul: &[u8],
        action_nul: &[u8],
        key_nul: &[u8],
        modifier_mask: Option<usize>,
    ) -> *const c_void {
        let cls = objc_getClass(b"NSMenuItem\0".as_ptr().cast());
        let alloc = msg0_id(cls, b"alloc\0");
        if alloc.is_null() {
            return std::ptr::null();
        }
        let title = ns_string(title_nul);
        let key = ns_string(key_nul);
        let action_sel = sel_registerName(action_nul.as_ptr().cast());
        let init_sel =
            sel_registerName(b"initWithTitle:action:keyEquivalent:\0".as_ptr().cast());
        let init_fn: unsafe extern "C" fn(
            *const c_void,
            *const c_void,
            *const c_void,
            *const c_void,
            *const c_void,
        ) -> *const c_void = std::mem::transmute(objc_msgSend as *const ());
        let item = init_fn(alloc, init_sel, title, action_sel, key);
        if let Some(mask) = modifier_mask {
            msg1_void_usize(item, b"setKeyEquivalentModifierMask:\0", mask);
        }
        item
    }

    /// 为 `winit` 默认菜单栏补齐 macOS 标准 `Edit` 菜单（Undo / Redo / Cut / Copy / Paste / Select All）：
    /// - 当主工作台 `WKWebView` 为 `firstResponder` 时，原生支持输入框 `Cmd+C/V/X/A/Z`；
    /// - 当远控窗口 `WinitView` 为 `firstResponder` 时，因 `WinitView` 不实现 `copy:/paste:` 等 selector，
    ///   AppKit 自动禁用菜单项并将 `Cmd+C/V` 原样透传给远端桌面会话。
    pub fn ensure_edit_menu() {
        static INIT: Once = Once::new();
        INIT.call_once(|| unsafe {
            let app_cls = objc_getClass(b"NSApplication\0".as_ptr().cast());
            let app = msg0_id(app_cls, b"sharedApplication\0");
            let main_menu = msg0_id(app, b"mainMenu\0");
            if main_menu.is_null() {
                return;
            }

            let menu_item_cls = objc_getClass(b"NSMenuItem\0".as_ptr().cast());
            let menu_cls = objc_getClass(b"NSMenu\0".as_ptr().cast());
            if menu_item_cls.is_null() || menu_cls.is_null() {
                return;
            }

            let edit_bar_item = msg0_id(msg0_id(menu_item_cls, b"alloc\0"), b"init\0");
            let edit_menu_alloc = msg0_id(menu_cls, b"alloc\0");
            let init_title_sel = sel_registerName(b"initWithTitle:\0".as_ptr().cast());
            let init_title_fn: unsafe extern "C" fn(
                *const c_void,
                *const c_void,
                *const c_void,
            ) -> *const c_void = std::mem::transmute(objc_msgSend as *const ());
            let edit_menu = init_title_fn(edit_menu_alloc, init_title_sel, ns_string(b"Edit\0"));
            if edit_bar_item.is_null() || edit_menu.is_null() {
                return;
            }

            // NSEventModifierFlagCommand = 1 << 20, NSEventModifierFlagShift = 1 << 17
            const CMD_SHIFT: usize = (1usize << 20) | (1usize << 17);

            let items = [
                new_menu_item(b"Undo\0", b"undo:\0", b"z\0", None),
                new_menu_item(b"Redo\0", b"redo:\0", b"z\0", Some(CMD_SHIFT)),
            ];
            for item in items {
                msg1_void_id(edit_menu, b"addItem:\0", item);
                msg0_void(item, b"release\0");
            }

            let sep = msg0_id(menu_item_cls, b"separatorItem\0");
            msg1_void_id(edit_menu, b"addItem:\0", sep);

            let clip_items = [
                new_menu_item(b"Cut\0", b"cut:\0", b"x\0", None),
                new_menu_item(b"Copy\0", b"copy:\0", b"c\0", None),
                new_menu_item(b"Paste\0", b"paste:\0", b"v\0", None),
                new_menu_item(b"Select All\0", b"selectAll:\0", b"a\0", None),
            ];
            for item in clip_items {
                msg1_void_id(edit_menu, b"addItem:\0", item);
                msg0_void(item, b"release\0");
            }

            msg1_void_id(edit_bar_item, b"setSubmenu:\0", edit_menu);
            msg1_void_id(main_menu, b"addItem:\0", edit_bar_item);
            msg0_void(edit_menu, b"release\0");
            msg0_void(edit_bar_item, b"release\0");
        });
    }

    /// 为挂载在 `WinitView` 下的 `WryWebView` 开启宽高自适应掩码，保证 ProMotion 120Hz 实时拖拽缩放零延迟贴合
    pub fn enable_child_autoresize(window: &Window) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return;
        };
        unsafe {
            let ns_view = appkit.ns_view.as_ptr() as *const c_void;
            let subviews = msg0_id(ns_view, b"subviews\0");
            let webview = msg0_id(subviews, b"lastObject\0");
            // NSViewWidthSizable (2) | NSViewHeightSizable (16) = 18
            msg1_void_usize(webview, b"setAutoresizingMask:\0", 18);
        }
    }

    /// 挂载空 `NSToolbar` 并设置 Apple HIG 标准的 `NSWindowToolbarStyleUnified` (Hub) /
    /// `NSWindowToolbarStyleUnifiedCompact` (远控会话窗) 与 `NSTitlebarSeparatorStyleNone`：
    /// - 避免 `fullsize_content_view` 无 toolbar 时红绿灯停留在 `(9, 9)` 直接压在圆角侧栏边框上；
    /// - 主工作台红绿灯原生内嵌至 `(19, 19)`（与 `.sb` 圆角同心且与 52px 顶栏垂直居中对齐）；
    /// - 远控会话窗红绿灯原生居中于 40px 标题栏 `(12, 13)`，且完全不遮挡子视图点击事件。
    pub fn configure_unified_titlebar(window: &Window, compact: bool) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return;
        };
        unsafe {
            let ns_view = appkit.ns_view.as_ptr() as *const c_void;
            let ns_window = msg0_id(ns_view, b"window\0");
            if ns_window.is_null() {
                return;
            }
            let tb_cls = objc_getClass(b"NSToolbar\0".as_ptr().cast());
            let tb_alloc = msg0_id(tb_cls, b"alloc\0");
            let ident = ns_string(if compact {
                b"LucideskSessionToolbar\0"
            } else {
                b"LucideskHubToolbar\0"
            });
            let toolbar = msg1_id_id(tb_alloc, b"initWithIdentifier:\0", ident);
            if toolbar.is_null() {
                return;
            }
            msg1_void_bool(toolbar, b"setAllowsUserCustomization:\0", 0);
            msg1_void_bool(toolbar, b"setAutosavesConfiguration:\0", 0);
            if responds_to_selector(toolbar, b"setShowsBaselineSeparator:\0") {
                msg1_void_bool(toolbar, b"setShowsBaselineSeparator:\0", 0);
            }
            msg1_void_id(ns_window, b"setToolbar:\0", toolbar);
            if responds_to_selector(ns_window, b"setToolbarStyle:\0") {
                // NSWindowToolbarStyleUnified = 3, NSWindowToolbarStyleUnifiedCompact = 4
                let style: isize = if compact { 4 } else { 3 };
                msg1_void_isize(ns_window, b"setToolbarStyle:\0", style);
            }
            if responds_to_selector(ns_window, b"setTitlebarSeparatorStyle:\0") {
                // NSTitlebarSeparatorStyleNone = 1
                msg1_void_isize(ns_window, b"setTitlebarSeparatorStyle:\0", 1);
            }
            msg0_void(toolbar, b"release\0");
        }
    }

    /// 切换 macOS 窗口 `NSToolbar` 可见性（进入原生全屏时隐藏 toolbar，杜绝顶部白条遮挡画面）
    pub fn set_toolbar_visible(window: &Window, visible: bool) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return;
        };
        unsafe {
            let ns_view = appkit.ns_view.as_ptr() as *const c_void;
            let ns_window = msg0_id(ns_view, b"window\0");
            if ns_window.is_null() {
                return;
            }
            let toolbar = msg0_id(ns_window, b"toolbar\0");
            if !toolbar.is_null() && msg0_bool(toolbar, b"isVisible\0") != visible {
                msg1_void_bool(toolbar, b"setVisible:\0", i8::from(visible));
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn configure_macos_unified_titlebar(window: &Window, compact: bool) {
    macos_webview_support::configure_unified_titlebar(window, compact);
}

#[cfg(not(target_os = "macos"))]
pub(super) fn configure_macos_unified_titlebar(_window: &Window, _compact: bool) {}

#[cfg(target_os = "macos")]
pub(super) fn set_macos_toolbar_visible(window: &Window, visible: bool) {
    macos_webview_support::set_toolbar_visible(window, visible);
}

#[cfg(not(target_os = "macos"))]
pub(super) fn set_macos_toolbar_visible(_window: &Window, _visible: bool) {}
