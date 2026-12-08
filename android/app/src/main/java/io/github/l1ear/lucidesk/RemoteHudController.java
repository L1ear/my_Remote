package io.github.l1ear.lucidesk;

import android.content.Context;
import android.graphics.Color;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.text.InputFilter;
import android.text.InputType;
import android.text.TextUtils;
import android.util.DisplayMetrics;
import android.view.Gravity;
import android.view.View;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.GridLayout;
import android.widget.HorizontalScrollView;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

/**
 * Landscape Remote Session HUD Controller implementing Screens 5, 6, and 7 of
 * design/apple_ui_preview.html (Fusion Style: Apple Glass x M3):
 * - Top floating multi-screen status island
 * - Right vertical floating glass control rail with 3-second auto-fade
 * - Bottom single-line gesture hint pills
 * - Bottom-right Network OSD (single pill / dual card)
 * - Right floating Control Center drawer (Control & Privacy / Display / Network)
 * - Right floating Shortcuts & Text drawer (15 keys + text send)
 * - In-session quick File Transfer drawer
 */
final class RemoteHudController {
    interface Callbacks {
        void onDisconnect();
        void onLockAndDisconnect();
        void onToggleViewOnly(boolean viewOnly);
        void onSwitchMonitor(int displayId);
        void onSetColorMode(int colorMode);
        void onSetStreamQuality(int bitrateMbps, int maxFps);
        void onSetPrivacy(Boolean curtain, Boolean autoLock);
        void onSendCad();
        void onReleaseAllKeys();
        void onSetDisplayConfig(int width, int height, int scalePercent, Boolean restoreOnDisconnect);
        void onVirtualDisplay(int action, int width, int height);
        void onCycleScaleMode();
        void onSetScaleMode(int scaleMode);
        void onSetOsdEnabled(boolean enabled);
        void onSetOsdStyle(int style);
        void onSendShortcut(String key, int modifiers);
        void onSendText(String text);
        void onPushClipboard();
        void onOpenFileDrawer();
        void onFileNavigate(String path);
        void onFileDownload(String remoteDir, String name);
        void onFilePickUpload(String remoteDir);
    }

    private final Context ctx;
    private final AppPrefs prefs;
    private final Callbacks cb;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private UiTokens tk;

    private FrameLayout hostContainer;
    private LinearLayout island;
    private View islandDot;
    private TextView islandName;
    private TextView islandRtt;
    private LinearLayout islandScreens;

    private LinearLayout rail;
    private View railBtnCc;
    private View railBtnKeys;
    private View railBtnFiles;
    private LinearLayout gestureRow;
    private OsdOverlayView osdView;
    private TextView hudToast;

    // Control Center Drawer (Screen 6)
    private LinearLayout ccDrawer;
    private TextView ccTabCtrl;
    private TextView ccTabDisp;
    private TextView ccTabNet;
    private ScrollView ccPageCtrl;
    private ScrollView ccPageDisp;
    private ScrollView ccPageNet;
    private int activeCcTab = 0;

    // Control & Privacy widgets
    private LinearLayout tileControl;
    private TextView tileControlSub;
    private LinearLayout tilePrivacy;
    private TextView tilePrivacySub;
    private TextView[] qualityBtns = new TextView[3];
    private TextView[] bitrateBtns = new TextView[4];
    private TextView[] fpsBtns = new TextView[3];
    private UiTokens.PillSwitch swAutoLock;

    // Display widgets
    private LinearLayout rtilePhys;
    private LinearLayout rtileVdExcl;
    private LinearLayout rtileVdExt;
    private TextView btnInstallVdd;
    private LinearLayout resChipsRow;
    private TextView[] localScaleBtns = new TextView[3];
    private UiTokens.PillSwitch swRestoreDisplay;

    // Network widgets
    private TextView statRtt;
    private TextView statLoss;
    private TextView statFps;
    private TextView statDecode;
    private TextView chartLinkLabel;
    private OsdOverlayView.SparklineView sparkline;
    private UiTokens.PillSwitch swOsdEnabled;
    private TextView osdStylePillBtn;
    private TextView osdStyleCardBtn;

    // Shortcuts & Text Drawer (Screen 7)
    private LinearLayout keysDrawer;
    private EditText textSendInput;

    // In-session File Transfer Drawer
    private LinearLayout filesDrawer;
    private TextView filesPathLabel;
    private LinearLayout filesListBox;
    private TextView filesProgressLabel;
    private String currentRemoteDir = "";
    private String currentRemoteParent = "";

    // Live session state
    private boolean viewOnly = false;
    private int activeDisplayId = 1;
    private int colorMode;
    private int bitrateMbps;
    private int maxFps;
    private int scaleMode;
    private boolean privacySupported = false;
    private boolean privacyEnabled = false;
    private boolean autoLockEnabled = false;
    private boolean restoreOnDisconnect = true;
    private boolean vddSupported = false;
    private boolean vddReady = false;
    private boolean vddCanInstall = false;
    private String vddMode = "Off";
    private int remoteWidth = 1920;
    private int remoteHeight = 1080;
    private boolean fileTransferAvailable = false;

    private final Runnable fadeRailTask = () -> {
        if (rail != null && !anyDrawerOpen()) {
            rail.animate().alpha(0.22f).setDuration(350).start();
        }
    };
    private final Runnable hideGestureTask = () -> {
        if (gestureRow != null) {
            gestureRow.animate().alpha(0f).setDuration(400)
                .withEndAction(() -> gestureRow.setVisibility(View.GONE)).start();
        }
    };
    private final Runnable hideToastTask = () -> {
        if (hudToast != null) {
            hudToast.animate().alpha(0f).setDuration(250)
                .withEndAction(() -> hudToast.setVisibility(View.GONE)).start();
        }
    };

    RemoteHudController(Context ctx, AppPrefs prefs, UiTokens tk, Callbacks cb) {
        this.ctx = ctx;
        this.prefs = prefs;
        this.tk = tk;
        this.cb = cb;
        this.colorMode = prefs.colorMode();
        this.bitrateMbps = prefs.bitrateMbps();
        this.maxFps = prefs.maxFps();
        this.scaleMode = prefs.scaleMode();
    }

    void updateTokens(UiTokens next) {
        this.tk = next;
    }

    void attachTo(FrameLayout stage) {
        this.hostContainer = stage;
        buildTopIsland();
        buildRightRail();
        buildGestureHintRow();
        buildOsd();
        buildHudToast();
        buildControlCenterDrawer();
        buildShortcutsDrawer();
        buildFilesDrawer();
        stage.setOnApplyWindowInsetsListener((view, insets) -> {
            int cutRight = 0;
            int cutTop = 0;
            if (Build.VERSION.SDK_INT >= 28 && insets.getDisplayCutout() != null) {
                cutRight = insets.getDisplayCutout().getSafeInsetRight();
                cutTop = insets.getDisplayCutout().getSafeInsetTop();
            }
            applyCutoutMargins(cutTop, cutRight);
            return insets;
        });
        syncUiState();
    }

    private void applyCutoutMargins(int cutTop, int cutRight) {
        if (island != null) {
            FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) island.getLayoutParams();
            lp.topMargin = dp(10) + cutTop;
            island.setLayoutParams(lp);
        }
        if (rail != null) {
            FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) rail.getLayoutParams();
            lp.rightMargin = dp(14) + cutRight;
            rail.setLayoutParams(lp);
        }
        if (osdView != null) {
            FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) osdView.getLayoutParams();
            lp.rightMargin = dp(72) + cutRight;
            osdView.setLayoutParams(lp);
        }
        for (View drawer : new View[] {ccDrawer, keysDrawer, filesDrawer}) {
            if (drawer != null) {
                FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) drawer.getLayoutParams();
                lp.rightMargin = dp(68) + cutRight;
                drawer.setLayoutParams(lp);
            }
        }
    }

    void resetForSession(String hostName, boolean viewOnlyInitial) {
        this.viewOnly = viewOnlyInitial;
        this.activeDisplayId = 1;
        this.colorMode = prefs.colorMode();
        this.bitrateMbps = prefs.bitrateMbps();
        this.maxFps = prefs.maxFps();
        this.scaleMode = prefs.scaleMode();
        this.privacySupported = false;
        this.privacyEnabled = false;
        this.autoLockEnabled = false;
        this.vddSupported = false;
        this.vddReady = false;
        this.vddCanInstall = false;
        this.vddMode = "Off";
        this.fileTransferAvailable = false;
        this.currentRemoteDir = "";
        this.currentRemoteParent = "";

        closeAllDrawers();
        islandName.setText(hostName == null || hostName.isEmpty() ? "远端电脑" : hostName);
        islandRtt.setText("-- ms");
        islandDot.setBackground(tk.pill(ctx, 0xFF30D158, 0));
        sparkline.reset();
        osdView.setOsdStyle(prefs.osdStyle());
        osdView.setVisibility(prefs.osdEnabled() ? View.VISIBLE : View.GONE);
        rebuildMonitorChips(List.of(new int[] {1, 0, 0}));
        syncUiState();

        gestureRow.setVisibility(View.VISIBLE);
        gestureRow.setAlpha(1f);
        handler.removeCallbacks(hideGestureTask);
        handler.postDelayed(hideGestureTask, 6500);
        wakeRail();
    }

    void onSessionEnded() {
        handler.removeCallbacks(fadeRailTask);
        handler.removeCallbacks(hideGestureTask);
        handler.removeCallbacks(hideToastTask);
        closeAllDrawers();
    }

    void wakeRail() {
        if (rail == null) return;
        rail.animate().cancel();
        rail.setAlpha(1f);
        handler.removeCallbacks(fadeRailTask);
        if (!anyDrawerOpen()) {
            handler.postDelayed(fadeRailTask, 3000);
        }
    }

    void showToast(String message) {
        if (hudToast == null || message == null || message.isEmpty()) return;
        hudToast.setText(message);
        hudToast.setVisibility(View.VISIBLE);
        hudToast.setAlpha(1f);
        handler.removeCallbacks(hideToastTask);
        handler.postDelayed(hideToastTask, 2200);
    }

    void onScaleModeChanged(int nextMode) {
        this.scaleMode = nextMode;
        String label = switch (nextMode) {
            case AppPrefs.SCALE_FILL -> "铺满屏幕";
            case AppPrefs.SCALE_ONE_TO_ONE -> "1:1 原画";
            default -> "完整画面";
        };
        showToast("画面适配：" + label);
        syncUiState();
    }

    void applyControlEvent(String kind, String json, double decodeMs) {
        try {
            switch (kind) {
                case "monitors" -> {
                    JSONArray arr = new JSONArray(json);
                    List<int[]> list = new ArrayList<>();
                    for (int i = 0; i < arr.length(); i++) {
                        JSONObject o = arr.getJSONObject(i);
                        list.add(new int[] {o.optInt("id", 1), o.optInt("width", 0), o.optInt("height", 0)});
                    }
                    rebuildMonitorChips(list);
                }
                case "display_state" -> {
                    JSONObject o = new JSONObject(json);
                    remoteWidth = o.optInt("current_width", remoteWidth);
                    remoteHeight = o.optInt("current_height", remoteHeight);
                    restoreOnDisconnect = o.optBoolean("restore_on_disconnect", true);
                    rebuildResolutionChips(o.optJSONArray("available_modes"));
                    syncUiState();
                }
                case "virtual_display_state" -> {
                    JSONObject o = new JSONObject(json);
                    vddSupported = o.optBoolean("supported", false);
                    vddReady = o.optBoolean("driver_ready", false);
                    vddCanInstall = o.optBoolean("can_install_driver", false);
                    vddMode = o.optString("mode", "Off");
                    String notice = o.isNull("last_notice") ? "" : o.optString("last_notice", "");
                    if (!notice.isEmpty()) showToast(notice);
                    syncUiState();
                }
                case "privacy_state" -> {
                    JSONObject o = new JSONObject(json);
                    privacySupported = o.optBoolean("supports_privacy_curtain", false);
                    privacyEnabled = o.optBoolean("privacy_curtain_enabled", false);
                    autoLockEnabled = o.optBoolean("auto_lock_on_disconnect", false);
                    syncUiState();
                }
                case "file_transfer_available" -> {
                    fileTransferAvailable = true;
                    syncUiState();
                }
                case "telemetry" -> {
                    JSONObject o = new JSONObject(json);
                    String linkKind = o.optString("link_kind", "p2p");
                    String linkLabel = o.optString("link_label", "直连");
                    double rtt = o.optDouble("rtt_ms", 0.0);
                    double loss = o.optDouble("loss_pct", 0.0);
                    int fps = o.optInt("fps", 0);
                    double mbps = o.optDouble("mbps", 0.0);

                    int rttColor = rtt >= 100 ? 0xFFFF453A : (rtt >= 40 ? 0xFFFF9F0A : 0xFF30D158);
                    islandRtt.setText(String.format(Locale.US, "%.0f ms", rtt));
                    islandRtt.setTextColor(rttColor);
                    islandDot.setBackground(tk.pill(ctx, rttColor, 0));

                    osdView.update(linkKind, linkLabel, rtt, loss, fps, mbps);
                    statRtt.setText(String.format(Locale.US, "%.0f ms", rtt));
                    statRtt.setTextColor(rttColor);
                    statLoss.setText(String.format(Locale.US, "%.1f%%", loss));
                    statFps.setText(String.valueOf(fps));
                    statDecode.setText(decodeMs > 0.05
                        ? String.format(Locale.US, "%.1f ms", decodeMs)
                        : "4:4:4");
                    chartLinkLabel.setText(("p2p".equals(linkKind) ? "P2P 直连" : linkLabel)
                        + " · " + String.format(Locale.US, "%.1f Mbps", mbps));
                    sparkline.push(rtt);
                }
                case "notice" -> {
                    JSONObject o = new JSONObject(json);
                    showToast(o.optString("message", ""));
                }
                case "file_list" -> renderInSessionFileList(new JSONObject(json));
                case "file_op" -> renderInSessionFileOp(new JSONObject(json));
                default -> {}
            }
        } catch (Exception ignored) {}
    }

    boolean hasOpenDrawer() {
        return anyDrawerOpen();
    }

    void closeDrawers() {
        closeAllDrawers();
    }

    private boolean anyDrawerOpen() {
        return (ccDrawer != null && ccDrawer.getVisibility() == View.VISIBLE)
            || (keysDrawer != null && keysDrawer.getVisibility() == View.VISIBLE)
            || (filesDrawer != null && filesDrawer.getVisibility() == View.VISIBLE);
    }

    private void closeAllDrawers() {
        if (ccDrawer != null) ccDrawer.setVisibility(View.GONE);
        if (keysDrawer != null) {
            keysDrawer.setVisibility(View.GONE);
            if (textSendInput != null) {
                InputMethodManager imm = ctx.getSystemService(InputMethodManager.class);
                if (imm != null) imm.hideSoftInputFromWindow(textSendInput.getWindowToken(), 0);
            }
        }
        if (filesDrawer != null) filesDrawer.setVisibility(View.GONE);
        updateRailHighlights();
        wakeRail();
    }

    private void openDrawer(View target) {
        boolean already = target.getVisibility() == View.VISIBLE;
        closeAllDrawers();
        if (!already) {
            target.setVisibility(View.VISIBLE);
            handler.removeCallbacks(fadeRailTask);
            rail.setAlpha(1f);
            updateRailHighlights();
        }
    }

    private void updateRailHighlights() {
        if (railBtnCc == null) return;
        railBtnCc.setBackground(ccDrawer.getVisibility() == View.VISIBLE
            ? tk.pill(ctx, 0x38FFFFFF, 0) : null);
        railBtnKeys.setBackground(keysDrawer.getVisibility() == View.VISIBLE
            ? tk.pill(ctx, 0x38FFFFFF, 0) : null);
        railBtnFiles.setBackground(filesDrawer.getVisibility() == View.VISIBLE
            ? tk.pill(ctx, 0x38FFFFFF, 0) : null);
    }

    private void buildTopIsland() {
        island = new LinearLayout(ctx);
        island.setOrientation(LinearLayout.HORIZONTAL);
        island.setGravity(Gravity.CENTER_VERTICAL);
        island.setPadding(dp(12), dp(4), dp(8), dp(4));
        island.setBackground(tk.pill(ctx, 0xA8181A20, 0x29FFFFFF));

        islandDot = tk.statusDot(ctx, 0xFF30D158, 7);
        island.addView(islandDot);

        islandName = tk.labelView(ctx, "远端电脑", 12, Color.WHITE, true);
        islandName.setPadding(dp(7), 0, dp(7), 0);
        islandName.setMaxLines(1);
        islandName.setEllipsize(TextUtils.TruncateAt.END);
        islandName.setMaxWidth(dp(150));
        island.addView(islandName);

        islandRtt = tk.labelView(ctx, "-- ms", 11.5f, 0xFF30D158, true);
        island.addView(islandRtt);

        View sep = new View(ctx);
        sep.setBackgroundColor(0x38FFFFFF);
        LinearLayout.LayoutParams sepLp = new LinearLayout.LayoutParams(dp(1), dp(14));
        sepLp.setMargins(dp(8), 0, dp(6), 0);
        island.addView(sep, sepLp);

        islandScreens = new LinearLayout(ctx);
        islandScreens.setOrientation(LinearLayout.HORIZONTAL);
        islandScreens.setGravity(Gravity.CENTER_VERTICAL);
        island.addView(islandScreens);

        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, dp(32), Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        lp.topMargin = dp(10);
        hostContainer.addView(island, lp);
    }

    private void rebuildMonitorChips(List<int[]> monitors) {
        if (islandScreens == null) return;
        islandScreens.removeAllViews();
        for (int[] mon : monitors) {
            int id = mon[0];
            TextView btn = tk.labelView(ctx, "屏 " + id, 11, id == activeDisplayId ? Color.WHITE : 0xB8FFFFFF, true);
            btn.setPadding(dp(8), dp(3), dp(8), dp(3));
            if (id == activeDisplayId) {
                btn.setBackground(tk.pill(ctx, 0x36FFFFFF, 0));
            }
            btn.setOnClickListener(v -> {
                if (activeDisplayId != id) {
                    activeDisplayId = id;
                    cb.onSwitchMonitor(id);
                    rebuildMonitorChips(monitors);
                    showToast("已切换至 屏幕 " + id);
                }
            });
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-2, -2);
            lp.setMarginEnd(dp(2));
            islandScreens.addView(btn, lp);
        }
        // '+' quick add virtual secondary screen button
        TextView addBtn = tk.labelView(ctx, "+", 12, 0xCCFFFFFF, true);
        addBtn.setPadding(dp(7), dp(2), dp(7), dp(2));
        addBtn.setOnClickListener(v -> {
            if (vddSupported && vddReady) {
                int[] dim = phoneLandscapeResolution();
                cb.onVirtualDisplay(NativeSession.VD_ADD_EXTENDED, dim[0], dim[1]);
                showToast("正在添加虚拟扩展副屏…");
            } else {
                selectCcTab(1);
                openDrawer(ccDrawer);
            }
        });
        islandScreens.addView(addBtn);
    }

    private void buildRightRail() {
        rail = new LinearLayout(ctx);
        rail.setOrientation(LinearLayout.VERTICAL);
        rail.setGravity(Gravity.CENTER_HORIZONTAL);
        rail.setPadding(dp(6), dp(6), dp(6), dp(6));
        rail.setBackground(tk.rounded(ctx, 0xA8181A20, 28f, 0x29FFFFFF, 0.75f));

        railBtnCc = addRailButton("sliders", "控制中心", false, () -> {
            wakeRail();
            openDrawer(ccDrawer);
        });
        railBtnKeys = addRailButton("command", "快捷键与输入", false, () -> {
            wakeRail();
            openDrawer(keysDrawer);
        });
        railBtnFiles = addRailButton("folder", "双向文件传输", false, () -> {
            wakeRail();
            if (!fileTransferAvailable) {
                showToast("电脑未开启文件传输（或当前为临时协助模式）");
                return;
            }
            openDrawer(filesDrawer);
            if (filesDrawer.getVisibility() == View.VISIBLE) {
                cb.onOpenFileDrawer();
            }
        });
        addRailButton("fit", "画面适配", false, () -> {
            wakeRail();
            cb.onCycleScaleMode();
        });
        addRailButton("x", "断开连接", true, cb::onDisconnect);

        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.END | Gravity.CENTER_VERTICAL);
        lp.rightMargin = dp(14);
        hostContainer.addView(rail, lp);
    }

    private View addRailButton(String icon, String desc, boolean danger, Runnable action) {
        FrameLayout btn = new FrameLayout(ctx);
        btn.setContentDescription(desc);
        int px = dp(42);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(px, px);
        lp.topMargin = dp(2);
        lp.bottomMargin = dp(2);
        if (danger) {
            btn.setBackground(tk.pill(ctx, 0xFFFF453A, 0));
        }
        ImageView iv = UiTokens.iconView(ctx, icon, 19, Color.WHITE);
        btn.addView(iv, new FrameLayout.LayoutParams(dp(19), dp(19), Gravity.CENTER));
        btn.setOnClickListener(v -> action.run());
        rail.addView(btn, lp);
        return btn;
    }

    private void buildGestureHintRow() {
        gestureRow = new LinearLayout(ctx);
        gestureRow.setOrientation(LinearLayout.HORIZONTAL);
        gestureRow.setGravity(Gravity.CENTER_VERTICAL);
        String[][] hints = {
            {"点按", "左键"},
            {"长按", "右键"},
            {"双指滑", "滚轮"},
            {"捏合", "缩放"},
        };
        for (String[] h : hints) {
            LinearLayout chip = new LinearLayout(ctx);
            chip.setOrientation(LinearLayout.HORIZONTAL);
            chip.setGravity(Gravity.CENTER_VERTICAL);
            chip.setPadding(dp(10), dp(5), dp(10), dp(5));
            chip.setBackground(tk.pill(ctx, 0x99181A20, 0x24FFFFFF));
            chip.addView(tk.labelView(ctx, h[0] + " ", 11, Color.WHITE, true));
            chip.addView(tk.labelView(ctx, h[1], 11, 0xB0FFFFFF, false));
            LinearLayout.LayoutParams clp = new LinearLayout.LayoutParams(-2, -2);
            clp.setMarginEnd(dp(6));
            gestureRow.addView(chip, clp);
        }
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.BOTTOM | Gravity.START);
        lp.leftMargin = dp(18);
        lp.bottomMargin = dp(14);
        hostContainer.addView(gestureRow, lp);
    }

    private void buildOsd() {
        osdView = new OsdOverlayView(ctx);
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.BOTTOM | Gravity.END);
        lp.rightMargin = dp(72);
        lp.bottomMargin = dp(14);
        hostContainer.addView(osdView, lp);
    }

    private void buildHudToast() {
        hudToast = tk.labelView(ctx, "", 12, Color.WHITE, true);
        hudToast.setPadding(dp(14), dp(7), dp(14), dp(7));
        hudToast.setBackground(tk.pill(ctx, 0xCC1C1E26, 0x33FFFFFF));
        hudToast.setVisibility(View.GONE);
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        lp.topMargin = dp(50);
        hostContainer.addView(hudToast, lp);
    }

    // ───────────────────────── Screen 6: Control Center Drawer ─────────────────────────

    private void buildControlCenterDrawer() {
        ccDrawer = new LinearLayout(ctx);
        ccDrawer.setOrientation(LinearLayout.VERTICAL);
        ccDrawer.setPadding(dp(14), dp(12), dp(14), dp(12));
        ccDrawer.setBackground(tk.rounded(ctx, tk.darkHudBg, 24f, tk.darkHudStroke, 0.8f));
        ccDrawer.setVisibility(View.GONE);
        ccDrawer.setClickable(true);

        // Header: 3-way segmented + close button
        LinearLayout header = new LinearLayout(ctx);
        header.setOrientation(LinearLayout.HORIZONTAL);
        header.setGravity(Gravity.CENTER_VERTICAL);

        LinearLayout seg = new LinearLayout(ctx);
        seg.setOrientation(LinearLayout.HORIZONTAL);
        seg.setPadding(dp(3), dp(3), dp(3), dp(3));
        seg.setBackground(tk.rounded(ctx, 0x4D000000, 12f, 0, 0));

        ccTabCtrl = darkSegBtn("控制与隐私", () -> selectCcTab(0));
        ccTabDisp = darkSegBtn("显示", () -> selectCcTab(1));
        ccTabNet = darkSegBtn("网络", () -> selectCcTab(2));
        seg.addView(ccTabCtrl, new LinearLayout.LayoutParams(0, dp(28), 1.3f));
        seg.addView(ccTabDisp, new LinearLayout.LayoutParams(0, dp(28), 0.9f));
        seg.addView(ccTabNet, new LinearLayout.LayoutParams(0, dp(28), 0.9f));
        header.addView(seg, new LinearLayout.LayoutParams(0, -2, 1f));

        View closeBtn = darkCircleIcon("x", this::closeAllDrawers);
        LinearLayout.LayoutParams closeLp = new LinearLayout.LayoutParams(dp(30), dp(30));
        closeLp.setMarginStart(dp(8));
        header.addView(closeBtn, closeLp);
        ccDrawer.addView(header);

        ccPageCtrl = buildCcPageControl();
        ccPageDisp = buildCcPageDisplay();
        ccPageNet = buildCcPageNetwork();
        for (ScrollView page : new ScrollView[] {ccPageCtrl, ccPageDisp, ccPageNet}) {
            LinearLayout.LayoutParams pageLp = new LinearLayout.LayoutParams(-1, 0, 1f);
            pageLp.topMargin = dp(10);
            ccDrawer.addView(page, pageLp);
        }

        selectCcTab(0);

        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(dp(352), -1, Gravity.END);
        lp.setMargins(dp(10), dp(10), dp(68), dp(10));
        hostContainer.addView(ccDrawer, lp);
    }

    private void selectCcTab(int idx) {
        activeCcTab = idx;
        ccPageCtrl.setVisibility(idx == 0 ? View.VISIBLE : View.GONE);
        ccPageDisp.setVisibility(idx == 1 ? View.VISIBLE : View.GONE);
        ccPageNet.setVisibility(idx == 2 ? View.VISIBLE : View.GONE);
        styleDarkSeg(ccTabCtrl, idx == 0);
        styleDarkSeg(ccTabDisp, idx == 1);
        styleDarkSeg(ccTabNet, idx == 2);
    }

    private ScrollView buildCcPageControl() {
        ScrollView sv = new ScrollView(ctx);
        LinearLayout col = new LinearLayout(ctx);
        col.setOrientation(LinearLayout.VERTICAL);

        // 2x2 tiles
        LinearLayout row1 = new LinearLayout(ctx);
        row1.setOrientation(LinearLayout.HORIZONTAL);
        tileControlSub = tk.labelView(ctx, "点击切只读", 10, 0x99FFFFFF, false);
        tileControl = makeCcTile("mouse", "键鼠控制", tileControlSub, () -> {
            viewOnly = !viewOnly;
            cb.onToggleViewOnly(viewOnly);
            syncUiState();
            showToast(viewOnly ? "已切换为只读观察模式" : "已恢复键鼠控制");
        });
        tilePrivacySub = tk.labelView(ctx, "物理屏可见", 10, 0x99FFFFFF, false);
        tilePrivacy = makeCcTile("eyeOff", "远端隐私屏保", tilePrivacySub, () -> {
            if (!privacySupported) {
                showToast("当前远端平台或临时协助不支持隐私屏保");
                return;
            }
            boolean next = !privacyEnabled;
            cb.onSetPrivacy(next, null);
        });
        LinearLayout.LayoutParams tLp1 = new LinearLayout.LayoutParams(0, -2, 1f);
        tLp1.setMarginEnd(dp(7));
        row1.addView(tileControl, tLp1);
        row1.addView(tilePrivacy, new LinearLayout.LayoutParams(0, -2, 1f));
        col.addView(row1);

        LinearLayout row2 = new LinearLayout(ctx);
        row2.setOrientation(LinearLayout.HORIZONTAL);
        LinearLayout tileCad = makeCcTile("cad", "Ctrl+Alt+Del",
            tk.labelView(ctx, "安全注意序列", 10, 0x99FFFFFF, false), () -> {
                cb.onSendCad();
                showToast("已发送 Ctrl+Alt+Del");
            });
        LinearLayout tileRelease = makeCcTile("unlock", "释放卡键",
            tk.labelView(ctx, "复位远端修饰键", 10, 0x99FFFFFF, false), () -> {
                cb.onReleaseAllKeys();
                showToast("已复位远端修饰键");
            });
        LinearLayout.LayoutParams r2Lp = new LinearLayout.LayoutParams(-1, -2);
        r2Lp.topMargin = dp(7);
        LinearLayout.LayoutParams tLp2 = new LinearLayout.LayoutParams(0, -2, 1f);
        tLp2.setMarginEnd(dp(7));
        row2.addView(tileCad, tLp2);
        row2.addView(tileRelease, new LinearLayout.LayoutParams(0, -2, 1f));
        col.addView(row2, r2Lp);

        // Quality 3-way segmented
        TextView qLbl = tk.labelView(ctx, "画质模式", 11, 0x8CFFFFFF, true);
        qLbl.setPadding(dp(2), dp(10), 0, dp(5));
        col.addView(qLbl);

        LinearLayout qSeg = new LinearLayout(ctx);
        qSeg.setOrientation(LinearLayout.HORIZONTAL);
        qSeg.setPadding(dp(3), dp(3), dp(3), dp(3));
        qSeg.setBackground(tk.rounded(ctx, 0x4D000000, 12f, 0, 0));
        String[] qLabels = {"极速视频\n4:2:0", "混合锐化\n静止 4:4:4", "纯无损\n4:4:4"};
        for (int i = 0; i < 3; i++) {
            final int mode = i;
            TextView b = tk.labelView(ctx, qLabels[i], 10.5f, 0xCCFFFFFF, true);
            b.setGravity(Gravity.CENTER);
            b.setPadding(dp(4), dp(6), dp(4), dp(6));
            b.setOnClickListener(v -> {
                colorMode = mode;
                prefs.setColorMode(mode);
                cb.onSetColorMode(mode);
                syncUiState();
            });
            qualityBtns[i] = b;
            qSeg.addView(b, new LinearLayout.LayoutParams(0, -2, 1f));
        }
        col.addView(qSeg);

        // Bitrate & FPS chips
        TextView bLbl = tk.labelView(ctx, "码率上限 & 帧率", 11, 0x8CFFFFFF, true);
        bLbl.setPadding(dp(2), dp(10), 0, dp(5));
        col.addView(bLbl);

        LinearLayout brRow = new LinearLayout(ctx);
        brRow.setOrientation(LinearLayout.HORIZONTAL);
        int[] brs = {4, 8, 14, 30};
        for (int i = 0; i < brs.length; i++) {
            final int mbps = brs[i];
            TextView chip = tk.labelView(ctx, mbps + "M", 11, Color.WHITE, true);
            chip.setGravity(Gravity.CENTER);
            chip.setPadding(0, dp(6), 0, dp(6));
            chip.setOnClickListener(v -> {
                bitrateMbps = mbps;
                prefs.setBitrateMbps(mbps);
                cb.onSetStreamQuality(bitrateMbps, maxFps);
                syncUiState();
            });
            bitrateBtns[i] = chip;
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, -2, 1f);
            if (i < brs.length - 1) lp.setMarginEnd(dp(5));
            brRow.addView(chip, lp);
        }
        col.addView(brRow);

        LinearLayout fpsRow = new LinearLayout(ctx);
        fpsRow.setOrientation(LinearLayout.HORIZONTAL);
        int[] fpsVals = {15, 30, 60};
        for (int i = 0; i < fpsVals.length; i++) {
            final int fv = fpsVals[i];
            TextView chip = tk.labelView(ctx, fv + " FPS", 11, Color.WHITE, true);
            chip.setGravity(Gravity.CENTER);
            chip.setPadding(0, dp(6), 0, dp(6));
            chip.setOnClickListener(v -> {
                maxFps = fv;
                prefs.setMaxFps(fv);
                cb.onSetStreamQuality(bitrateMbps, maxFps);
                syncUiState();
            });
            fpsBtns[i] = chip;
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, -2, 1f);
            if (i < fpsVals.length - 1) lp.setMarginEnd(dp(5));
            fpsRow.addView(chip, lp);
        }
        LinearLayout.LayoutParams fpsRowLp = new LinearLayout.LayoutParams(-1, -2);
        fpsRowLp.topMargin = dp(6);
        col.addView(fpsRow, fpsRowLp);

        // Auto-lock on disconnect toggle
        swAutoLock = new UiTokens.PillSwitch(ctx, false, 0xFF30D158, 0x38FFFFFF);
        col.addView(makeDarkSwitchRow("断连自动锁定电脑屏幕", swAutoLock, () -> {
            boolean next = !autoLockEnabled;
            cb.onSetPrivacy(null, next);
        }));

        // Lock & disconnect danger button
        TextView lockBtn = tk.labelView(ctx, "立即锁屏并断开", 12.5f, 0xFFFF6961, true);
        lockBtn.setGravity(Gravity.CENTER);
        lockBtn.setPadding(0, dp(9), 0, dp(9));
        lockBtn.setBackground(tk.rounded(ctx, 0x3DFF453A, 12f, 0x4DFF453A, 0.75f));
        lockBtn.setOnClickListener(v -> cb.onLockAndDisconnect());
        LinearLayout.LayoutParams lockLp = new LinearLayout.LayoutParams(-1, -2);
        lockLp.topMargin = dp(8);
        col.addView(lockBtn, lockLp);

        sv.addView(col);
        return sv;
    }

    private ScrollView buildCcPageDisplay() {
        ScrollView sv = new ScrollView(ctx);
        LinearLayout col = new LinearLayout(ctx);
        col.setOrientation(LinearLayout.VERTICAL);

        // 3 monitor tiles (Physical / Exclusive Virtual / + Extended Virtual)
        LinearLayout monRow = new LinearLayout(ctx);
        monRow.setOrientation(LinearLayout.HORIZONTAL);
        rtilePhys = makeMonitorTile("物理主屏", false, false, () -> {
            cb.onVirtualDisplay(NativeSession.VD_DISABLE_ALL, 0, 0);
            showToast("正在切回物理主屏…");
        });
        rtileVdExcl = makeMonitorTile("独占虚拟屏", true, false, () -> {
            int[] dim = phoneLandscapeResolution();
            cb.onVirtualDisplay(NativeSession.VD_ENABLE_EXCLUSIVE, dim[0], dim[1]);
            showToast("正在切换独占虚拟屏 (" + dim[0] + "×" + dim[1] + ")…");
        });
        rtileVdExt = makeMonitorTile("+ 虚拟副屏", true, true, () -> {
            int[] dim = phoneLandscapeResolution();
            cb.onVirtualDisplay(NativeSession.VD_ADD_EXTENDED, dim[0], dim[1]);
            showToast("正在新增虚拟副屏…");
        });
        LinearLayout.LayoutParams mLp1 = new LinearLayout.LayoutParams(0, -2, 1f);
        mLp1.setMarginEnd(dp(6));
        LinearLayout.LayoutParams mLp2 = new LinearLayout.LayoutParams(0, -2, 1f);
        mLp2.setMarginEnd(dp(6));
        monRow.addView(rtilePhys, mLp1);
        monRow.addView(rtileVdExcl, mLp2);
        monRow.addView(rtileVdExt, new LinearLayout.LayoutParams(0, -2, 1f));
        col.addView(monRow);

        btnInstallVdd = tk.labelView(ctx, "一键安装远端虚拟屏驱动 (Parsec VDD)", 11.5f, 0xFF64D2FF, true);
        btnInstallVdd.setGravity(Gravity.CENTER);
        btnInstallVdd.setPadding(dp(10), dp(7), dp(10), dp(7));
        btnInstallVdd.setBackground(tk.rounded(ctx, 0x260A84FF, 10f, 0x550A84FF, 0.75f));
        btnInstallVdd.setVisibility(View.GONE);
        btnInstallVdd.setOnClickListener(v -> {
            cb.onVirtualDisplay(NativeSession.VD_INSTALL_DRIVER, 0, 0);
            showToast("已请求远端下载并安装虚拟屏驱动…");
        });
        LinearLayout.LayoutParams vddLp = new LinearLayout.LayoutParams(-1, -2);
        vddLp.topMargin = dp(8);
        col.addView(btnInstallVdd, vddLp);

        TextView resLbl = tk.labelView(ctx, "远端分辨率", 11, 0x8CFFFFFF, true);
        resLbl.setPadding(dp(2), dp(10), 0, dp(5));
        col.addView(resLbl);

        HorizontalScrollView resScroll = new HorizontalScrollView(ctx);
        resScroll.setHorizontalScrollBarEnabled(false);
        resChipsRow = new LinearLayout(ctx);
        resChipsRow.setOrientation(LinearLayout.HORIZONTAL);
        resScroll.addView(resChipsRow);
        col.addView(resScroll);
        rebuildResolutionChips(null);

        TextView fitLbl = tk.labelView(ctx, "本地画面适配", 11, 0x8CFFFFFF, true);
        fitLbl.setPadding(dp(2), dp(10), 0, dp(5));
        col.addView(fitLbl);

        LinearLayout fitSeg = new LinearLayout(ctx);
        fitSeg.setOrientation(LinearLayout.HORIZONTAL);
        fitSeg.setPadding(dp(3), dp(3), dp(3), dp(3));
        fitSeg.setBackground(tk.rounded(ctx, 0x4D000000, 12f, 0, 0));
        String[] fitLabels = {"完整画面", "铺满屏幕", "1:1 原画"};
        for (int i = 0; i < 3; i++) {
            final int sm = i;
            TextView b = darkSegBtn(fitLabels[i], () -> {
                scaleMode = sm;
                prefs.setScaleMode(sm);
                cb.onSetScaleMode(sm);
                syncUiState();
            });
            localScaleBtns[i] = b;
            fitSeg.addView(b, new LinearLayout.LayoutParams(0, dp(30), 1f));
        }
        col.addView(fitSeg);

        swRestoreDisplay = new UiTokens.PillSwitch(ctx, true, 0xFF30D158, 0x38FFFFFF);
        col.addView(makeDarkSwitchRow("断开时恢复电脑原分辨率", swRestoreDisplay, () -> {
            restoreOnDisconnect = !restoreOnDisconnect;
            cb.onSetDisplayConfig(0, 0, 0, restoreOnDisconnect);
            syncUiState();
        }));

        sv.addView(col);
        return sv;
    }

    private void rebuildResolutionChips(JSONArray modes) {
        if (resChipsRow == null) return;
        resChipsRow.removeAllViews();
        int[] phoneDim = phoneLandscapeResolution();
        List<int[]> presets = new ArrayList<>();
        presets.add(new int[] {1920, 1080});
        presets.add(new int[] {2560, 1440});
        if (modes != null) {
            for (int i = 0; i < Math.min(modes.length(), 6); i++) {
                JSONObject m = modes.optJSONObject(i);
                if (m == null) continue;
                int w = m.optInt("width", 0);
                int h = m.optInt("height", 0);
                if (w >= 1280 && h >= 720) {
                    boolean dup = false;
                    for (int[] ex : presets) {
                        if (ex[0] == w && ex[1] == h) { dup = true; break; }
                    }
                    if (!dup) presets.add(new int[] {w, h});
                }
            }
        }
        for (int[] dim : presets) {
            boolean active = (dim[0] == remoteWidth && dim[1] == remoteHeight);
            addResChip(dim[0] + "×" + dim[1], active, () -> {
                cb.onSetDisplayConfig(dim[0], dim[1], 0, null);
                showToast("切换远端分辨率至 " + dim[0] + "×" + dim[1]);
            });
        }
        addResChip("适配手机", false, () -> {
            cb.onSetDisplayConfig(phoneDim[0], phoneDim[1], 0, null);
            showToast("适配手机比例 " + phoneDim[0] + "×" + phoneDim[1]);
        });
    }

    private void addResChip(String label, boolean active, Runnable action) {
        TextView chip = tk.labelView(ctx, label, 11.5f, active ? 0xFF1C1C1E : 0xDEFFFFFF, true);
        chip.setPadding(dp(11), dp(6), dp(11), dp(6));
        chip.setBackground(tk.pill(ctx, active ? Color.WHITE : 0x1FFFFFFF, 0));
        chip.setOnClickListener(v -> action.run());
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-2, -2);
        lp.setMarginEnd(dp(6));
        resChipsRow.addView(chip, lp);
    }

    private ScrollView buildCcPageNetwork() {
        ScrollView sv = new ScrollView(ctx);
        LinearLayout col = new LinearLayout(ctx);
        col.setOrientation(LinearLayout.VERTICAL);

        LinearLayout statsRow = new LinearLayout(ctx);
        statsRow.setOrientation(LinearLayout.HORIZONTAL);
        statRtt = tk.labelView(ctx, "--", 15, 0xFF30D158, true);
        statLoss = tk.labelView(ctx, "0.0%", 15, Color.WHITE, true);
        statFps = tk.labelView(ctx, "0", 15, Color.WHITE, true);
        statDecode = tk.labelView(ctx, "--", 15, Color.WHITE, true);
        statsRow.addView(makeStatCard("延迟", statRtt), statCardLp(true));
        statsRow.addView(makeStatCard("丢包", statLoss), statCardLp(true));
        statsRow.addView(makeStatCard("帧率", statFps), statCardLp(true));
        statsRow.addView(makeStatCard("解码", statDecode), statCardLp(false));
        col.addView(statsRow);

        // RTT sparkline card
        LinearLayout chartBox = new LinearLayout(ctx);
        chartBox.setOrientation(LinearLayout.VERTICAL);
        chartBox.setPadding(dp(10), dp(8), dp(10), dp(8));
        chartBox.setBackground(tk.rounded(ctx, 0x16FFFFFF, 14f, 0, 0));
        LinearLayout chHead = new LinearLayout(ctx);
        chHead.setOrientation(LinearLayout.HORIZONTAL);
        chHead.addView(tk.labelView(ctx, "延迟 RTT 走势", 11, 0x99FFFFFF, false),
            new LinearLayout.LayoutParams(0, -2, 1f));
        chartLinkLabel = tk.labelView(ctx, "P2P 直连", 11, Color.WHITE, true);
        chHead.addView(chartLinkLabel);
        chartBox.addView(chHead);

        sparkline = new OsdOverlayView.SparklineView(ctx);
        LinearLayout.LayoutParams spLp = new LinearLayout.LayoutParams(-1, dp(52));
        spLp.topMargin = dp(6);
        chartBox.addView(sparkline, spLp);

        LinearLayout.LayoutParams cbLp = new LinearLayout.LayoutParams(-1, -2);
        cbLp.topMargin = dp(8);
        col.addView(chartBox, cbLp);

        swOsdEnabled = new UiTokens.PillSwitch(ctx, prefs.osdEnabled(), 0xFF30D158, 0x38FFFFFF);
        col.addView(makeDarkSwitchRow("右下角常驻网络状态", swOsdEnabled, () -> {
            boolean next = !prefs.osdEnabled();
            prefs.setOsdEnabled(next);
            osdView.setVisibility(next ? View.VISIBLE : View.GONE);
            cb.onSetOsdEnabled(next);
            syncUiState();
        }));

        // OSD style segmented row
        LinearLayout styleRow = new LinearLayout(ctx);
        styleRow.setOrientation(LinearLayout.HORIZONTAL);
        styleRow.setGravity(Gravity.CENTER_VERTICAL);
        styleRow.setPadding(dp(2), dp(6), dp(2), dp(4));
        styleRow.addView(tk.labelView(ctx, "浮条样式", 12, 0xDEFFFFFF, false),
            new LinearLayout.LayoutParams(0, -2, 1f));

        LinearLayout styleSeg = new LinearLayout(ctx);
        styleSeg.setOrientation(LinearLayout.HORIZONTAL);
        styleSeg.setPadding(dp(2), dp(2), dp(2), dp(2));
        styleSeg.setBackground(tk.rounded(ctx, 0x4D000000, 10f, 0, 0));
        osdStylePillBtn = darkSegBtn("单行胶囊", () -> {
            prefs.setOsdStyle(AppPrefs.OSD_PILL);
            osdView.setOsdStyle(AppPrefs.OSD_PILL);
            cb.onSetOsdStyle(AppPrefs.OSD_PILL);
            syncUiState();
        });
        osdStyleCardBtn = darkSegBtn("双行卡片", () -> {
            prefs.setOsdStyle(AppPrefs.OSD_CARD);
            osdView.setOsdStyle(AppPrefs.OSD_CARD);
            cb.onSetOsdStyle(AppPrefs.OSD_CARD);
            syncUiState();
        });
        styleSeg.addView(osdStylePillBtn, new LinearLayout.LayoutParams(dp(68), dp(26)));
        styleSeg.addView(osdStyleCardBtn, new LinearLayout.LayoutParams(dp(68), dp(26)));
        styleRow.addView(styleSeg);
        col.addView(styleRow);

        sv.addView(col);
        return sv;
    }

    // ───────────────────────── Screen 7: Shortcuts & Input Drawer ─────────────────────────

    private void buildShortcutsDrawer() {
        keysDrawer = new LinearLayout(ctx);
        keysDrawer.setOrientation(LinearLayout.VERTICAL);
        keysDrawer.setPadding(dp(14), dp(12), dp(14), dp(12));
        keysDrawer.setBackground(tk.rounded(ctx, tk.darkHudBg, 24f, tk.darkHudStroke, 0.8f));
        keysDrawer.setVisibility(View.GONE);
        keysDrawer.setClickable(true);

        // Header
        LinearLayout head = new LinearLayout(ctx);
        head.setOrientation(LinearLayout.HORIZONTAL);
        head.setGravity(Gravity.CENTER_VERTICAL);
        head.addView(tk.labelView(ctx, "快捷键与输入", 14.5f, Color.WHITE, true),
            new LinearLayout.LayoutParams(0, -2, 1f));

        TextView pushClip = tk.labelView(ctx, "推送剪贴板", 11, 0xFF64D2FF, true);
        pushClip.setPadding(dp(9), dp(5), dp(9), dp(5));
        pushClip.setBackground(tk.pill(ctx, 0x260A84FF, 0));
        pushClip.setOnClickListener(v -> {
            cb.onPushClipboard();
            showToast("已推送手机剪贴板至电脑");
        });
        LinearLayout.LayoutParams pcLp = new LinearLayout.LayoutParams(-2, -2);
        pcLp.setMarginEnd(dp(8));
        head.addView(pushClip, pcLp);
        head.addView(darkCircleIcon("x", this::closeAllDrawers), new LinearLayout.LayoutParams(dp(30), dp(30)));
        keysDrawer.addView(head);

        // Text send pill
        LinearLayout inputPill = new LinearLayout(ctx);
        inputPill.setOrientation(LinearLayout.HORIZONTAL);
        inputPill.setGravity(Gravity.CENTER_VERTICAL);
        inputPill.setPadding(dp(12), dp(3), dp(4), dp(3));
        inputPill.setBackground(tk.pill(ctx, 0x1FFFFFFF, 0x29FFFFFF));

        textSendInput = new EditText(ctx);
        textSendInput.setHint("输入要发送到电脑的文字");
        textSendInput.setHintTextColor(0x78FFFFFF);
        textSendInput.setTextColor(Color.WHITE);
        textSendInput.setTextSize(12.5f);
        textSendInput.setSingleLine(true);
        textSendInput.setBackground(null);
        textSendInput.setFilters(new InputFilter[] {new InputFilter.LengthFilter(512)});
        textSendInput.setInputType(InputType.TYPE_CLASS_TEXT);
        textSendInput.setImeOptions(EditorInfo.IME_ACTION_SEND | EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING);
        Runnable doSendText = () -> {
            String t = textSendInput.getText().toString();
            if (!t.isEmpty()) {
                cb.onSendText(t);
                textSendInput.setText("");
            }
        };
        textSendInput.setOnEditorActionListener((v, actionId, event) -> {
            if (actionId == EditorInfo.IME_ACTION_SEND) {
                doSendText.run();
                return true;
            }
            return false;
        });
        inputPill.addView(textSendInput, new LinearLayout.LayoutParams(0, dp(34), 1f));

        FrameLayout sendBtn = new FrameLayout(ctx);
        sendBtn.setBackground(tk.pill(ctx, tk.accent, 0));
        sendBtn.addView(UiTokens.iconView(ctx, "arrowUp", 15, Color.WHITE),
            new FrameLayout.LayoutParams(dp(15), dp(15), Gravity.CENTER));
        sendBtn.setOnClickListener(v -> doSendText.run());
        inputPill.addView(sendBtn, new LinearLayout.LayoutParams(dp(30), dp(30)));

        LinearLayout.LayoutParams ipLp = new LinearLayout.LayoutParams(-1, -2);
        ipLp.topMargin = dp(8);
        ipLp.bottomMargin = dp(8);
        keysDrawer.addView(inputPill, ipLp);

        // 4x4 Key Grid matching apple_ui_preview.html Screen 7
        GridLayout grid = new GridLayout(ctx);
        grid.setColumnCount(4);
        grid.setRowCount(4);

        addKeyCell(grid, 0, 0, 1, 1, "Esc", true, false, () -> cb.onSendShortcut("escape", 0));
        addKeyCell(grid, 0, 1, 1, 1, "Tab", true, false, () -> cb.onSendShortcut("tab", 0));
        addKeyCell(grid, 0, 2, 1, 1, "Delete", true, false, () -> cb.onSendShortcut("delete", 0));
        addKeyCell(grid, 0, 3, 1, 1, "退格", true, false, () -> cb.onSendShortcut("backspace", 0));

        addKeyCell(grid, 1, 0, 1, 1, "Ctrl+C", false, false, () -> cb.onSendShortcut("c", NativeSession.CTRL));
        addKeyCell(grid, 1, 1, 1, 1, "Ctrl+V", false, false, () -> cb.onSendShortcut("v", NativeSession.CTRL));

        // 2x2 Arrow cluster occupying row 1..2, col 2..3
        GridLayout arrows = new GridLayout(ctx);
        arrows.setColumnCount(3);
        arrows.setRowCount(2);
        addArrowKey(arrows, 0, 1, "↑", () -> cb.onSendShortcut("up", 0));
        addArrowKey(arrows, 1, 0, "←", () -> cb.onSendShortcut("left", 0));
        addArrowKey(arrows, 1, 1, "↓", () -> cb.onSendShortcut("down", 0));
        addArrowKey(arrows, 1, 2, "→", () -> cb.onSendShortcut("right", 0));
        GridLayout.LayoutParams arrLp = new GridLayout.LayoutParams(
            GridLayout.spec(1, 2, 1f),
            GridLayout.spec(2, 2, 1f)
        );
        arrLp.width = 0;
        arrLp.height = 0;
        arrLp.setMargins(dp(3), dp(3), dp(3), dp(3));
        grid.addView(arrows, arrLp);

        addKeyCell(grid, 2, 0, 1, 1, "Ctrl+A", false, false, () -> cb.onSendShortcut("a", NativeSession.CTRL));
        addKeyCell(grid, 2, 1, 1, 1, "Ctrl+S", false, false, () -> cb.onSendShortcut("s", NativeSession.CTRL));

        addKeyCell(grid, 3, 0, 1, 1, "Alt+Tab", false, false, () -> cb.onSendShortcut("tab", NativeSession.ALT));
        addKeyCell(grid, 3, 1, 1, 1, "Win+D", false, false, () -> cb.onSendShortcut("d", NativeSession.META));
        addKeyCell(grid, 3, 2, 1, 2, "Enter ↵", false, true, () -> cb.onSendShortcut("enter", 0));

        keysDrawer.addView(grid, new LinearLayout.LayoutParams(-1, 0, 1f));

        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(dp(352), -1, Gravity.END);
        lp.setMargins(dp(10), dp(10), dp(68), dp(10));
        hostContainer.addView(keysDrawer, lp);
    }

    private void addKeyCell(
        GridLayout grid,
        int row,
        int col,
        int rowSpan,
        int colSpan,
        String label,
        boolean mod,
        boolean accent,
        Runnable action
    ) {
        TextView btn = tk.labelView(ctx, label, 12.5f, Color.WHITE, true);
        btn.setGravity(Gravity.CENTER);
        int bg = accent ? tk.accent : (mod ? 0x29FFFFFF : 0x1CFFFFFF);
        btn.setBackground(tk.rounded(ctx, bg, 11f, accent ? 0 : 0x1FFFFFFF, 0.5f));
        btn.setOnClickListener(v -> action.run());

        GridLayout.LayoutParams lp = new GridLayout.LayoutParams(
            GridLayout.spec(row, rowSpan, 1f),
            GridLayout.spec(col, colSpan, 1f)
        );
        lp.width = 0;
        lp.height = 0;
        lp.setMargins(dp(3), dp(3), dp(3), dp(3));
        grid.addView(btn, lp);
    }

    private void addArrowKey(GridLayout grid, int row, int col, String label, Runnable action) {
        TextView btn = tk.labelView(ctx, label, 14, Color.WHITE, true);
        btn.setGravity(Gravity.CENTER);
        btn.setBackground(tk.rounded(ctx, 0x29FFFFFF, 10f, 0, 0));
        btn.setOnClickListener(v -> action.run());
        GridLayout.LayoutParams lp = new GridLayout.LayoutParams(
            GridLayout.spec(row, 1, 1f),
            GridLayout.spec(col, 1, 1f)
        );
        lp.width = 0;
        lp.height = 0;
        lp.setMargins(dp(2), dp(2), dp(2), dp(2));
        grid.addView(btn, lp);
    }

    // ───────────────────────── In-Session Quick File Transfer Drawer ─────────────────────────

    private void buildFilesDrawer() {
        filesDrawer = new LinearLayout(ctx);
        filesDrawer.setOrientation(LinearLayout.VERTICAL);
        filesDrawer.setPadding(dp(14), dp(12), dp(14), dp(12));
        filesDrawer.setBackground(tk.rounded(ctx, tk.darkHudBg, 24f, tk.darkHudStroke, 0.8f));
        filesDrawer.setVisibility(View.GONE);
        filesDrawer.setClickable(true);

        LinearLayout head = new LinearLayout(ctx);
        head.setOrientation(LinearLayout.HORIZONTAL);
        head.setGravity(Gravity.CENTER_VERTICAL);
        head.addView(tk.labelView(ctx, "文件传输（远端）", 14, Color.WHITE, true),
            new LinearLayout.LayoutParams(0, -2, 1f));

        TextView upBtn = tk.labelView(ctx, "上级", 11.5f, 0xDEFFFFFF, true);
        upBtn.setPadding(dp(10), dp(5), dp(10), dp(5));
        upBtn.setBackground(tk.pill(ctx, 0x24FFFFFF, 0));
        upBtn.setOnClickListener(v -> {
            if (!currentRemoteParent.isEmpty()) cb.onFileNavigate(currentRemoteParent);
            else cb.onFileNavigate("");
        });
        LinearLayout.LayoutParams uLp1 = new LinearLayout.LayoutParams(-2, -2);
        uLp1.setMarginEnd(dp(6));
        head.addView(upBtn, uLp1);

        TextView uploadBtn = tk.labelView(ctx, "上传", 11.5f, Color.WHITE, true);
        uploadBtn.setPadding(dp(10), dp(5), dp(10), dp(5));
        uploadBtn.setBackground(tk.pill(ctx, tk.accent, 0));
        uploadBtn.setOnClickListener(v -> cb.onFilePickUpload(currentRemoteDir));
        LinearLayout.LayoutParams uLp2 = new LinearLayout.LayoutParams(-2, -2);
        uLp2.setMarginEnd(dp(6));
        head.addView(uploadBtn, uLp2);

        head.addView(darkCircleIcon("x", this::closeAllDrawers), new LinearLayout.LayoutParams(dp(30), dp(30)));
        filesDrawer.addView(head);

        filesPathLabel = tk.labelView(ctx, "加载中…", 11, 0x99FFFFFF, false);
        filesPathLabel.setSingleLine(true);
        filesPathLabel.setEllipsize(TextUtils.TruncateAt.START);
        filesPathLabel.setPadding(dp(4), dp(6), dp(4), dp(6));
        filesDrawer.addView(filesPathLabel);

        ScrollView sv = new ScrollView(ctx);
        filesListBox = new LinearLayout(ctx);
        filesListBox.setOrientation(LinearLayout.VERTICAL);
        sv.addView(filesListBox);
        filesDrawer.addView(sv, new LinearLayout.LayoutParams(-1, 0, 1f));

        filesProgressLabel = tk.labelView(ctx, "", 11, 0xFF64D2FF, false);
        filesProgressLabel.setPadding(dp(4), dp(6), dp(4), 0);
        filesProgressLabel.setVisibility(View.GONE);
        filesDrawer.addView(filesProgressLabel);

        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(dp(356), -1, Gravity.END);
        lp.setMargins(dp(10), dp(10), dp(68), dp(10));
        hostContainer.addView(filesDrawer, lp);
    }

    private void renderInSessionFileList(JSONObject ev) {
        if (filesListBox == null) return;
        filesListBox.removeAllViews();
        if (!ev.optBoolean("ok", false)) {
            filesPathLabel.setText("读取失败: " + ev.optString("error", ""));
            return;
        }
        JSONObject dir = ev.optJSONObject("dir");
        if (dir == null) return;
        currentRemoteDir = dir.optString("path", "");
        currentRemoteParent = dir.isNull("parent") ? "" : dir.optString("parent", "");
        filesPathLabel.setText(currentRemoteDir);

        JSONArray entries = dir.optJSONArray("entries");
        if (entries == null || entries.length() == 0) {
            filesListBox.addView(tk.labelView(ctx, "空目录", 12, 0x80FFFFFF, false));
            return;
        }
        for (int i = 0; i < entries.length(); i++) {
            JSONObject e = entries.optJSONObject(i);
            if (e == null) continue;
            String name = e.optString("name", "");
            boolean isFile = e.optBoolean("is_file", false);
            long size = e.optLong("size", 0);

            LinearLayout row = new LinearLayout(ctx);
            row.setOrientation(LinearLayout.HORIZONTAL);
            row.setGravity(Gravity.CENTER_VERTICAL);
            row.setPadding(dp(8), dp(8), dp(8), dp(8));
            row.setBackground(tk.rounded(ctx, 0x14FFFFFF, 10f, 0, 0));

            row.addView(UiTokens.iconView(ctx, isFile ? "arrowDown" : "folder", 16,
                isFile ? 0xFF64D2FF : 0xFFFFD60A));

            LinearLayout info = new LinearLayout(ctx);
            info.setOrientation(LinearLayout.VERTICAL);
            info.setPadding(dp(8), 0, dp(6), 0);
            TextView tvName = tk.labelView(ctx, name, 12, Color.WHITE, true);
            tvName.setSingleLine(true);
            tvName.setEllipsize(TextUtils.TruncateAt.MIDDLE);
            info.addView(tvName);
            info.addView(tk.labelView(ctx, isFile ? formatBytes(size) : "文件夹", 10, 0x88FFFFFF, false));
            row.addView(info, new LinearLayout.LayoutParams(0, -2, 1f));

            if (isFile) {
                TextView dl = tk.labelView(ctx, "下载", 11, 0xFF64D2FF, true);
                dl.setPadding(dp(8), dp(4), dp(8), dp(4));
                dl.setBackground(tk.pill(ctx, 0x260A84FF, 0));
                row.addView(dl);
                row.setOnClickListener(v -> cb.onFileDownload(currentRemoteDir, name));
            } else {
                row.addView(UiTokens.iconView(ctx, "chevR", 14, 0x88FFFFFF));
                String nextPath = joinRemotePath(currentRemoteDir, name);
                row.setOnClickListener(v -> cb.onFileNavigate(nextPath));
            }

            LinearLayout.LayoutParams rLp = new LinearLayout.LayoutParams(-1, -2);
            rLp.bottomMargin = dp(5);
            filesListBox.addView(row, rLp);
        }
    }

    private void renderInSessionFileOp(JSONObject ev) {
        if (filesProgressLabel == null) return;
        String op = ev.optString("op", "");
        String name = ev.optString("name", "");
        boolean done = ev.optBoolean("done", false);
        boolean ok = ev.optBoolean("ok", false);
        long bytes = ev.optLong("bytes", 0);
        long total = ev.optLong("total", 0);
        filesProgressLabel.setVisibility(View.VISIBLE);
        if (!done) {
            int pct = total > 0 ? (int) ((bytes * 100L) / total) : 0;
            String verb = "upload".equals(op) ? "正在上传 " : "正在下载 ";
            filesProgressLabel.setText(verb + name + " · " + pct + "%");
        } else if (ok) {
            filesProgressLabel.setText(("upload".equals(op) ? "已上传 " : "已下载 ") + name);
            if ("upload".equals(op)) cb.onFileNavigate(currentRemoteDir);
        } else {
            filesProgressLabel.setText("传输失败: " + ev.optString("error", ""));
        }
    }

    // ───────────────────────── State Sync & Helpers ─────────────────────────

    private void syncUiState() {
        if (tileControl == null) return;
        boolean ctrlOn = !viewOnly;
        tileControl.setBackground(tk.rounded(ctx, ctrlOn ? 0x4D0A84FF : 0x1AFFFFFF, 14f,
            ctrlOn ? 0x990A84FF : 0, 1f));
        tileControlSub.setText(ctrlOn ? "点击切只读" : "当前只读");

        tilePrivacy.setBackground(tk.rounded(ctx, privacyEnabled ? 0x45FF9F0A : 0x1AFFFFFF, 14f,
            privacyEnabled ? 0x99FF9F0A : 0, 1f));
        tilePrivacySub.setText(!privacySupported ? "不支持" : (privacyEnabled ? "物理屏已遮挡" : "物理屏可见"));

        for (int i = 0; i < 3; i++) {
            styleDarkSeg(qualityBtns[i], i == colorMode);
        }
        int[] brs = {4, 8, 14, 30};
        for (int i = 0; i < brs.length; i++) {
            boolean on = brs[i] == bitrateMbps;
            bitrateBtns[i].setBackground(tk.rounded(ctx, on ? Color.WHITE : 0x1FFFFFFF, 10f, 0, 0));
            bitrateBtns[i].setTextColor(on ? 0xFF1C1C1E : 0xDEFFFFFF);
        }
        int[] fpsVals = {15, 30, 60};
        for (int i = 0; i < fpsVals.length; i++) {
            boolean on = fpsVals[i] == maxFps;
            fpsBtns[i].setBackground(tk.rounded(ctx, on ? Color.WHITE : 0x1FFFFFFF, 10f, 0, 0));
            fpsBtns[i].setTextColor(on ? 0xFF1C1C1E : 0xDEFFFFFF);
        }
        swAutoLock.setChecked(autoLockEnabled);

        boolean isExcl = "Exclusive".equalsIgnoreCase(vddMode);
        boolean isExt = "Extended".equalsIgnoreCase(vddMode);
        styleMonitorTile(rtilePhys, !isExcl && !isExt);
        styleMonitorTile(rtileVdExcl, isExcl);
        styleMonitorTile(rtileVdExt, isExt);
        btnInstallVdd.setVisibility(vddSupported && !vddReady && vddCanInstall ? View.VISIBLE : View.GONE);

        for (int i = 0; i < 3; i++) {
            styleDarkSeg(localScaleBtns[i], i == scaleMode);
        }
        swRestoreDisplay.setChecked(restoreOnDisconnect);
        swOsdEnabled.setChecked(prefs.osdEnabled());
        styleDarkSeg(osdStylePillBtn, prefs.osdStyle() == AppPrefs.OSD_PILL);
        styleDarkSeg(osdStyleCardBtn, prefs.osdStyle() == AppPrefs.OSD_CARD);
    }

    private LinearLayout makeCcTile(String icon, String title, TextView subView, Runnable action) {
        LinearLayout tile = new LinearLayout(ctx);
        tile.setOrientation(LinearLayout.HORIZONTAL);
        tile.setGravity(Gravity.CENTER_VERTICAL);
        tile.setPadding(dp(10), dp(9), dp(10), dp(9));
        tile.setBackground(tk.rounded(ctx, 0x1AFFFFFF, 14f, 0, 0));

        FrameLayout icWrap = new FrameLayout(ctx);
        icWrap.setBackground(tk.pill(ctx, 0x26FFFFFF, 0));
        icWrap.addView(UiTokens.iconView(ctx, icon, 14, Color.WHITE),
            new FrameLayout.LayoutParams(dp(14), dp(14), Gravity.CENTER));
        tile.addView(icWrap, new LinearLayout.LayoutParams(dp(28), dp(28)));

        LinearLayout txtCol = new LinearLayout(ctx);
        txtCol.setOrientation(LinearLayout.VERTICAL);
        txtCol.setPadding(dp(8), 0, 0, 0);
        txtCol.addView(tk.labelView(ctx, title, 11.5f, Color.WHITE, true));
        txtCol.addView(subView);
        tile.addView(txtCol, new LinearLayout.LayoutParams(0, -2, 1f));
        tile.setOnClickListener(v -> action.run());
        return tile;
    }

    private LinearLayout makeMonitorTile(String title, boolean virtual, boolean dual, Runnable action) {
        LinearLayout tile = new LinearLayout(ctx);
        tile.setOrientation(LinearLayout.VERTICAL);
        tile.setPadding(dp(8), dp(8), dp(8), dp(8));
        tile.setBackground(tk.rounded(ctx, 0x1AFFFFFF, 14f, 0, 0));

        if (dual) {
            LinearLayout pair = new LinearLayout(ctx);
            pair.setOrientation(LinearLayout.HORIZONTAL);
            View m1 = new View(ctx);
            m1.setBackground(tk.rounded(ctx, 0xFF204DC2, 5f, 0x66FFFFFF, 1f));
            View m2 = new View(ctx);
            m2.setBackground(tk.rounded(ctx, 0xFF4B3BC7, 5f, 0x66FFFFFF, 1f));
            LinearLayout.LayoutParams lp1 = new LinearLayout.LayoutParams(0, dp(24), 1f);
            lp1.setMarginEnd(dp(3));
            pair.addView(m1, lp1);
            pair.addView(m2, new LinearLayout.LayoutParams(0, dp(24), 1f));
            tile.addView(pair);
        } else {
            View m = new View(ctx);
            m.setBackground(tk.rounded(ctx, virtual ? 0xFF4B3BC7 : 0xFF204DC2, 5f, 0x66FFFFFF, 1f));
            tile.addView(m, new LinearLayout.LayoutParams(-1, dp(24)));
        }
        TextView tv = tk.labelView(ctx, title, 11, Color.WHITE, true);
        tv.setPadding(0, dp(6), 0, 0);
        tile.addView(tv);
        tile.setOnClickListener(v -> action.run());
        return tile;
    }

    private void styleMonitorTile(LinearLayout tile, boolean active) {
        tile.setBackground(tk.rounded(ctx, active ? 0x480A84FF : 0x16FFFFFF, 14f,
            active ? 0xFF0A84FF : 0, 1.3f));
    }

    private LinearLayout makeStatCard(String title, TextView valueView) {
        LinearLayout card = new LinearLayout(ctx);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setPadding(dp(8), dp(7), dp(8), dp(7));
        card.setBackground(tk.rounded(ctx, 0x18FFFFFF, 12f, 0, 0));
        card.addView(tk.labelView(ctx, title, 10, 0x8CFFFFFF, false));
        card.addView(valueView);
        return card;
    }

    private LinearLayout.LayoutParams statCardLp(boolean marginEnd) {
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, -2, 1f);
        if (marginEnd) lp.setMarginEnd(dp(6));
        return lp;
    }

    private LinearLayout makeDarkSwitchRow(String label, UiTokens.PillSwitch sw, Runnable onToggle) {
        LinearLayout row = new LinearLayout(ctx);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(dp(2), dp(9), dp(2), dp(4));
        row.addView(tk.labelView(ctx, label, 12, 0xE6FFFFFF, false),
            new LinearLayout.LayoutParams(0, -2, 1f));
        row.addView(sw);
        View.OnClickListener click = v -> onToggle.run();
        row.setOnClickListener(click);
        sw.setOnClickListener(click);
        return row;
    }

    private TextView darkSegBtn(String label, Runnable action) {
        TextView tv = tk.labelView(ctx, label, 11.5f, 0xB8FFFFFF, true);
        tv.setGravity(Gravity.CENTER);
        tv.setOnClickListener(v -> action.run());
        return tv;
    }

    private void styleDarkSeg(TextView btn, boolean on) {
        if (btn == null) return;
        btn.setBackground(on ? tk.rounded(ctx, 0x36FFFFFF, 9f, 0x26FFFFFF, 0.5f) : null);
        btn.setTextColor(on ? Color.WHITE : 0xB0FFFFFF);
    }

    private View darkCircleIcon(String icon, Runnable action) {
        FrameLayout f = new FrameLayout(ctx);
        f.setBackground(tk.pill(ctx, 0x22FFFFFF, 0));
        f.addView(UiTokens.iconView(ctx, icon, 13, Color.WHITE),
            new FrameLayout.LayoutParams(dp(13), dp(13), Gravity.CENTER));
        f.setOnClickListener(v -> action.run());
        return f;
    }

    private int[] phoneLandscapeResolution() {
        DisplayMetrics dm = ctx.getResources().getDisplayMetrics();
        int w = Math.max(dm.widthPixels, dm.heightPixels);
        int h = Math.min(dm.widthPixels, dm.heightPixels);
        // Clamp to clean standard even resolution supported by Parsec VDD / Windows display modes
        int targetW = Math.min(2560, Math.max(1280, w & ~1));
        int targetH = Math.min(1440, Math.max(720, h & ~1));
        return new int[] {targetW, targetH};
    }

    static String joinRemotePath(String base, String name) {
        if (base == null || base.isEmpty()) return name;
        String sep = base.contains("\\") ? "\\" : "/";
        return base.endsWith(sep) ? base + name : base + sep + name;
    }

    static String formatBytes(long bytes) {
        if (bytes < 1024) return bytes + " B";
        if (bytes < 1024 * 1024) return String.format(Locale.US, "%.1f KB", bytes / 1024.0);
        if (bytes < 1024L * 1024L * 1024L) return String.format(Locale.US, "%.1f MB", bytes / (1024.0 * 1024.0));
        return String.format(Locale.US, "%.2f GB", bytes / (1024.0 * 1024.0 * 1024.0));
    }

    private int dp(float v) {
        return UiTokens.dp(ctx, v);
    }
}
