package io.github.l1ear.lucidesk;

import android.annotation.SuppressLint;
import android.app.AlertDialog;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.graphics.Color;
import android.graphics.Insets;
import android.graphics.Typeface;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.provider.OpenableColumns;
import android.text.Editable;
import android.text.InputFilter;
import android.text.InputType;
import android.text.TextUtils;
import android.text.TextWatcher;
import android.view.Gravity;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.HorizontalScrollView;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;

import androidx.activity.OnBackPressedCallback;
import androidx.activity.result.ActivityResultLauncher;
import androidx.activity.result.contract.ActivityResultContracts;
import androidx.fragment.app.FragmentActivity;
import androidx.lifecycle.Lifecycle;

import com.journeyapps.barcodescanner.ScanContract;
import com.journeyapps.barcodescanner.ScanOptions;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Lucidesk Android Full Controller (Fusion Style: Apple Glass x Material 3).
 *
 * Product scope:
 * - Complete remote controller parity with desktop (Private P2P Mesh via no_tun EasyTier,
 *   QR mesh sync, P2P-first 8-digit assistance, LAN pairing, multi-monitor & virtual displays,
 *   remote privacy curtain & lock, H.264 + 4:4:4 hybrid streaming, 1Hz telemetry & OSD,
 *   two-way clipboard, bidirectional file transfer, in-app APK update).
 * - Strictly controller-only: zero host/controlled switches or system-service UI.
 * - Portrait main UI (4 tabs), automatic landscape remote desktop session, portrait restoration on disconnect.
 */
public final class MainActivity extends FragmentActivity implements NativeSession.Listener {
    private enum SessionPurpose { DESKTOP_LANDSCAPE, FILE_TRANSFER_PORTRAIT }

    private record PendingMeshTarget(
        String hostname,
        String virtualIpv4,
        String osHint,
        int port,
        boolean useMeshForward,
        boolean viewOnly,
        SessionPurpose purpose
    ) {}

    private record RemoteFileEntry(String name, boolean isFile, long size) {}

    private final Handler mainHandler = new Handler(Looper.getMainLooper());
    private final ExecutorService ioPool = Executors.newFixedThreadPool(2);
    private final AtomicLong fileReqSeq = new AtomicLong(1);

    private AppPrefs prefs;
    private UiTokens tk;

    // Root views
    private FrameLayout root;
    private FrameLayout portraitShell;
    private FrameLayout tabContentHost;
    private LinearLayout bottomTabBar;
    private TextView portraitToast;
    private FrameLayout connectingOverlay;
    private TextView connectingTitle;
    private TextView connectingStage;

    // Remote landscape stage
    private FrameLayout remoteStage;
    private RemoteView desktop;
    private TextView remoteWaitingBadge;
    private RemoteHudController hud;

    // Portrait tabs
    private int activeTab = 0;
    private final View[] tabViews = new View[4];
    private final LinearLayout[] navItems = new LinearLayout[4];
    private final FrameLayout[] navIconPills = new FrameLayout[4];
    private final ImageView[] navIcons = new ImageView[4];
    private final TextView[] navLabels = new TextView[4];

    // Tab 0: Devices
    private LinearLayout searchBarWrap;
    private EditText searchInput;
    private String deviceQuery = "";
    private LinearLayout devicesChipsRow;
    private LinearLayout devicesContentBox;
    private NativeMesh.MeshSnapshot latestMesh = NativeMesh.MeshSnapshot.empty();

    // Tab 1: Scan & Assist
    private boolean assistMode = true;
    private TextView assistSegBtn;
    private TextView lanSegBtn;
    private LinearLayout assistFormCard;
    private LinearLayout lanFormCard;
    private EditText assistCodeInput;
    private final TextView[] codeDigitBoxes = new TextView[8];
    private TextView assistServerValue;
    private EditText lanAddressInput;
    private EditText lanCredentialInput;
    private LinearLayout recentManualsBox;

    // Tab 2: File Transfer
    private boolean filesViewingRemote = true;
    private TextView filesTargetChip;
    private TextView filesRemoteSegBtn;
    private TextView filesLocalSegBtn;
    private LinearLayout filesCrumbsRow;
    private LinearLayout filesListBox;
    private LinearLayout filesTransferCard;
    private TextView filesTransferTitle;
    private TextView filesTransferPct;
    private View filesProgressFill;
    private View filesProgressTrack;
    private TextView filesDownloadBtn;
    private TextView filesUploadBtn;
    private String tabRemoteDir = "";
    private String tabRemoteParent = "";
    private final List<RemoteFileEntry> tabRemoteEntries = new ArrayList<>();
    private final Set<String> selectedRemoteFiles = new LinkedHashSet<>();
    private final ArrayDeque<Runnable> transferQueue = new ArrayDeque<>();
    private boolean transferBusy = false;
    private final Map<Long, File> pendingUploadTempFiles = new HashMap<>();
    private String pendingUploadTargetDir = "";
    private boolean pickingUploadFiles = false;

    // Tab 3: Settings
    private TextView setMeshTitle;
    private TextView setMeshSub;
    private TextView setScaleValue;
    private TextView setOsdSub;
    private UiTokens.PillSwitch setOsdSwitch;
    private UiTokens.PillSwitch setClipSwitch;
    private TextView setThemeValue;
    private TextView setUpdateSub;
    private TextView setUpdateBadge;
    private AppUpdate cachedUpdate;
    private boolean checkingUpdate = false;

    // Live session state
    private NativeSession active;
    private SessionPurpose sessionPurpose = SessionPurpose.DESKTOP_LANDSCAPE;
    private String activeHostLabel = "远端电脑";
    private String activePeerIp = "";
    private String activePeerOs = "Windows";
    private boolean activeViewOnly = false;
    private boolean activeFileTransferReady = false;
    private PendingMeshTarget pendingMeshTarget;
    private boolean immersive = false;
    private boolean meshPolling = false;

    // Clipboard sync echo suppression
    private ClipboardManager clipboardManager;
    private String lastRemoteClipboard = "";
    private long lastRemoteClipboardMs = 0L;
    private final ClipboardManager.OnPrimaryClipChangedListener clipListener = () -> {
        if (active == null || !prefs.clipboardSync()) return;
        if (System.currentTimeMillis() - lastRemoteClipboardMs < 700L) return;
        String current = readLocalClipboardText();
        if (current != null && !current.isEmpty() && !current.equals(lastRemoteClipboard)) {
            lastRemoteClipboard = current;
            active.setClipboardText(current);
        }
    };

    private final Runnable hidePortraitToastTask = () -> {
        if (portraitToast != null) {
            portraitToast.animate().alpha(0f).setDuration(250)
                .withEndAction(() -> portraitToast.setVisibility(View.GONE)).start();
        }
    };

    private final Runnable meshPollTask = new Runnable() {
        @Override
        public void run() {
            if (!meshPolling) return;
            ioPool.execute(() -> {
                NativeMesh.MeshSnapshot snap = NativeMesh.snapshot();
                mainHandler.post(() -> {
                    if (isFinishing() || isDestroyed()) return;
                    latestMesh = snap;
                    renderDevicesTab();
                    refreshSettingsSummary();
                    if (active == null && activeTab == 2 && filesViewingRemote) {
                        renderPortraitFilesTab();
                    }
                });
            });
            mainHandler.postDelayed(this, 2500);
        }
    };

    private final ActivityResultLauncher<ScanOptions> qrScanner =
        registerForActivityResult(new ScanContract(), result -> {
            if (result != null && result.getContents() != null) {
                handleScannedQr(result.getContents());
            }
        });

    private final ActivityResultLauncher<String[]> filePicker =
        registerForActivityResult(new ActivityResultContracts.OpenMultipleDocuments(), uris -> {
            pickingUploadFiles = false;
            if (uris == null || uris.isEmpty() || active == null) return;
            String remoteDir = pendingUploadTargetDir;
            enqueueSelectedUploads(uris, remoteDir);
        });

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        prefs = new AppPrefs(this);
        tk = UiTokens.resolve(this, prefs.themeMode(), prefs.accentKey());
        clipboardManager = getSystemService(ClipboardManager.class);

        buildRootHierarchy();
        setContentView(root);
        applyPortraitLock();
        applyStatusBarStyle();
        root.requestApplyInsets();

        ensureMeshStartedIfConfigured(false);
        silentCheckUpdateOnce();
        getOnBackPressedDispatcher().addCallback(this, new OnBackPressedCallback(true) {
            @Override
            public void handleOnBackPressed() {
                if (immersive) {
                    if (hud != null && hud.hasOpenDrawer()) {
                        hud.closeDrawers();
                        return;
                    }
                    new AlertDialog.Builder(MainActivity.this, dialogThemeRes())
                        .setTitle("断开当前远控连接？")
                        .setMessage("确认断开与「" + activeHostLabel + "」的远程桌面会话并返回竖屏主界面。")
                        .setPositiveButton("断开", (d, w) -> disconnect("已断开连接"))
                        .setNegativeButton("继续远控", null)
                        .show();
                    return;
                }
                if (connectingOverlay != null && connectingOverlay.getVisibility() == View.VISIBLE) {
                    disconnect("已取消连接");
                    return;
                }
                if (activeTab != 0) {
                    selectTab(0);
                    return;
                }
                setEnabled(false);
                getOnBackPressedDispatcher().onBackPressed();
                setEnabled(true);
            }
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        pickingUploadFiles = false;
        meshPolling = true;
        mainHandler.removeCallbacks(meshPollTask);
        mainHandler.post(meshPollTask);
        if (clipboardManager != null) {
            try {
                clipboardManager.addPrimaryClipChangedListener(clipListener);
            } catch (RuntimeException ignored) {}
        }
        if (active != null && prefs.clipboardSync()) {
            pushLocalClipboardIfChanged();
        }
    }

    @Override
    protected void onPause() {
        meshPolling = false;
        mainHandler.removeCallbacks(meshPollTask);
        if (clipboardManager != null) {
            try {
                clipboardManager.removePrimaryClipChangedListener(clipListener);
            } catch (RuntimeException ignored) {}
        }
        super.onPause();
    }

    @Override
    protected void onStop() {
        if (active != null && !pickingUploadFiles) {
            disconnect("应用转入后台，连接已结束");
        }
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        mainHandler.removeCallbacksAndMessages(null);
        ioPool.shutdownNow();
        if (active != null) {
            active.close();
            active = null;
        }
        super.onDestroy();
    }

    // ───────────────────────── Root UI Construction ─────────────────────────

    private void buildRootHierarchy() {
        root = new FrameLayout(this);
        root.setBackgroundColor(tk.bgBase);

        // Portrait Shell
        portraitShell = new FrameLayout(this);
        portraitShell.setBackground(tk.auroraBackground());
        portraitShell.setOnApplyWindowInsetsListener((view, windowInsets) -> {
            applyPortraitInsets(view, windowInsets);
            return windowInsets;
        });

        tabContentHost = new FrameLayout(this);
        portraitShell.addView(tabContentHost, new FrameLayout.LayoutParams(-1, -1));

        tabViews[0] = buildDevicesTab();
        tabViews[1] = buildAssistTab();
        tabViews[2] = buildFilesTab();
        tabViews[3] = buildSettingsTab();
        for (View tv : tabViews) {
            tabContentHost.addView(tv, new FrameLayout.LayoutParams(-1, -1));
        }

        buildBottomTabBar();
        buildPortraitToast();
        buildConnectingOverlay();
        root.addView(portraitShell, new FrameLayout.LayoutParams(-1, -1));

        // Landscape Remote Stage
        buildRemoteStage();
        root.addView(remoteStage, new FrameLayout.LayoutParams(-1, -1));

        selectTab(activeTab);
        renderDevicesTab();
        renderRecentManuals();
        renderPortraitFilesTab();
        refreshSettingsSummary();
    }

    @SuppressWarnings("deprecation")
    private void applyPortraitInsets(View view, WindowInsets insets) {
        if (immersive) {
            view.setPadding(0, 0, 0, 0);
        } else if (Build.VERSION.SDK_INT >= 30) {
            Insets sys = insets.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            view.setPadding(sys.left, sys.top, sys.right, sys.bottom);
        } else {
            view.setPadding(
                insets.getSystemWindowInsetLeft(),
                insets.getSystemWindowInsetTop(),
                insets.getSystemWindowInsetRight(),
                insets.getSystemWindowInsetBottom()
            );
        }
    }

    private void rebuildUiForThemeChange() {
        tk = UiTokens.resolve(this, prefs.themeMode(), prefs.accentKey());
        buildRootHierarchy();
        setContentView(root);
        applyStatusBarStyle();
        root.requestApplyInsets();
    }

    private void buildBottomTabBar() {
        bottomTabBar = new LinearLayout(this);
        bottomTabBar.setOrientation(LinearLayout.HORIZONTAL);
        bottomTabBar.setGravity(Gravity.CENTER_VERTICAL);
        bottomTabBar.setPadding(dp(8), dp(6), dp(8), dp(6));
        bottomTabBar.setBackground(tk.rounded(this, tk.glassTab, 28f, tk.dark ? tk.glassStroke : tk.sep, 0.8f));
        bottomTabBar.setElevation(dp(8));

        String[] labels = {"设备", "协助", "传输", "设置"};
        String[] icons = {"desktop", "scan", "folder", "gear"};
        for (int i = 0; i < 4; i++) {
            final int idx = i;
            LinearLayout item = new LinearLayout(this);
            item.setOrientation(LinearLayout.VERTICAL);
            item.setGravity(Gravity.CENTER);
            item.setPadding(dp(4), dp(4), dp(4), dp(4));

            FrameLayout iconPill = new FrameLayout(this);
            ImageView iv = UiTokens.iconView(this, icons[i], 20, tk.label2);
            iconPill.addView(iv, new FrameLayout.LayoutParams(dp(20), dp(20), Gravity.CENTER));
            item.addView(iconPill, new LinearLayout.LayoutParams(dp(50), dp(28)));

            TextView lbl = tk.labelView(this, labels[i], 10.5f, tk.label2, true);
            lbl.setPadding(0, dp(2), 0, 0);
            item.addView(lbl);

            item.setOnClickListener(v -> selectTab(idx));
            navItems[i] = item;
            navIconPills[i] = iconPill;
            navIcons[i] = iv;
            navLabels[i] = lbl;
            bottomTabBar.addView(item, new LinearLayout.LayoutParams(0, -2, 1f));
        }

        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-1, -2, Gravity.BOTTOM);
        lp.setMargins(dp(16), 0, dp(16), dp(12));
        portraitShell.addView(bottomTabBar, lp);
    }

    private void selectTab(int index) {
        activeTab = Math.max(0, Math.min(3, index));
        String[] icons = {"desktop", "scan", "folder", "gear"};
        for (int i = 0; i < 4; i++) {
            boolean on = (i == activeTab);
            tabViews[i].setVisibility(on ? View.VISIBLE : View.GONE);
            navIconPills[i].setBackground(on ? tk.pill(this, tk.accentSoft, 0) : null);
            navIcons[i].setImageDrawable(UiTokens.vectorIcon(icons[i], on ? tk.accent : tk.label2));
            navLabels[i].setTextColor(on ? tk.accent : tk.label2);
        }
        if (activeTab == 2) {
            renderPortraitFilesTab();
        } else if (activeTab == 3) {
            refreshSettingsSummary();
        }
    }

    private void buildPortraitToast() {
        portraitToast = tk.labelView(this, "", 12.5f, tk.dark ? Color.WHITE : tk.label, true);
        portraitToast.setPadding(dp(16), dp(9), dp(16), dp(9));
        portraitToast.setBackground(tk.pill(this, tk.glassStrong, tk.dark ? tk.glassStroke : tk.sep));
        portraitToast.setElevation(dp(10));
        portraitToast.setVisibility(View.GONE);
        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        lp.topMargin = dp(12);
        portraitShell.addView(portraitToast, lp);
    }

    private void showToast(String message) {
        if (message == null || message.isEmpty()) return;
        if (immersive && hud != null) {
            hud.showToast(message);
            return;
        }
        if (portraitToast == null) return;
        portraitToast.setText(message);
        portraitToast.setVisibility(View.VISIBLE);
        portraitToast.setAlpha(1f);
        mainHandler.removeCallbacks(hidePortraitToastTask);
        mainHandler.postDelayed(hidePortraitToastTask, 3000);
    }

    private void buildConnectingOverlay() {
        connectingOverlay = new FrameLayout(this);
        connectingOverlay.setBackgroundColor(0x78000000);
        connectingOverlay.setClickable(true);
        connectingOverlay.setVisibility(View.GONE);

        LinearLayout sheet = new LinearLayout(this);
        sheet.setOrientation(LinearLayout.VERTICAL);
        sheet.setGravity(Gravity.CENTER_HORIZONTAL);
        sheet.setPadding(dp(22), dp(22), dp(22), dp(18));
        sheet.setBackground(tk.rounded(this, tk.glassStrong, 22f, tk.dark ? tk.glassStroke : tk.sep, 0.8f));
        sheet.setElevation(dp(12));

        FrameLayout badge = new FrameLayout(this);
        badge.setBackground(tk.pill(this, tk.accentSoft, 0));
        badge.addView(UiTokens.iconView(this, "desktop", 24, tk.accent),
            new FrameLayout.LayoutParams(dp(24), dp(24), Gravity.CENTER));
        sheet.addView(badge, new LinearLayout.LayoutParams(dp(52), dp(52)));

        connectingTitle = tk.labelView(this, "正在连接电脑", 16, tk.label, true);
        connectingTitle.setPadding(0, dp(12), 0, dp(4));
        sheet.addView(connectingTitle);

        connectingStage = tk.labelView(this, "正在建立加密通道…", 12.5f, tk.label2, false);
        connectingStage.setGravity(Gravity.CENTER);
        connectingStage.setPadding(0, 0, 0, dp(16));
        sheet.addView(connectingStage);

        TextView cancelBtn = tk.labelView(this, "取消连接", 13.5f, tk.label, true);
        cancelBtn.setGravity(Gravity.CENTER);
        cancelBtn.setPadding(dp(22), dp(10), dp(22), dp(10));
        cancelBtn.setBackground(tk.pill(this, tk.fill, 0));
        cancelBtn.setOnClickListener(v -> disconnect("已取消连接"));
        sheet.addView(cancelBtn, new LinearLayout.LayoutParams(-1, -2));

        FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(dp(300), -2, Gravity.CENTER);
        connectingOverlay.addView(sheet, lp);
        portraitShell.addView(connectingOverlay, new FrameLayout.LayoutParams(-1, -1));
    }

    private void showConnectingSheet(String title, String stage) {
        if (connectingOverlay == null) return;
        connectingTitle.setText(title == null || title.isEmpty() ? "正在连接电脑" : title);
        connectingStage.setText(stage == null || stage.isEmpty() ? "正在建立加密通道…" : stage);
        connectingOverlay.setVisibility(View.VISIBLE);
    }

    private void hideConnectingSheet() {
        if (connectingOverlay != null) {
            connectingOverlay.setVisibility(View.GONE);
        }
    }

    // ───────────────────────── Tab 0: 我的设备 (Screen 1) ─────────────────────────

    private View buildDevicesTab() {
        ScrollView sv = new ScrollView(this);
        sv.setFillViewport(true);
        LinearLayout body = new LinearLayout(this);
        body.setOrientation(LinearLayout.VERTICAL);
        body.setPadding(dp(16), dp(12), dp(16), dp(94));

        // Top bar: Title + Search + Scan
        LinearLayout top = new LinearLayout(this);
        top.setOrientation(LinearLayout.HORIZONTAL);
        top.setGravity(Gravity.CENTER_VERTICAL);
        top.addView(tk.labelView(this, "我的设备", 24, tk.label, true),
            new LinearLayout.LayoutParams(0, -2, 1f));

        FrameLayout searchBtn = circleIconBtn("search", "搜索设备", tk.glassCard, tk.label, () -> {
            boolean open = searchBarWrap.getVisibility() == View.GONE;
            searchBarWrap.setVisibility(open ? View.VISIBLE : View.GONE);
            if (!open) {
                searchInput.setText("");
                deviceQuery = "";
                renderDevicesTab();
            } else {
                searchInput.requestFocus();
            }
        });
        LinearLayout.LayoutParams sbLp = new LinearLayout.LayoutParams(dp(36), dp(36));
        sbLp.setMarginEnd(dp(8));
        top.addView(searchBtn, sbLp);

        FrameLayout scanBtn = circleIconBtn("scan", "扫码连接", tk.accent, Color.WHITE, this::launchQrScanner);
        top.addView(scanBtn, new LinearLayout.LayoutParams(dp(36), dp(36)));
        body.addView(top);

        // Collapsible Search Bar
        searchBarWrap = new LinearLayout(this);
        searchBarWrap.setOrientation(LinearLayout.HORIZONTAL);
        searchBarWrap.setGravity(Gravity.CENTER_VERTICAL);
        searchBarWrap.setPadding(dp(12), dp(4), dp(12), dp(4));
        searchBarWrap.setBackground(tk.rounded(this, tk.glassStrong, 14f, tk.sep, 0.75f));
        searchBarWrap.setVisibility(View.GONE);
        searchBarWrap.addView(UiTokens.iconView(this, "search", 15, tk.label3));

        searchInput = new EditText(this);
        searchInput.setHint("搜索主机名或虚拟 IP…");
        searchInput.setHintTextColor(tk.label3);
        searchInput.setTextColor(tk.label);
        searchInput.setTextSize(13.5f);
        searchInput.setSingleLine(true);
        searchInput.setBackground(null);
        searchInput.setPadding(dp(8), dp(6), dp(8), dp(6));
        searchInput.addTextChangedListener(new TextWatcher() {
            @Override public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
            @Override public void onTextChanged(CharSequence s, int start, int before, int count) {}
            @Override public void afterTextChanged(Editable s) {
                deviceQuery = s == null ? "" : s.toString().trim().toLowerCase(Locale.ROOT);
                renderDevicesTab();
            }
        });
        searchBarWrap.addView(searchInput, new LinearLayout.LayoutParams(0, -2, 1f));
        LinearLayout.LayoutParams swLp = new LinearLayout.LayoutParams(-1, -2);
        swLp.topMargin = dp(10);
        body.addView(searchBarWrap, swLp);

        // Status chips row
        HorizontalScrollView chipsScroll = new HorizontalScrollView(this);
        chipsScroll.setHorizontalScrollBarEnabled(false);
        devicesChipsRow = new LinearLayout(this);
        devicesChipsRow.setOrientation(LinearLayout.HORIZONTAL);
        devicesChipsRow.setGravity(Gravity.CENTER_VERTICAL);
        chipsScroll.addView(devicesChipsRow);
        LinearLayout.LayoutParams csLp = new LinearLayout.LayoutParams(-1, -2);
        csLp.topMargin = dp(12);
        csLp.bottomMargin = dp(12);
        body.addView(chipsScroll, csLp);

        // Dynamic devices container
        devicesContentBox = new LinearLayout(this);
        devicesContentBox.setOrientation(LinearLayout.VERTICAL);
        body.addView(devicesContentBox);

        sv.addView(body);
        return sv;
    }

    private void renderDevicesTab() {
        if (devicesChipsRow == null || devicesContentBox == null) return;
        devicesChipsRow.removeAllViews();
        devicesContentBox.removeAllViews();

        NativeMesh.MeshSnapshot snap = latestMesh;
        int onlineCount = snap.peers().size();

        // Status chips
        if (snap.running()) {
            addStatusChip(devicesChipsRow, true, "P2P 在线 " + onlineCount, tk.green, tk.greenSoft, null);
            addStatusChip(devicesChipsRow, false, "NAT " + snap.natLabel(), tk.label2, tk.glassCard, null);
            if (!snap.myVirtualIpv4().isEmpty()) {
                String myIp = snap.myVirtualIpv4();
                addStatusChip(devicesChipsRow, false, myIp, tk.label2, tk.glassCard, () -> {
                    copyToLocalClipboard(myIp);
                    showToast("已复制本机虚拟 IP " + myIp);
                });
            }
        } else if (prefs.hasMeshCredentials()) {
            addStatusChip(devicesChipsRow, false, "正在组网…", tk.orange, tk.orangeSoft,
                () -> ensureMeshStartedIfConfigured(true));
        } else {
            addStatusChip(devicesChipsRow, false, "未加入私人网络", tk.label2, tk.glassCard, this::openMeshConfigDialog);
        }

        // If no mesh credentials yet, show onboarding Fusion card
        if (!prefs.hasMeshCredentials()) {
            LinearLayout card = new LinearLayout(this);
            card.setOrientation(LinearLayout.VERTICAL);
            card.setPadding(dp(16), dp(16), dp(16), dp(16));
            card.setBackground(tk.scanHeroBg(this));

            card.addView(tk.labelView(this, "加入与电脑相同的私人 P2P 网络", 15.5f, tk.label, true));
            TextView desc = tk.labelView(this,
                "支持无 VPN 用户态直连，自动发现同网电脑、外网秒级打洞与双向文件传输。", 12.5f, tk.label2, false);
            desc.setPadding(0, dp(6), 0, dp(14));
            card.addView(desc);

            LinearLayout acts = new LinearLayout(this);
            acts.setOrientation(LinearLayout.HORIZONTAL);
            TextView scanSync = primaryPillBtn("扫码同步电脑配置", this::launchQrScanner);
            LinearLayout.LayoutParams lp1 = new LinearLayout.LayoutParams(0, dp(40), 1.25f);
            lp1.setMarginEnd(dp(8));
            acts.addView(scanSync, lp1);

            TextView manualCfg = secondaryPillBtn("手动填写", this::openMeshConfigDialog);
            acts.addView(manualCfg, new LinearLayout.LayoutParams(0, dp(40), 0.85f));
            card.addView(acts);

            LinearLayout.LayoutParams cLp = new LinearLayout.LayoutParams(-1, -2);
            cLp.bottomMargin = dp(14);
            devicesContentBox.addView(card, cLp);
        } else if (snap.errorMsg() != null && !snap.errorMsg().isEmpty()) {
            LinearLayout errCard = new LinearLayout(this);
            errCard.setOrientation(LinearLayout.VERTICAL);
            errCard.setPadding(dp(14), dp(12), dp(14), dp(12));
            errCard.setBackground(tk.rounded(this, tk.orangeSoft, 16f, tk.orange, 0.75f));
            errCard.addView(tk.labelView(this, "私人网络提示", 13, tk.orange, true));
            TextView em = tk.labelView(this, snap.errorMsg(), 12, tk.label, false);
            em.setPadding(0, dp(4), 0, dp(8));
            errCard.addView(em);
            TextView retry = secondaryPillBtn("重新组网", () -> ensureMeshStartedIfConfigured(true));
            errCard.addView(retry, new LinearLayout.LayoutParams(-2, dp(34)));
            LinearLayout.LayoutParams eLp = new LinearLayout.LayoutParams(-1, -2);
            eLp.bottomMargin = dp(12);
            devicesContentBox.addView(errCard, eLp);
        }

        // Track online IPs so saved offline list omits online devices
        Set<String> onlineIps = new HashSet<>();
        List<NativeMesh.MeshPeer> filteredOnline = new ArrayList<>();
        for (NativeMesh.MeshPeer p : snap.peers()) {
            onlineIps.add(p.virtualIpv4());
            if (!deviceQuery.isEmpty()) {
                String hay = (p.hostname() + " " + p.virtualIpv4() + " " + p.osHint()).toLowerCase(Locale.ROOT);
                if (!hay.contains(deviceQuery)) continue;
            }
            filteredOnline.add(p);
        }

        if (!filteredOnline.isEmpty()) {
            for (int i = 0; i < filteredOnline.size(); i++) {
                NativeMesh.MeshPeer peer = filteredOnline.get(i);
                devicesContentBox.addView(buildOnlinePeerCard(peer, i == 0));
            }
        } else if (prefs.hasMeshCredentials() && snap.running()) {
            LinearLayout empty = new LinearLayout(this);
            empty.setOrientation(LinearLayout.VERTICAL);
            empty.setGravity(Gravity.CENTER_HORIZONTAL);
            empty.setPadding(dp(18), dp(22), dp(18), dp(22));
            empty.setBackground(tk.card(this, 18f));
            empty.addView(UiTokens.iconView(this, "network", 26, tk.label3));
            TextView t = tk.labelView(this,
                deviceQuery.isEmpty() ? "正在等待同网电脑上线…" : "没有匹配的在线设备", 13.5f, tk.label, true);
            t.setPadding(0, dp(8), 0, dp(4));
            empty.addView(t);
            empty.addView(tk.labelView(this,
                "确认电脑端已开启「允许被控」并加入网络 " + prefs.networkName(), 11.5f, tk.label2, false));
            LinearLayout.LayoutParams eLp = new LinearLayout.LayoutParams(-1, -2);
            eLp.bottomMargin = dp(14);
            devicesContentBox.addView(empty, eLp);
        }

        // Offline / saved devices section
        List<AppPrefs.SavedDevice> offline = new ArrayList<>();
        for (AppPrefs.SavedDevice d : prefs.savedDevices()) {
            if (onlineIps.contains(d.virtualIpv4())) continue;
            if (!deviceQuery.isEmpty()) {
                String hay = (d.hostname() + " " + d.virtualIpv4()).toLowerCase(Locale.ROOT);
                if (!hay.contains(deviceQuery)) continue;
            }
            offline.add(d);
        }

        if (!offline.isEmpty()) {
            TextView gt = tk.labelView(this, "离线 · 历史设备", 12, tk.label2, true);
            gt.setPadding(dp(4), dp(8), 0, dp(6));
            devicesContentBox.addView(gt);

            LinearLayout group = new LinearLayout(this);
            group.setOrientation(LinearLayout.VERTICAL);
            group.setBackground(tk.card(this, 16f));
            for (int i = 0; i < offline.size(); i++) {
                AppPrefs.SavedDevice dev = offline.get(i);
                group.addView(buildOfflineDeviceRow(dev));
                if (i < offline.size() - 1) {
                    group.addView(hairlineSep());
                }
            }
            devicesContentBox.addView(group);
        }
    }

    private View buildOnlinePeerCard(NativeMesh.MeshPeer peer, boolean featured) {
        LinearLayout card = new LinearLayout(this);
        card.setOrientation(LinearLayout.VERTICAL);
        card.setPadding(dp(12), dp(12), dp(12), dp(12));
        card.setBackground(tk.card(this, 18f));
        LinearLayout.LayoutParams cLp = new LinearLayout.LayoutParams(-1, -2);
        cLp.bottomMargin = dp(12);
        card.setLayoutParams(cLp);

        String rttSuffix = peer.hasRtt() ? String.format(Locale.US, " · %.0fms", peer.rttMs()) : "";
        boolean isRelay = "relay".equalsIgnoreCase(peer.linkKind());
        String pillText = (isRelay ? "中继" : ("lan".equalsIgnoreCase(peer.linkKind()) ? "局域网" : "P2P")) + rttSuffix;

        if (featured) {
            FrameLayout thumb = new FrameLayout(this);
            thumb.setBackground(tk.deviceThumb(this, peer.osHint()));

            // Glass link badge top-left
            LinearLayout lkPill = new LinearLayout(this);
            lkPill.setOrientation(LinearLayout.HORIZONTAL);
            lkPill.setGravity(Gravity.CENTER_VERTICAL);
            lkPill.setPadding(dp(8), dp(4), dp(9), dp(4));
            lkPill.setBackground(tk.pill(this, 0x9914161C, 0x2BFFFFFF));
            lkPill.addView(tk.statusDot(this, isRelay ? 0xFFFF9F0A : 0xFF30D158, 6));
            TextView lkTxt = tk.labelView(this, " " + pillText, 11, Color.WHITE, true);
            lkPill.addView(lkTxt);
            FrameLayout.LayoutParams lkLp = new FrameLayout.LayoutParams(-2, -2, Gravity.TOP | Gravity.START);
            lkLp.setMargins(dp(9), dp(9), 0, 0);
            thumb.addView(lkPill, lkLp);

            // OS pill bottom-right
            TextView osPill = tk.labelView(this, peer.osHint(), 10.5f, 0xEBFFFFFF, true);
            osPill.setPadding(dp(8), dp(3), dp(8), dp(3));
            osPill.setBackground(tk.pill(this, 0x8014161C, 0));
            FrameLayout.LayoutParams osLp = new FrameLayout.LayoutParams(-2, -2, Gravity.BOTTOM | Gravity.END);
            osLp.setMargins(0, 0, dp(9), dp(9));
            thumb.addView(osPill, osLp);

            thumb.setOnClickListener(v -> connectMeshPeer(peer, false, SessionPurpose.DESKTOP_LANDSCAPE));
            LinearLayout.LayoutParams tLp = new LinearLayout.LayoutParams(-1, dp(104));
            tLp.bottomMargin = dp(10);
            card.addView(thumb, tLp);

            LinearLayout infoRow = new LinearLayout(this);
            infoRow.setOrientation(LinearLayout.HORIZONTAL);
            infoRow.setGravity(Gravity.CENTER_VERTICAL);
            infoRow.addView(tk.statusDot(this, tk.green, 8));

            LinearLayout texts = new LinearLayout(this);
            texts.setOrientation(LinearLayout.VERTICAL);
            texts.setPadding(dp(9), 0, 0, 0);
            texts.addView(tk.labelView(this, peer.hostname(), 15, tk.label, true));
            TextView sub = tk.labelView(this, peer.virtualIpv4() + " · " + peer.osHint(), 11.5f, tk.label2, false);
            sub.setTypeface(Typeface.MONOSPACE);
            texts.addView(sub);
            infoRow.addView(texts, new LinearLayout.LayoutParams(0, -2, 1f));
            card.addView(infoRow);

            // Action bar: Connect Desktop + View-only + File Transfer
            LinearLayout acts = new LinearLayout(this);
            acts.setOrientation(LinearLayout.HORIZONTAL);
            acts.setGravity(Gravity.CENTER_VERTICAL);
            LinearLayout.LayoutParams aLp = new LinearLayout.LayoutParams(-1, -2);
            aLp.topMargin = dp(10);

            LinearLayout priBtn = new LinearLayout(this);
            priBtn.setOrientation(LinearLayout.HORIZONTAL);
            priBtn.setGravity(Gravity.CENTER);
            priBtn.setBackground(tk.rounded(this, tk.accent, 12f, 0, 0));
            priBtn.addView(UiTokens.iconView(this, "desktop", 15, Color.WHITE));
            TextView pt = tk.labelView(this, " 连接桌面", 13.5f, Color.WHITE, true);
            priBtn.addView(pt);
            priBtn.setOnClickListener(v -> connectMeshPeer(peer, false, SessionPurpose.DESKTOP_LANDSCAPE));
            LinearLayout.LayoutParams priLp = new LinearLayout.LayoutParams(0, dp(38), 1f);
            priLp.setMarginEnd(dp(7));
            acts.addView(priBtn, priLp);

            FrameLayout viewBtn = squareIconBtn("eye", "只读连接",
                () -> connectMeshPeer(peer, true, SessionPurpose.DESKTOP_LANDSCAPE));
            LinearLayout.LayoutParams icLp = new LinearLayout.LayoutParams(dp(38), dp(38));
            icLp.setMarginEnd(dp(7));
            acts.addView(viewBtn, icLp);

            FrameLayout fileBtn = squareIconBtn("folder", "双向文件传输",
                () -> connectMeshPeer(peer, false, SessionPurpose.FILE_TRANSFER_PORTRAIT));
            acts.addView(fileBtn, new LinearLayout.LayoutParams(dp(38), dp(38)));
            card.addView(acts, aLp);
        } else {
            // Compact card (Screen 1 second online card)
            LinearLayout row = new LinearLayout(this);
            row.setOrientation(LinearLayout.HORIZONTAL);
            row.setGravity(Gravity.CENTER_VERTICAL);
            row.addView(tk.statusDot(this, tk.green, 7));

            FrameLayout osBox = new FrameLayout(this);
            osBox.setBackground(tk.rounded(this, tk.fill, 9f, 0, 0));
            String osIcon = "macOS".equalsIgnoreCase(peer.osHint()) ? "apple" : "win";
            osBox.addView(UiTokens.iconView(this, osIcon, 16, tk.label),
                new FrameLayout.LayoutParams(dp(16), dp(16), Gravity.CENTER));
            LinearLayout.LayoutParams oLp = new LinearLayout.LayoutParams(dp(32), dp(32));
            oLp.setMarginStart(dp(8));
            row.addView(osBox, oLp);

            LinearLayout texts = new LinearLayout(this);
            texts.setOrientation(LinearLayout.VERTICAL);
            texts.setPadding(dp(10), 0, dp(8), 0);
            TextView nm = tk.labelView(this, peer.hostname(), 14, tk.label, true);
            nm.setSingleLine(true);
            nm.setEllipsize(TextUtils.TruncateAt.END);
            texts.addView(nm);
            TextView sub = tk.labelView(this, peer.virtualIpv4() + " · " + pillText, 11, tk.label2, false);
            sub.setSingleLine(true);
            texts.addView(sub);
            row.addView(texts, new LinearLayout.LayoutParams(0, -2, 1f));

            FrameLayout fileBtn = squareIconBtn("folder", "文件传输",
                () -> connectMeshPeer(peer, false, SessionPurpose.FILE_TRANSFER_PORTRAIT));
            LinearLayout.LayoutParams fLp = new LinearLayout.LayoutParams(dp(32), dp(32));
            fLp.setMarginEnd(dp(6));
            row.addView(fileBtn, fLp);

            TextView connBtn = tk.labelView(this, "连接", 12, Color.WHITE, true);
            connBtn.setGravity(Gravity.CENTER);
            connBtn.setPadding(dp(13), dp(6), dp(13), dp(6));
            connBtn.setBackground(tk.pill(this, tk.accent, 0));
            connBtn.setOnClickListener(v -> connectMeshPeer(peer, false, SessionPurpose.DESKTOP_LANDSCAPE));
            row.addView(connBtn);
            card.addView(row);
        }
        return card;
    }

    private View buildOfflineDeviceRow(AppPrefs.SavedDevice dev) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(dp(14), dp(11), dp(14), dp(11));

        FrameLayout osBox = new FrameLayout(this);
        osBox.setBackground(tk.rounded(this, tk.fill, 8f, 0, 0));
        String osIcon = "macOS".equalsIgnoreCase(dev.osHint()) ? "apple" : "win";
        osBox.addView(UiTokens.iconView(this, osIcon, 14, tk.label2),
            new FrameLayout.LayoutParams(dp(14), dp(14), Gravity.CENTER));
        row.addView(osBox, new LinearLayout.LayoutParams(dp(28), dp(28)));

        LinearLayout texts = new LinearLayout(this);
        texts.setOrientation(LinearLayout.VERTICAL);
        texts.setPadding(dp(10), 0, dp(8), 0);
        texts.addView(tk.labelView(this, dev.hostname(), 13.5f, tk.label, true));
        TextView sub = tk.labelView(this, dev.virtualIpv4() + " · 离线", 11, tk.label2, false);
        sub.setTypeface(Typeface.MONOSPACE);
        texts.addView(sub);
        row.addView(texts, new LinearLayout.LayoutParams(0, -2, 1f));

        TextView wakeBtn = tk.labelView(this, "尝试连接", 11.5f, tk.accent, true);
        wakeBtn.setPadding(dp(11), dp(5), dp(11), dp(5));
        wakeBtn.setBackground(tk.pill(this, tk.accentSoft, 0));
        wakeBtn.setOnClickListener(v -> startMeshConnection(
            new PendingMeshTarget(
                dev.hostname(),
                dev.virtualIpv4(),
                dev.osHint(),
                prefs.desktopPort(),
                true,
                false,
                SessionPurpose.DESKTOP_LANDSCAPE
            ),
            ""
        ));
        row.addView(wakeBtn);

        row.setOnLongClickListener(v -> {
            new AlertDialog.Builder(this, dialogThemeRes())
                .setTitle(dev.hostname())
                .setItems(new String[] {"重置已固定 TLS 证书指纹", "从历史设备移除"}, (d, which) -> {
                    if (which == 0) {
                        prefs.upsertSavedDevice(dev.hostname(), dev.virtualIpv4(), dev.osHint(), "");
                        showToast("已重置该设备证书指纹");
                    } else {
                        prefs.removeSavedDevice(dev.virtualIpv4());
                        renderDevicesTab();
                    }
                })
                .show();
            return true;
        });
        return row;
    }

    // ───────────────────────── Tab 1: 扫码与协助 (Screen 2) ─────────────────────────

    private View buildAssistTab() {
        ScrollView sv = new ScrollView(this);
        sv.setFillViewport(true);
        LinearLayout body = new LinearLayout(this);
        body.setOrientation(LinearLayout.VERTICAL);
        body.setPadding(dp(16), dp(12), dp(16), dp(94));

        TextView title = tk.labelView(this, "扫码与协助", 24, tk.label, true);
        title.setPadding(0, 0, 0, dp(12));
        body.addView(title);

        // Scan Hero Card
        LinearLayout scanHero = new LinearLayout(this);
        scanHero.setOrientation(LinearLayout.HORIZONTAL);
        scanHero.setGravity(Gravity.CENTER_VERTICAL);
        scanHero.setPadding(dp(14), dp(14), dp(14), dp(14));
        scanHero.setBackground(tk.scanHeroBg(this));

        FrameLayout si = new FrameLayout(this);
        si.setBackground(tk.rounded(this, tk.accent, 14f, 0, 0));
        si.addView(UiTokens.iconView(this, "scan", 22, Color.WHITE),
            new FrameLayout.LayoutParams(dp(22), dp(22), Gravity.CENTER));
        scanHero.addView(si, new LinearLayout.LayoutParams(dp(44), dp(44)));

        LinearLayout st = new LinearLayout(this);
        st.setOrientation(LinearLayout.VERTICAL);
        st.setPadding(dp(12), 0, dp(8), 0);
        st.addView(tk.labelView(this, "扫码连接电脑", 15, tk.label, true));
        st.addView(tk.labelView(this, "扫电脑「手机远控」或私人网络配置二维码", 11.5f, tk.label2, false));
        scanHero.addView(st, new LinearLayout.LayoutParams(0, -2, 1f));
        scanHero.addView(UiTokens.iconView(this, "chevR", 16, tk.label3));
        scanHero.setOnClickListener(v -> launchQrScanner());
        LinearLayout.LayoutParams shLp = new LinearLayout.LayoutParams(-1, -2);
        shLp.bottomMargin = dp(12);
        body.addView(scanHero, shLp);

        // 2-way segmented toggle
        LinearLayout seg = new LinearLayout(this);
        seg.setOrientation(LinearLayout.HORIZONTAL);
        seg.setPadding(dp(3), dp(3), dp(3), dp(3));
        seg.setBackground(tk.rounded(this, tk.fill, 14f, 0, 0));

        assistSegBtn = tk.labelView(this, "8 位远控码", 13, tk.label, true);
        assistSegBtn.setGravity(Gravity.CENTER);
        assistSegBtn.setOnClickListener(v -> switchManualMode(true));

        lanSegBtn = tk.labelView(this, "局域网 / IP", 13, tk.label2, true);
        lanSegBtn.setGravity(Gravity.CENTER);
        lanSegBtn.setOnClickListener(v -> switchManualMode(false));

        seg.addView(assistSegBtn, new LinearLayout.LayoutParams(0, dp(34), 1f));
        seg.addView(lanSegBtn, new LinearLayout.LayoutParams(0, dp(34), 1f));
        LinearLayout.LayoutParams segLp = new LinearLayout.LayoutParams(-1, -2);
        segLp.bottomMargin = dp(12);
        body.addView(seg, segLp);

        // Form A: 8-digit Assist Code
        assistFormCard = new LinearLayout(this);
        assistFormCard.setOrientation(LinearLayout.VERTICAL);
        assistFormCard.setPadding(dp(14), dp(14), dp(14), dp(14));
        assistFormCard.setBackground(tk.card(this, 18f));

        // 8-digit visual boxes synced with numeric input
        LinearLayout codeRow = new LinearLayout(this);
        codeRow.setOrientation(LinearLayout.HORIZONTAL);
        codeRow.setGravity(Gravity.CENTER);
        for (int i = 0; i < 8; i++) {
            if (i == 4) {
                View gap = new View(this);
                codeRow.addView(gap, new LinearLayout.LayoutParams(dp(10), dp(1)));
            }
            TextView box = tk.labelView(this, "", 19, tk.label, true);
            box.setGravity(Gravity.CENTER);
            box.setTypeface(Typeface.MONOSPACE, Typeface.BOLD);
            box.setBackground(tk.rounded(this, tk.fill2, 10f, tk.sep, 1f));
            codeDigitBoxes[i] = box;
            LinearLayout.LayoutParams bLp = new LinearLayout.LayoutParams(0, dp(46), 1f);
            bLp.setMargins(dp(2), 0, dp(2), 0);
            codeRow.addView(box, bLp);
        }
        codeRow.setOnClickListener(v -> {
            assistCodeInput.requestFocus();
            assistCodeInput.setSelection(assistCodeInput.getText().length());
            InputMethodManager imm = getSystemService(InputMethodManager.class);
            if (imm != null) imm.showSoftInput(assistCodeInput, InputMethodManager.SHOW_IMPLICIT);
        });
        assistFormCard.addView(codeRow);

        assistCodeInput = new EditText(this);
        assistCodeInput.setHint("点击输入 8 位数字远控码");
        assistCodeInput.setHintTextColor(tk.label3);
        assistCodeInput.setTextColor(tk.label);
        assistCodeInput.setTextSize(13.5f);
        assistCodeInput.setSingleLine(true);
        assistCodeInput.setGravity(Gravity.CENTER);
        assistCodeInput.setInputType(InputType.TYPE_CLASS_NUMBER);
        assistCodeInput.setFilters(new InputFilter[] {new InputFilter.LengthFilter(8)});
        assistCodeInput.setSaveEnabled(false);
        assistCodeInput.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        assistCodeInput.setBackground(tk.rounded(this, tk.fill2, 10f, 0, 0));
        assistCodeInput.setPadding(dp(10), dp(8), dp(10), dp(8));
        assistCodeInput.addTextChangedListener(new TextWatcher() {
            @Override public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
            @Override public void onTextChanged(CharSequence s, int start, int before, int count) {}
            @Override public void afterTextChanged(Editable s) {
                syncCodeBoxes(s == null ? "" : s.toString());
            }
        });
        LinearLayout.LayoutParams aciLp = new LinearLayout.LayoutParams(-1, -2);
        aciLp.topMargin = dp(10);
        assistFormCard.addView(assistCodeInput, aciLp);

        TextView aHint = tk.labelView(this,
            "电脑确认后将优先尝试 P2P UDP 打洞直连，受限网络自动无缝中继。", 11.5f, tk.label2, false);
        aHint.setPadding(dp(2), dp(8), dp(2), dp(10));
        assistFormCard.addView(aHint);

        // Assist server row
        LinearLayout srvRow = new LinearLayout(this);
        srvRow.setOrientation(LinearLayout.HORIZONTAL);
        srvRow.setGravity(Gravity.CENTER_VERTICAL);
        srvRow.setPadding(dp(10), dp(9), dp(10), dp(9));
        srvRow.setBackground(tk.rounded(this, tk.fill2, 12f, 0, 0));
        srvRow.addView(UiTokens.iconView(this, "globe", 15, tk.label3));
        TextView srvLbl = tk.labelView(this, " 协助服务器", 12, tk.label2, false);
        srvRow.addView(srvLbl);
        assistServerValue = tk.labelView(this, shortHostLabel(prefs.assistServer()), 12, tk.label, true);
        assistServerValue.setSingleLine(true);
        assistServerValue.setEllipsize(TextUtils.TruncateAt.MIDDLE);
        assistServerValue.setGravity(Gravity.END);
        assistServerValue.setPadding(dp(8), 0, dp(8), 0);
        srvRow.addView(assistServerValue, new LinearLayout.LayoutParams(0, -2, 1f));
        srvRow.addView(tk.labelView(this, "修改", 12, tk.accent, true));
        srvRow.setOnClickListener(v -> openAssistServerDialog());
        assistFormCard.addView(srvRow);

        // Action row: Connect + Paste
        LinearLayout aActs = new LinearLayout(this);
        aActs.setOrientation(LinearLayout.HORIZONTAL);
        LinearLayout.LayoutParams aaLp = new LinearLayout.LayoutParams(-1, -2);
        aaLp.topMargin = dp(12);

        TextView btnConnAssist = primaryPillBtn("连接电脑", () -> {
            String digits = assistCodeInput.getText().toString().replaceAll("[^0-9]", "");
            if (digits.length() != 8) {
                showToast("请输入完整的 8 位数字远控码");
                return;
            }
            hideSoftKeyboard(assistCodeInput);
            startLegacyConnection(true, prefs.assistServer(), digits, "临时协助 " + digits);
            assistCodeInput.setText("");
        });
        LinearLayout.LayoutParams caLp = new LinearLayout.LayoutParams(0, dp(42), 1.4f);
        caLp.setMarginEnd(dp(8));
        aActs.addView(btnConnAssist, caLp);

        TextView btnPaste = secondaryPillBtn("粘贴", () -> {
            String clip = readLocalClipboardText();
            if (clip == null) {
                showToast("剪贴板为空");
                return;
            }
            String digits = clip.replaceAll("[^0-9]", "");
            if (digits.length() >= 8) {
                assistCodeInput.setText(digits.substring(0, 8));
            } else {
                showToast("剪贴板中未找到 8 位远控码");
            }
        });
        aActs.addView(btnPaste, new LinearLayout.LayoutParams(0, dp(42), 0.7f));
        assistFormCard.addView(aActs, aaLp);
        body.addView(assistFormCard);

        // Form B: LAN / Mesh Direct IP
        lanFormCard = new LinearLayout(this);
        lanFormCard.setOrientation(LinearLayout.VERTICAL);
        lanFormCard.setPadding(dp(14), dp(14), dp(14), dp(14));
        lanFormCard.setBackground(tk.card(this, 18f));
        lanFormCard.setVisibility(View.GONE);

        lanAddressInput = makeFormEditText("电脑地址，例如 192.168.1.20:21180 或虚拟 IP",
            InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        lanAddressInput.setText(prefs.lanAddress());
        lanFormCard.addView(lanAddressInput);

        lanCredentialInput = makeFormEditText("局域网配对码（指纹.令牌），或留空连私人网络 IP",
            InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        lanCredentialInput.setSaveEnabled(false);
        lanCredentialInput.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        LinearLayout.LayoutParams lcLp = new LinearLayout.LayoutParams(-1, -2);
        lcLp.topMargin = dp(10);
        lanFormCard.addView(lanCredentialInput, lcLp);

        TextView lHint = tk.labelView(this,
            "填写「指纹.令牌」将使用局域网直连配对；留空或填短密码将通过已加入的私人 P2P 网络直连。",
            11.5f, tk.label2, false);
        lHint.setPadding(dp(2), dp(8), dp(2), dp(12));
        lanFormCard.addView(lHint);

        TextView btnConnLan = primaryPillBtn("立即连接", () -> {
            String addr = lanAddressInput.getText().toString().trim();
            String cred = lanCredentialInput.getText().toString().trim();
            if (addr.isEmpty()) {
                showToast("请输入电脑 IP 地址");
                return;
            }
            hideSoftKeyboard(lanCredentialInput);
            prefs.setLanAddress(addr);
            if (cred.contains(".") && cred.length() >= 80) {
                startLegacyConnection(false, addr, cred, addr);
                lanCredentialInput.setText("");
            } else if (prefs.hasMeshCredentials()) {
                String hostIp = addr.contains(":") ? addr.substring(0, addr.indexOf(':')) : addr;
                int port = prefs.desktopPort();
                if (addr.contains(":")) {
                    try {
                        port = Integer.parseInt(addr.substring(addr.indexOf(':') + 1));
                    } catch (NumberFormatException ignored) {}
                }
                startMeshConnection(
                    new PendingMeshTarget(hostIp, hostIp, "Windows", port,
                        latestMesh.running(), false, SessionPurpose.DESKTOP_LANDSCAPE),
                    cred
                );
                lanCredentialInput.setText("");
            } else {
                showToast("请输入完整局域网配对码，或先配置私人 P2P 网络");
            }
        });
        lanFormCard.addView(btnConnLan, new LinearLayout.LayoutParams(-1, dp(42)));
        body.addView(lanFormCard);

        // Recent manual connections
        TextView recLbl = tk.labelView(this, "最近手动连接", 12, tk.label2, true);
        recLbl.setPadding(dp(4), dp(16), 0, dp(6));
        body.addView(recLbl);

        recentManualsBox = new LinearLayout(this);
        recentManualsBox.setOrientation(LinearLayout.VERTICAL);
        body.addView(recentManualsBox);

        switchManualMode(assistMode);
        syncCodeBoxes("");
        sv.addView(body);
        return sv;
    }

    private void switchManualMode(boolean isAssist) {
        assistMode = isAssist;
        assistFormCard.setVisibility(isAssist ? View.VISIBLE : View.GONE);
        lanFormCard.setVisibility(isAssist ? View.GONE : View.VISIBLE);
        assistSegBtn.setBackground(isAssist ? tk.rounded(this, tk.glassStrong, 11f, tk.sep, 0.5f) : null);
        assistSegBtn.setTextColor(isAssist ? tk.label : tk.label2);
        lanSegBtn.setBackground(!isAssist ? tk.rounded(this, tk.glassStrong, 11f, tk.sep, 0.5f) : null);
        lanSegBtn.setTextColor(!isAssist ? tk.label : tk.label2);
    }

    private void syncCodeBoxes(String raw) {
        String digits = raw.replaceAll("[^0-9]", "");
        for (int i = 0; i < 8; i++) {
            boolean filled = i < digits.length();
            boolean cursor = i == digits.length();
            codeDigitBoxes[i].setText(filled ? String.valueOf(digits.charAt(i)) : "");
            codeDigitBoxes[i].setBackground(tk.rounded(
                this,
                filled ? tk.glassStrong : tk.fill2,
                10f,
                cursor ? tk.accent : tk.sep,
                cursor ? 1.5f : 0.75f
            ));
        }
    }

    private void renderRecentManuals() {
        if (recentManualsBox == null) return;
        recentManualsBox.removeAllViews();
        List<AppPrefs.RecentManual> list = prefs.recentManuals();
        if (list.isEmpty()) {
            LinearLayout empty = new LinearLayout(this);
            empty.setPadding(dp(14), dp(12), dp(14), dp(12));
            empty.setBackground(tk.card(this, 16f));
            empty.addView(tk.labelView(this, "暂无最近手动连接记录", 12.5f, tk.label3, false));
            recentManualsBox.addView(empty);
            return;
        }
        LinearLayout group = new LinearLayout(this);
        group.setOrientation(LinearLayout.VERTICAL);
        group.setBackground(tk.card(this, 16f));
        for (int i = 0; i < list.size(); i++) {
            AppPrefs.RecentManual item = list.get(i);
            LinearLayout row = new LinearLayout(this);
            row.setOrientation(LinearLayout.HORIZONTAL);
            row.setGravity(Gravity.CENTER_VERTICAL);
            row.setPadding(dp(14), dp(11), dp(14), dp(11));

            FrameLayout ic = new FrameLayout(this);
            ic.setBackground(tk.rounded(this, tk.fill, 8f, 0, 0));
            ic.addView(UiTokens.iconView(this, item.relay() ? "globe" : "desktop", 14, tk.accent),
                new FrameLayout.LayoutParams(dp(14), dp(14), Gravity.CENTER));
            row.addView(ic, new LinearLayout.LayoutParams(dp(28), dp(28)));

            LinearLayout tx = new LinearLayout(this);
            tx.setOrientation(LinearLayout.VERTICAL);
            tx.setPadding(dp(10), 0, dp(8), 0);
            tx.addView(tk.labelView(this, item.label(), 13.5f, tk.label, true));
            tx.addView(tk.labelView(this, (item.relay() ? "临时协助 · " : "局域网 · ") + item.address(),
                11, tk.label2, false));
            row.addView(tx, new LinearLayout.LayoutParams(0, -2, 1f));
            row.addView(UiTokens.iconView(this, "chevR", 14, tk.label3));

            row.setOnClickListener(v -> {
                switchManualMode(item.relay());
                if (item.relay()) {
                    prefs.setAssistServer(item.address());
                    assistServerValue.setText(shortHostLabel(item.address()));
                    showToast("已填充协助服务器，请输入新的 8 位远控码");
                } else {
                    lanAddressInput.setText(item.address());
                    showToast("已填充电脑地址");
                }
            });
            group.addView(row);
            if (i < list.size() - 1) group.addView(hairlineSep());
        }
        recentManualsBox.addView(group);
    }

    // ───────────────────────── Tab 2: 双向文件传输 (Screen 3) ─────────────────────────

    private View buildFilesTab() {
        LinearLayout rootCol = new LinearLayout(this);
        rootCol.setOrientation(LinearLayout.VERTICAL);
        rootCol.setPadding(dp(16), dp(12), dp(16), dp(90));

        // Top bar: title + connected PC chip
        LinearLayout top = new LinearLayout(this);
        top.setOrientation(LinearLayout.HORIZONTAL);
        top.setGravity(Gravity.CENTER_VERTICAL);
        top.addView(tk.labelView(this, "文件传输", 24, tk.label, true),
            new LinearLayout.LayoutParams(0, -2, 1f));

        filesTargetChip = tk.labelView(this, "未连接电脑", 11.5f, tk.label2, true);
        filesTargetChip.setPadding(dp(11), dp(5), dp(11), dp(5));
        filesTargetChip.setBackground(tk.pill(this, tk.glassCard, tk.sep));
        filesTargetChip.setOnClickListener(v -> {
            if (active != null && sessionPurpose == SessionPurpose.FILE_TRANSFER_PORTRAIT) {
                new AlertDialog.Builder(this, dialogThemeRes())
                    .setTitle(activeHostLabel)
                    .setItems(new String[] {"切换到横屏远控桌面", "断开文件传输连接"}, (d, which) -> {
                        if (which == 0) {
                            promoteFileSessionToLandscapeDesktop();
                        } else {
                            disconnect("已断开文件传输");
                        }
                    })
                    .show();
            } else {
                selectTab(0);
                showToast("请在「设备」页点电脑卡片的文件夹图标发起传输");
            }
        });
        top.addView(filesTargetChip);
        rootCol.addView(top);

        // 2-way segmented: Remote PC vs Phone Local
        LinearLayout seg = new LinearLayout(this);
        seg.setOrientation(LinearLayout.HORIZONTAL);
        seg.setPadding(dp(3), dp(3), dp(3), dp(3));
        seg.setBackground(tk.rounded(this, tk.fill, 14f, 0, 0));

        filesRemoteSegBtn = tk.labelView(this, "远端电脑", 13, tk.label, true);
        filesRemoteSegBtn.setGravity(Gravity.CENTER);
        filesRemoteSegBtn.setOnClickListener(v -> {
            filesViewingRemote = true;
            renderPortraitFilesTab();
        });

        filesLocalSegBtn = tk.labelView(this, "手机本机", 13, tk.label2, true);
        filesLocalSegBtn.setGravity(Gravity.CENTER);
        filesLocalSegBtn.setOnClickListener(v -> {
            filesViewingRemote = false;
            renderPortraitFilesTab();
        });

        seg.addView(filesRemoteSegBtn, new LinearLayout.LayoutParams(0, dp(34), 1f));
        seg.addView(filesLocalSegBtn, new LinearLayout.LayoutParams(0, dp(34), 1f));
        LinearLayout.LayoutParams sLp = new LinearLayout.LayoutParams(-1, -2);
        sLp.topMargin = dp(10);
        sLp.bottomMargin = dp(8);
        rootCol.addView(seg, sLp);

        // Breadcrumb & folder actions
        LinearLayout crumbBar = new LinearLayout(this);
        crumbBar.setOrientation(LinearLayout.HORIZONTAL);
        crumbBar.setGravity(Gravity.CENTER_VERTICAL);

        HorizontalScrollView crumbScroll = new HorizontalScrollView(this);
        crumbScroll.setHorizontalScrollBarEnabled(false);
        filesCrumbsRow = new LinearLayout(this);
        filesCrumbsRow.setOrientation(LinearLayout.HORIZONTAL);
        filesCrumbsRow.setGravity(Gravity.CENTER_VERTICAL);
        crumbScroll.addView(filesCrumbsRow);
        crumbBar.addView(crumbScroll, new LinearLayout.LayoutParams(0, dp(32), 1f));

        FrameLayout mkdirBtn = circleIconBtn("plus", "新建远端文件夹", tk.glassCard, tk.label, this::promptCreateRemoteDir);
        LinearLayout.LayoutParams mkLp = new LinearLayout.LayoutParams(dp(30), dp(30));
        mkLp.setMarginStart(dp(6));
        crumbBar.addView(mkdirBtn, mkLp);

        FrameLayout refreshBtn = circleIconBtn("refresh", "刷新列表", tk.glassCard, tk.label, () -> {
            if (filesViewingRemote && active != null) {
                active.fileList(fileReqSeq.getAndIncrement(), tabRemoteDir);
            } else {
                renderPortraitFilesTab();
            }
        });
        LinearLayout.LayoutParams rfLp = new LinearLayout.LayoutParams(dp(30), dp(30));
        rfLp.setMarginStart(dp(6));
        crumbBar.addView(refreshBtn, rfLp);
        LinearLayout.LayoutParams cbLp = new LinearLayout.LayoutParams(-1, -2);
        cbLp.bottomMargin = dp(8);
        rootCol.addView(crumbBar, cbLp);

        // Scrollable file list
        ScrollView sv = new ScrollView(this);
        sv.setFillViewport(true);
        filesListBox = new LinearLayout(this);
        filesListBox.setOrientation(LinearLayout.VERTICAL);
        sv.addView(filesListBox);
        rootCol.addView(sv, new LinearLayout.LayoutParams(-1, 0, 1f));

        // Bottom transfer card
        filesTransferCard = new LinearLayout(this);
        filesTransferCard.setOrientation(LinearLayout.VERTICAL);
        filesTransferCard.setPadding(dp(12), dp(10), dp(12), dp(10));
        filesTransferCard.setBackground(tk.card(this, 16f));

        LinearLayout progHead = new LinearLayout(this);
        progHead.setOrientation(LinearLayout.HORIZONTAL);
        progHead.setGravity(Gravity.CENTER_VERTICAL);
        filesTransferTitle = tk.labelView(this, "选择文件下载，或上传手机相册与文档", 12, tk.label, true);
        filesTransferTitle.setSingleLine(true);
        filesTransferTitle.setEllipsize(TextUtils.TruncateAt.MIDDLE);
        progHead.addView(filesTransferTitle, new LinearLayout.LayoutParams(0, -2, 1f));
        filesTransferPct = tk.labelView(this, "", 11.5f, tk.label2, true);
        filesTransferPct.setTypeface(Typeface.MONOSPACE);
        progHead.addView(filesTransferPct);
        filesTransferCard.addView(progHead);

        LinearLayout barWrap = new LinearLayout(this);
        barWrap.setOrientation(LinearLayout.HORIZONTAL);
        barWrap.setBackground(tk.pill(this, tk.fill, 0));
        filesProgressFill = new View(this);
        filesProgressFill.setBackground(tk.pill(this, tk.accent, 0));
        filesProgressTrack = new View(this);
        barWrap.addView(filesProgressFill, new LinearLayout.LayoutParams(0, dp(5), 0f));
        barWrap.addView(filesProgressTrack, new LinearLayout.LayoutParams(0, dp(5), 100f));
        LinearLayout.LayoutParams bwLp = new LinearLayout.LayoutParams(-1, dp(5));
        bwLp.topMargin = dp(7);
        bwLp.bottomMargin = dp(9);
        filesTransferCard.addView(barWrap, bwLp);

        LinearLayout acts = new LinearLayout(this);
        acts.setOrientation(LinearLayout.HORIZONTAL);
        filesDownloadBtn = primaryPillBtn("下载已选 (0)", this::downloadSelectedRemoteFiles);
        LinearLayout.LayoutParams dLp = new LinearLayout.LayoutParams(0, dp(38), 1.15f);
        dLp.setMarginEnd(dp(8));
        acts.addView(filesDownloadBtn, dLp);

        filesUploadBtn = secondaryPillBtn("上传文件 / 相册", () -> {
            if (active == null || !activeFileTransferReady) {
                showToast("请先连接到支持文件传输的电脑");
                return;
            }
            launchUploadPicker(tabRemoteDir);
        });
        acts.addView(filesUploadBtn, new LinearLayout.LayoutParams(0, dp(38), 1f));
        filesTransferCard.addView(acts);

        LinearLayout.LayoutParams tcLp = new LinearLayout.LayoutParams(-1, -2);
        tcLp.topMargin = dp(8);
        rootCol.addView(filesTransferCard, tcLp);

        return rootCol;
    }

    private void renderPortraitFilesTab() {
        if (filesListBox == null) return;

        // Style segmented tabs
        filesRemoteSegBtn.setBackground(filesViewingRemote ? tk.rounded(this, tk.glassStrong, 11f, tk.sep, 0.5f) : null);
        filesRemoteSegBtn.setTextColor(filesViewingRemote ? tk.label : tk.label2);
        filesLocalSegBtn.setBackground(!filesViewingRemote ? tk.rounded(this, tk.glassStrong, 11f, tk.sep, 0.5f) : null);
        filesLocalSegBtn.setTextColor(!filesViewingRemote ? tk.label : tk.label2);

        if (active != null) {
            filesTargetChip.setText("● " + activeHostLabel);
            filesTargetChip.setTextColor(tk.green);
            filesTargetChip.setBackground(tk.pill(this, tk.greenSoft, 0));
        } else {
            filesTargetChip.setText("未连接电脑");
            filesTargetChip.setTextColor(tk.label2);
            filesTargetChip.setBackground(tk.pill(this, tk.glassCard, tk.sep));
        }

        filesCrumbsRow.removeAllViews();
        filesListBox.removeAllViews();

        if (!filesViewingRemote) {
            renderLocalDownloadsList();
            return;
        }

        if (active == null) {
            LinearLayout card = new LinearLayout(this);
            card.setOrientation(LinearLayout.VERTICAL);
            card.setPadding(dp(16), dp(16), dp(16), dp(16));
            card.setBackground(tk.card(this, 18f));
            card.addView(tk.labelView(this, "选择在线电脑开启双向文件传输", 14.5f, tk.label, true));
            TextView sub = tk.labelView(this,
                "无需切横屏即可浏览远端磁盘、下载文件到手机或上传手机相册与文档。", 12, tk.label2, false);
            sub.setPadding(0, dp(5), 0, dp(12));
            card.addView(sub);

            if (latestMesh.peers().isEmpty()) {
                TextView goDev = primaryPillBtn("前往「设备」连接电脑", () -> selectTab(0));
                card.addView(goDev, new LinearLayout.LayoutParams(-1, dp(40)));
            } else {
                for (NativeMesh.MeshPeer peer : latestMesh.peers()) {
                    LinearLayout r = new LinearLayout(this);
                    r.setOrientation(LinearLayout.HORIZONTAL);
                    r.setGravity(Gravity.CENTER_VERTICAL);
                    r.setPadding(dp(10), dp(9), dp(10), dp(9));
                    r.setBackground(tk.rounded(this, tk.fill2, 12f, 0, 0));
                    r.addView(tk.statusDot(this, tk.green, 7));
                    TextView nm = tk.labelView(this, "  " + peer.hostname() + "  (" + peer.virtualIpv4() + ")",
                        13, tk.label, true);
                    nm.setSingleLine(true);
                    nm.setEllipsize(TextUtils.TruncateAt.END);
                    r.addView(nm, new LinearLayout.LayoutParams(0, -2, 1f));
                    r.addView(tk.labelView(this, "连接", 12, tk.accent, true));
                    r.setOnClickListener(v -> connectMeshPeer(peer, false, SessionPurpose.FILE_TRANSFER_PORTRAIT));
                    LinearLayout.LayoutParams rLp = new LinearLayout.LayoutParams(-1, -2);
                    rLp.bottomMargin = dp(6);
                    card.addView(r, rLp);
                }
            }
            filesListBox.addView(card);
            updateTransferButtons();
            return;
        }

        // Breadcrumbs for active remote directory
        TextView upChip = tk.labelView(this, "← 上级", 11.5f, tk.accent, true);
        upChip.setPadding(dp(10), dp(5), dp(10), dp(5));
        upChip.setBackground(tk.pill(this, tk.accentSoft, 0));
        upChip.setOnClickListener(v -> {
            if (active != null) active.fileList(fileReqSeq.getAndIncrement(), tabRemoteParent);
        });
        LinearLayout.LayoutParams uLp = new LinearLayout.LayoutParams(-2, -2);
        uLp.setMarginEnd(dp(6));
        filesCrumbsRow.addView(upChip, uLp);

        String pathText = tabRemoteDir.isEmpty() ? "正在读取远端目录…" : tabRemoteDir;
        TextView pathPill = tk.labelView(this, pathText, 11.5f, tk.label, false);
        pathPill.setTypeface(Typeface.MONOSPACE);
        pathPill.setPadding(dp(10), dp(5), dp(10), dp(5));
        pathPill.setBackground(tk.pill(this, tk.glassCard, tk.sep));
        filesCrumbsRow.addView(pathPill);

        LinearLayout group = new LinearLayout(this);
        group.setOrientation(LinearLayout.VERTICAL);
        group.setBackground(tk.card(this, 16f));

        if (tabRemoteEntries.isEmpty()) {
            TextView empty = tk.labelView(this,
                tabRemoteDir.isEmpty() ? "正在加载远端文件列表…" : "该文件夹为空", 12.5f, tk.label3, false);
            empty.setPadding(dp(14), dp(16), dp(14), dp(16));
            group.addView(empty);
        } else {
            for (int i = 0; i < tabRemoteEntries.size(); i++) {
                RemoteFileEntry e = tabRemoteEntries.get(i);
                group.addView(buildRemoteFileRow(e));
                if (i < tabRemoteEntries.size() - 1) group.addView(hairlineSep());
            }
        }
        filesListBox.addView(group);
        updateTransferButtons();
    }

    private View buildRemoteFileRow(RemoteFileEntry e) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(dp(12), dp(10), dp(12), dp(10));

        if (e.isFile()) {
            boolean checked = selectedRemoteFiles.contains(e.name());
            FrameLayout chk = new FrameLayout(this);
            chk.setBackground(tk.rounded(this, checked ? tk.accent : Color.TRANSPARENT, 6f,
                checked ? tk.accent : tk.label3, 1.4f));
            if (checked) {
                chk.addView(UiTokens.iconView(this, "check", 12, Color.WHITE),
                    new FrameLayout.LayoutParams(dp(12), dp(12), Gravity.CENTER));
            }
            LinearLayout.LayoutParams cLp = new LinearLayout.LayoutParams(dp(19), dp(19));
            cLp.setMarginEnd(dp(10));
            row.addView(chk, cLp);
        }

        FrameLayout badge = new FrameLayout(this);
        badge.setBackground(tk.rounded(this, e.isFile() ? tk.accentSoft : tk.orangeSoft, 8f, 0, 0));
        badge.addView(UiTokens.iconView(this, e.isFile() ? "arrowDown" : "folder", 15,
            e.isFile() ? tk.accent : tk.orange),
            new FrameLayout.LayoutParams(dp(15), dp(15), Gravity.CENTER));
        row.addView(badge, new LinearLayout.LayoutParams(dp(30), dp(30)));

        LinearLayout texts = new LinearLayout(this);
        texts.setOrientation(LinearLayout.VERTICAL);
        texts.setPadding(dp(10), 0, dp(8), 0);
        TextView nm = tk.labelView(this, e.name(), 13, tk.label, true);
        nm.setSingleLine(true);
        nm.setEllipsize(TextUtils.TruncateAt.MIDDLE);
        texts.addView(nm);
        texts.addView(tk.labelView(this,
            e.isFile() ? RemoteHudController.formatBytes(e.size()) : "文件夹", 11, tk.label2, false));
        row.addView(texts, new LinearLayout.LayoutParams(0, -2, 1f));

        if (!e.isFile()) {
            row.addView(UiTokens.iconView(this, "chevR", 14, tk.label3));
            row.setOnClickListener(v -> {
                if (active != null) {
                    selectedRemoteFiles.clear();
                    active.fileList(fileReqSeq.getAndIncrement(),
                        RemoteHudController.joinRemotePath(tabRemoteDir, e.name()));
                }
            });
        } else {
            row.setOnClickListener(v -> {
                if (selectedRemoteFiles.contains(e.name())) selectedRemoteFiles.remove(e.name());
                else selectedRemoteFiles.add(e.name());
                renderPortraitFilesTab();
            });
        }
        return row;
    }

    private void renderLocalDownloadsList() {
        File dir = localDownloadsDir();
        TextView pathPill = tk.labelView(this, "本机下载目录 (" + dir.getName() + ")", 11.5f, tk.label2, false);
        pathPill.setPadding(dp(10), dp(5), dp(10), dp(5));
        pathPill.setBackground(tk.pill(this, tk.glassCard, tk.sep));
        filesCrumbsRow.addView(pathPill);

        File[] files = dir.listFiles();
        LinearLayout group = new LinearLayout(this);
        group.setOrientation(LinearLayout.VERTICAL);
        group.setBackground(tk.card(this, 16f));

        if (files == null || files.length == 0) {
            TextView empty = tk.labelView(this, "暂无已下载文件。切换到「远端电脑」勾选文件下载。",
                12.5f, tk.label3, false);
            empty.setPadding(dp(14), dp(16), dp(14), dp(16));
            group.addView(empty);
        } else {
            java.util.Arrays.sort(files, (a, b) -> Long.compare(b.lastModified(), a.lastModified()));
            for (int i = 0; i < files.length; i++) {
                File f = files[i];
                LinearLayout row = new LinearLayout(this);
                row.setOrientation(LinearLayout.HORIZONTAL);
                row.setGravity(Gravity.CENTER_VERTICAL);
                row.setPadding(dp(12), dp(10), dp(12), dp(10));
                row.addView(UiTokens.iconView(this, "folder", 18, tk.accent));

                LinearLayout tx = new LinearLayout(this);
                tx.setOrientation(LinearLayout.VERTICAL);
                tx.setPadding(dp(10), 0, dp(8), 0);
                TextView nm = tk.labelView(this, f.getName(), 13, tk.label, true);
                nm.setSingleLine(true);
                nm.setEllipsize(TextUtils.TruncateAt.MIDDLE);
                tx.addView(nm);
                tx.addView(tk.labelView(this, RemoteHudController.formatBytes(f.length()), 11, tk.label2, false));
                row.addView(tx, new LinearLayout.LayoutParams(0, -2, 1f));

                if (active != null && activeFileTransferReady) {
                    TextView up = tk.labelView(this, "上传", 11.5f, tk.accent, true);
                    up.setPadding(dp(10), dp(4), dp(10), dp(4));
                    up.setBackground(tk.pill(this, tk.accentSoft, 0));
                    up.setOnClickListener(v -> enqueueUploadLocalFile(f, tabRemoteDir, f.getName(), false));
                    row.addView(up);
                }
                row.setOnLongClickListener(v -> {
                    new AlertDialog.Builder(this, dialogThemeRes())
                        .setTitle(f.getName())
                        .setMessage("删除此本地已下载文件？")
                        .setPositiveButton("删除", (d, w) -> {
                            //noinspection ResultOfMethodCallIgnored
                            f.delete();
                            renderPortraitFilesTab();
                        })
                        .setNegativeButton("取消", null)
                        .show();
                    return true;
                });
                group.addView(row);
                if (i < files.length - 1) group.addView(hairlineSep());
            }
        }
        filesListBox.addView(group);
        updateTransferButtons();
    }

    private void updateTransferButtons() {
        if (filesDownloadBtn == null) return;
        int n = selectedRemoteFiles.size();
        filesDownloadBtn.setText("下载已选 (" + n + ")");
        filesDownloadBtn.setAlpha(active != null && activeFileTransferReady && n > 0 ? 1f : 0.55f);
        filesUploadBtn.setAlpha(active != null && activeFileTransferReady ? 1f : 0.55f);
    }

    private void setTransferProgress(String title, int pct) {
        if (filesTransferTitle == null) return;
        filesTransferTitle.setText(title);
        filesTransferPct.setText(pct >= 0 ? (pct + "%") : "");
        int clamped = Math.max(0, Math.min(100, pct));
        ((LinearLayout.LayoutParams) filesProgressFill.getLayoutParams()).weight = clamped;
        ((LinearLayout.LayoutParams) filesProgressTrack.getLayoutParams()).weight = 100 - clamped;
        filesProgressFill.requestLayout();
    }

    private File localDownloadsDir() {
        File base = getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS);
        if (base == null) base = getFilesDir();
        File dir = new File(base, "Lucidesk");
        if (!dir.exists()) {
            //noinspection ResultOfMethodCallIgnored
            dir.mkdirs();
        }
        return dir;
    }

    private void downloadSelectedRemoteFiles() {
        if (active == null || !activeFileTransferReady) {
            showToast("请先连接到支持文件传输的电脑");
            return;
        }
        if (selectedRemoteFiles.isEmpty()) {
            showToast("请先勾选要下载的文件");
            return;
        }
        List<String> names = new ArrayList<>(selectedRemoteFiles);
        selectedRemoteFiles.clear();
        renderPortraitFilesTab();
        for (String name : names) {
            enqueueDownloadRemoteFile(tabRemoteDir, name);
        }
    }

    private void enqueueDownloadRemoteFile(String remoteDir, String name) {
        NativeSession targetSession = active;
        if (targetSession == null) return;
        File outFile = uniqueDestinationFile(localDownloadsDir(), name);
        transferQueue.add(() -> {
            if (active != targetSession) {
                transferBusy = false;
                return;
            }
            long reqId = fileReqSeq.getAndIncrement();
            setTransferProgress("正在下载 · " + name, 0);
            active.fileDownload(reqId, remoteDir, name, outFile.getAbsolutePath());
        });
        drainTransferQueue();
    }

    private void launchUploadPicker(String remoteDir) {
        pendingUploadTargetDir = remoteDir == null ? "" : remoteDir;
        pickingUploadFiles = true;
        try {
            filePicker.launch(new String[] {"*/*"});
        } catch (ActivityNotFoundException e) {
            pickingUploadFiles = false;
            showToast("无法打开系统文件选择器");
        }
    }

    private void enqueueSelectedUploads(List<Uri> uris, String remoteDir) {
        showToast("正在准备上传 " + uris.size() + " 个文件…");
        ioPool.execute(() -> {
            for (Uri uri : uris) {
                String name = queryDisplayName(uri);
                File temp = new File(getCacheDir(), "upload_" + System.nanoTime() + "_" + name);
                try (InputStream in = getContentResolver().openInputStream(uri);
                     FileOutputStream out = new FileOutputStream(temp)) {
                    if (in == null) continue;
                    byte[] buf = new byte[65536];
                    int read;
                    while ((read = in.read(buf)) != -1) {
                        out.write(buf, 0, read);
                    }
                    mainHandler.post(() -> enqueueUploadLocalFile(temp, remoteDir, name, true));
                } catch (IOException e) {
                    //noinspection ResultOfMethodCallIgnored
                    temp.delete();
                    mainHandler.post(() -> showToast("读取待上传文件失败: " + name));
                }
            }
        });
    }

    private void enqueueUploadLocalFile(File localFile, String remoteDir, String remoteName, boolean deleteTemp) {
        NativeSession targetSession = active;
        if (targetSession == null) {
            if (deleteTemp) {
                //noinspection ResultOfMethodCallIgnored
                localFile.delete();
            }
            return;
        }
        transferQueue.add(() -> {
            if (active != targetSession) {
                if (deleteTemp) {
                    //noinspection ResultOfMethodCallIgnored
                    localFile.delete();
                }
                transferBusy = false;
                return;
            }
            long reqId = fileReqSeq.getAndIncrement();
            if (deleteTemp) {
                pendingUploadTempFiles.put(reqId, localFile);
            }
            setTransferProgress("正在上传 · " + remoteName, 0);
            active.fileUpload(reqId, localFile.getAbsolutePath(), remoteDir, remoteName);
        });
        drainTransferQueue();
    }

    private void drainTransferQueue() {
        if (transferBusy) return;
        Runnable next = transferQueue.poll();
        if (next != null) {
            transferBusy = true;
            next.run();
        }
    }

    private void promptCreateRemoteDir() {
        if (active == null || !activeFileTransferReady || !filesViewingRemote) {
            showToast("请先连接远端电脑文件夹");
            return;
        }
        EditText input = styleDialogEditText(new EditText(this), "新文件夹名称");
        input.setSingleLine(true);
        LinearLayout wrap = wrapDialogInput(input);
        new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("新建远端文件夹")
            .setView(wrap)
            .setPositiveButton("创建", (d, w) -> {
                String name = input.getText().toString().trim();
                if (!name.isEmpty() && active != null) {
                    active.fileCreateDir(fileReqSeq.getAndIncrement(), tabRemoteDir, name);
                }
            })
            .setNegativeButton("取消", null)
            .show();
    }

    // ───────────────────────── Tab 3: 设置 (Screen 4 — Controller Only) ─────────────────────────

    private View buildSettingsTab() {
        ScrollView sv = new ScrollView(this);
        sv.setFillViewport(true);
        LinearLayout body = new LinearLayout(this);
        body.setOrientation(LinearLayout.VERTICAL);
        body.setPadding(dp(16), dp(12), dp(16), dp(94));

        TextView title = tk.labelView(this, "设置", 24, tk.label, true);
        title.setPadding(0, 0, 0, dp(6));
        body.addView(title);

        // Group 1: Private P2P Mesh
        body.addView(sectionHeader("私人 P2P 网络"));
        LinearLayout gMesh = new LinearLayout(this);
        gMesh.setOrientation(LinearLayout.VERTICAL);
        gMesh.setBackground(tk.card(this, 16f));

        setMeshTitle = tk.labelView(this, "尚未配置私人网络", 14, tk.label, true);
        setMeshSub = tk.labelView(this, "点击配置网络名称、密钥与引导节点", 11.5f, tk.label2, false);
        gMesh.addView(settingsNavRow("network", 0xFF38C9E8, 0xFF0A84FF, setMeshTitle, setMeshSub, null,
            this::openMeshConfigDialog));
        gMesh.addView(hairlineSep());
        gMesh.addView(settingsNavRow("scan", 0xFF3CA3FF, 0xFF007AFF,
            tk.labelView(this, "扫码同步电脑网络配置", 14, tk.label, true),
            tk.labelView(this, "免手动输入网络名、密钥与节点", 11.5f, tk.label2, false),
            null, this::launchQrScanner));
        body.addView(gMesh);

        // Group 2: Display & Overlay
        body.addView(sectionHeader("画面与浮窗"));
        LinearLayout gDisp = new LinearLayout(this);
        gDisp.setOrientation(LinearLayout.VERTICAL);
        gDisp.setBackground(tk.card(this, 16f));

        setScaleValue = tk.labelView(this, scaleModeLabel(prefs.scaleMode()) + " ›", 13, tk.label2, false);
        gDisp.addView(settingsNavRow("display", 0xFFBF5AF2, 0xFF8944AB,
            tk.labelView(this, "默认画面适配", 14, tk.label, true),
            null, setScaleValue, this::openScaleModeDialog));
        gDisp.addView(hairlineSep());

        setOsdSub = tk.labelView(this, osdSummaryText(), 11.5f, tk.label2, false);
        setOsdSwitch = new UiTokens.PillSwitch(this, prefs.osdEnabled(), tk.green, tk.fill);
        gDisp.addView(settingsSwitchRow("pulse", 0xFF7D7AFF, 0xFF5856D6,
            tk.labelView(this, "网络状态叠加", 14, tk.label, true),
            setOsdSub, setOsdSwitch,
            () -> {
                int next = prefs.osdStyle() == AppPrefs.OSD_PILL ? AppPrefs.OSD_CARD : AppPrefs.OSD_PILL;
                prefs.setOsdStyle(next);
                refreshSettingsSummary();
                showToast("浮窗样式已切换为：" + (next == AppPrefs.OSD_CARD ? "双行卡片" : "单行胶囊"));
            },
            () -> {
                boolean next = !prefs.osdEnabled();
                prefs.setOsdEnabled(next);
                setOsdSwitch.setChecked(next);
                refreshSettingsSummary();
            }));
        gDisp.addView(hairlineSep());

        setClipSwitch = new UiTokens.PillSwitch(this, prefs.clipboardSync(), tk.green, tk.fill);
        gDisp.addView(settingsSwitchRow("copy", 0xFF4CD964, 0xFF28CD41,
            tk.labelView(this, "剪贴板双向同步", 14, tk.label, true),
            null, setClipSwitch, null,
            () -> {
                boolean next = !prefs.clipboardSync();
                prefs.setClipboardSync(next);
                setClipSwitch.setChecked(next);
            }));
        body.addView(gDisp);

        // Group 3: Appearance & Updates
        body.addView(sectionHeader("外观与更新"));
        LinearLayout gApp = new LinearLayout(this);
        gApp.setOrientation(LinearLayout.VERTICAL);
        gApp.setBackground(tk.card(this, 16f));

        setThemeValue = tk.labelView(this, themeModeLabel(prefs.themeMode()) + " ›", 13, tk.label2, false);
        gApp.addView(settingsNavRow("appearance", 0xFFFFB340, 0xFFFF9500,
            tk.labelView(this, "外观与强调色", 14, tk.label, true),
            null, setThemeValue, this::openAppearanceDialog));
        gApp.addView(hairlineSep());

        setUpdateSub = tk.labelView(this, "当前 v" + installedVersionName(), 11.5f, tk.label2, false);
        setUpdateBadge = tk.labelView(this, "1", 11, Color.WHITE, true);
        setUpdateBadge.setGravity(Gravity.CENTER);
        setUpdateBadge.setBackground(tk.pill(this, tk.red, 0));
        setUpdateBadge.setMinimumWidth(dp(20));
        setUpdateBadge.setMinimumHeight(dp(20));
        setUpdateBadge.setVisibility(View.GONE);

        LinearLayout updRow = settingsNavRow("arrowDown", 0xFFFF6961, 0xFFFF3B30,
            tk.labelView(this, "软件更新", 14, tk.label, true),
            setUpdateSub, setUpdateBadge, () -> checkUpdates(false));
        updRow.setOnLongClickListener(v -> {
            openUpdateMirrorDialog();
            return true;
        });
        gApp.addView(updRow);
        body.addView(gApp);

        TextView foot = tk.labelView(this,
            "Lucidesk 手机端为专用主控端，仅主动连接电脑，不开启本机被控服务。长按「软件更新」可配置下载加速镜像。",
            11, tk.label3, false);
        foot.setPadding(dp(6), dp(10), dp(6), 0);
        body.addView(foot);

        sv.addView(body);
        return sv;
    }

    private void refreshSettingsSummary() {
        if (setMeshTitle == null) return;
        if (prefs.hasMeshCredentials()) {
            setMeshTitle.setText(prefs.networkName());
            if (latestMesh.running()) {
                String ip = latestMesh.myVirtualIpv4().isEmpty() ? "分配中" : latestMesh.myVirtualIpv4();
                setMeshSub.setText("已组网 · " + ip + " · 引导节点 "
                    + latestMesh.bootstrapReachable() + "/" + latestMesh.bootstrapTotal());
            } else if (latestMesh.errorMsg() != null) {
                setMeshSub.setText("组网异常：" + latestMesh.errorMsg());
            } else {
                setMeshSub.setText("已配置 · 点击管理或重连");
            }
        } else {
            setMeshTitle.setText("尚未配置私人网络");
            setMeshSub.setText("点击配置网络名称、密钥与引导节点");
        }
        setScaleValue.setText(scaleModeLabel(prefs.scaleMode()) + " ›");
        setOsdSub.setText(osdSummaryText());
        setOsdSwitch.setChecked(prefs.osdEnabled());
        setClipSwitch.setChecked(prefs.clipboardSync());
        setThemeValue.setText(themeModeLabel(prefs.themeMode()) + " ›");

        String ver = "当前 v" + installedVersionName();
        if (cachedUpdate != null && cachedUpdate.versionCode() > installedVersionCode()) {
            setUpdateSub.setText(ver + " · 新版本 " + cachedUpdate.tag() + " 可用");
            setUpdateBadge.setVisibility(View.VISIBLE);
        } else {
            setUpdateSub.setText(ver + " · 点击检查更新");
            setUpdateBadge.setVisibility(View.GONE);
        }
    }

    // ───────────────────────── Landscape Remote Stage ─────────────────────────

    private void buildRemoteStage() {
        remoteStage = new FrameLayout(this);
        remoteStage.setBackgroundColor(Color.BLACK);
        remoteStage.setVisibility(View.GONE);

        desktop = new RemoteView(this);
        desktop.setScaleMode(prefs.scaleMode());
        desktop.setOnInteraction(() -> {
            if (hud != null) hud.wakeRail();
        });
        desktop.setOnH264Fallback(() -> {
            if (active != null) {
                active.setColorMode(AppPrefs.COLOR_PURE_444);
                prefs.setColorMode(AppPrefs.COLOR_PURE_444);
                showToast("硬件 H.264 不可用，已自动切换纯 4:4:4 画面");
            }
        });
        remoteStage.addView(desktop, new FrameLayout.LayoutParams(-1, -1));

        remoteWaitingBadge = tk.labelView(this, "正在同步电脑画面…", 13, Color.WHITE, true);
        remoteWaitingBadge.setPadding(dp(16), dp(8), dp(16), dp(8));
        remoteWaitingBadge.setBackground(tk.pill(this, 0xCC181A20, 0x2BFFFFFF));
        remoteStage.addView(remoteWaitingBadge, new FrameLayout.LayoutParams(-2, -2, Gravity.CENTER));

        hud = new RemoteHudController(this, prefs, tk, new RemoteHudController.Callbacks() {
            @Override public void onDisconnect() {
                disconnect("已断开连接");
            }
            @Override public void onLockAndDisconnect() {
                if (active != null) {
                    active.lockAndDisconnect();
                    showToast("已请求锁定远端屏幕并断开…");
                }
            }
            @Override public void onToggleViewOnly(boolean viewOnly) {
                activeViewOnly = viewOnly;
                desktop.setViewOnly(viewOnly);
            }
            @Override public void onSwitchMonitor(int displayId) {
                desktop.setActiveDisplayId(displayId);
                if (active != null) active.switchMonitor(displayId);
            }
            @Override public void onSetColorMode(int colorMode) {
                if (active != null) active.setColorMode(colorMode);
            }
            @Override public void onSetStreamQuality(int bitrateMbps, int maxFps) {
                if (active != null) active.setStreamQuality(desktop.getActiveDisplayId(), bitrateMbps, maxFps);
            }
            @Override public void onSetPrivacy(Boolean curtain, Boolean autoLock) {
                if (active != null) active.setPrivacy(curtain, autoLock);
            }
            @Override public void onSendCad() {
                if (active != null) active.sendCtrlAltDel();
            }
            @Override public void onReleaseAllKeys() {
                if (active != null) active.pointer(desktop.getActiveDisplayId(), 0, 0, NativeSession.RELEASE_ALL, 0);
            }
            @Override public void onSetDisplayConfig(int w, int h, int scale, Boolean restore) {
                if (active != null) active.setDisplayConfig(w, h, scale, restore);
            }
            @Override public void onVirtualDisplay(int action, int w, int h) {
                if (active != null) active.virtualDisplay(action, w, h);
            }
            @Override public void onCycleScaleMode() {
                int next = desktop.cycleScaleMode();
                prefs.setScaleMode(next);
                hud.onScaleModeChanged(next);
            }
            @Override public void onSetScaleMode(int scaleMode) {
                desktop.setScaleMode(scaleMode);
                hud.onScaleModeChanged(scaleMode);
            }
            @Override public void onSetOsdEnabled(boolean enabled) {
                refreshSettingsSummary();
            }
            @Override public void onSetOsdStyle(int style) {
                refreshSettingsSummary();
            }
            @Override public void onSendShortcut(String key, int modifiers) {
                if (active != null && !activeViewOnly) active.key(key, modifiers);
            }
            @Override public void onSendText(String text) {
                if (active != null && !activeViewOnly) active.type(text);
            }
            @Override public void onPushClipboard() {
                String clip = readLocalClipboardText();
                if (active != null && clip != null && !clip.isEmpty()) {
                    lastRemoteClipboard = clip;
                    active.setClipboardText(clip);
                }
            }
            @Override public void onOpenFileDrawer() {
                if (active != null) active.fileList(fileReqSeq.getAndIncrement(), tabRemoteDir);
            }
            @Override public void onFileNavigate(String path) {
                if (active != null) active.fileList(fileReqSeq.getAndIncrement(), path);
            }
            @Override public void onFileDownload(String remoteDir, String name) {
                enqueueDownloadRemoteFile(remoteDir, name);
                hud.showToast("开始下载 " + name);
            }
            @Override public void onFilePickUpload(String remoteDir) {
                launchUploadPicker(remoteDir);
            }
        });
        hud.attachTo(remoteStage);
    }

    // ───────────────────────── Session Lifecycle & NativeSession.Listener ─────────────────────────

    private void connectMeshPeer(NativeMesh.MeshPeer peer, boolean viewOnly, SessionPurpose purpose) {
        startMeshConnection(
            new PendingMeshTarget(
                peer.hostname(),
                peer.virtualIpv4(),
                peer.osHint(),
                prefs.desktopPort(),
                true,
                viewOnly,
                purpose
            ),
            ""
        );
    }

    private void startMeshConnection(PendingMeshTarget target, String accessPassword) {
        if (active != null) {
            if (sessionPurpose == SessionPurpose.FILE_TRANSFER_PORTRAIT && activePeerIp.equals(target.virtualIpv4())) {
                if (target.purpose() == SessionPurpose.DESKTOP_LANDSCAPE) {
                    activeViewOnly = target.viewOnly();
                    promoteFileSessionToLandscapeDesktop();
                } else {
                    selectTab(2);
                }
                return;
            }
            disconnect("");
        }
        if (!prefs.hasMeshCredentials()) {
            showToast("请先配置或扫码同步私人 P2P 网络");
            openMeshConfigDialog();
            return;
        }
        pendingMeshTarget = target;
        sessionPurpose = target.purpose();
        activeHostLabel = target.hostname();
        activePeerIp = target.virtualIpv4();
        activePeerOs = target.osHint();
        activeViewOnly = target.viewOnly();
        activeFileTransferReady = false;
        tabRemoteDir = "";
        tabRemoteParent = "";
        tabRemoteEntries.clear();
        selectedRemoteFiles.clear();

        String pinnedFp = prefs.pinnedFingerprint(target.virtualIpv4());
        try {
            NativeSession session = new NativeSession(this);
            active = session;
            if (sessionPurpose == SessionPurpose.DESKTOP_LANDSCAPE) {
                desktop.setSession(session);
                desktop.setViewOnly(activeViewOnly);
                desktop.setScaleMode(prefs.scaleMode());
            } else {
                desktop.setSession(null);
            }
            showConnectingSheet("正在连接 " + target.hostname(), "正在通过私人 P2P 网络建立加密隧道…");
            session.startMesh(
                target.virtualIpv4() + ":" + target.port(),
                prefs.networkName(),
                prefs.networkSecret(),
                accessPassword,
                pinnedFp,
                target.useMeshForward(),
                prefs.colorMode()
            );
        } catch (RuntimeException | LinkageError err) {
            disconnect(err.getMessage() == null ? "无法启动私人网络连接" : err.getMessage());
        }
    }

    private void startLegacyConnection(boolean relay, String endpoint, String credential, String label) {
        if (active != null) disconnect("");
        pendingMeshTarget = null;
        sessionPurpose = SessionPurpose.DESKTOP_LANDSCAPE;
        activeHostLabel = label;
        activePeerIp = "";
        activePeerOs = "Windows";
        activeViewOnly = false;
        activeFileTransferReady = false;

        prefs.recordRecentManual(label, relay, endpoint);
        renderRecentManuals();

        try {
            NativeSession session = new NativeSession(this);
            active = session;
            desktop.setSession(session);
            desktop.setViewOnly(false);
            desktop.setScaleMode(prefs.scaleMode());
            showConnectingSheet(
                relay ? "正在请求远程协助" : "正在连接 " + endpoint,
                relay ? "等待电脑端点击「允许控制」…" : "正在建立局域网 QUIC 加密连接…"
            );
            session.start(relay, endpoint, credential);
        } catch (RuntimeException | LinkageError err) {
            disconnect(err.getMessage() == null ? "无法启动远控连接" : err.getMessage());
        }
    }

    private void promoteFileSessionToLandscapeDesktop() {
        if (active == null) return;
        sessionPurpose = SessionPurpose.DESKTOP_LANDSCAPE;
        desktop.setSession(active);
        desktop.setViewOnly(activeViewOnly);
        desktop.setScaleMode(prefs.scaleMode());
        enterLandscapeRemoteUi(activeHostLabel);
        active.requestKeyFrame();
    }

    private void enterLandscapeRemoteUi(String hostName) {
        hideConnectingSheet();
        portraitShell.setVisibility(View.GONE);
        remoteStage.setVisibility(View.VISIBLE);
        remoteWaitingBadge.setText(hostName + " · 正在接收桌面画面…");
        remoteWaitingBadge.setVisibility(desktop.hasFrame() ? View.GONE : View.VISIBLE);
        desktop.setKeepScreenOn(true);
        hud.resetForSession(hostName, activeViewOnly);
        setRemotePresentation(true);
    }

    private void disconnect(String message) {
        NativeSession previous = active;
        active = null;
        activeFileTransferReady = false;
        transferQueue.clear();
        transferBusy = false;
        for (File tmp : pendingUploadTempFiles.values()) {
            //noinspection ResultOfMethodCallIgnored
            tmp.delete();
        }
        pendingUploadTempFiles.clear();

        if (previous != null) previous.close();
        desktop.setSession(null);
        desktop.setKeepScreenOn(false);
        hud.onSessionEnded();
        hideConnectingSheet();
        remoteStage.setVisibility(View.GONE);
        portraitShell.setVisibility(View.VISIBLE);
        setRemotePresentation(false);
        renderPortraitFilesTab();
        if (message != null && !message.isEmpty()) {
            showToast(message);
        }
    }

    @Override
    public void onStatus(long id, int state, String message) {
        mainHandler.post(() -> {
            if (active == null || active.id != id) return;
            switch (state) {
                case NativeSession.STAGE -> showConnectingSheet("正在连接 " + activeHostLabel, message);
                case NativeSession.PEER_FINGERPRINT -> {
                    if (!activePeerIp.isEmpty() && message != null && !message.isEmpty()) {
                        prefs.upsertSavedDevice(activeHostLabel, activePeerIp, activePeerOs, message);
                        renderDevicesTab();
                    }
                }
                case NativeSession.NEED_PASSWORD -> {
                    // Detach active so the immediately-following CLOSED(id, "") is ignored cleanly.
                    PendingMeshTarget retryTarget = pendingMeshTarget;
                    active = null;
                    desktop.setSession(null);
                    hideConnectingSheet();
                    if (retryTarget != null) {
                        promptAccessPasswordDialog(retryTarget, "WRONG".equalsIgnoreCase(message));
                    } else {
                        showToast("电脑需要访问密码");
                    }
                }
                case NativeSession.CONNECTED -> {
                    if (message != null && !message.isEmpty()) {
                        activeHostLabel = message;
                    }
                    if (!activePeerIp.isEmpty()) {
                        prefs.upsertSavedDevice(activeHostLabel, activePeerIp, activePeerOs, null);
                    }
                    if (sessionPurpose == SessionPurpose.FILE_TRANSFER_PORTRAIT) {
                        hideConnectingSheet();
                        selectTab(2);
                        filesViewingRemote = true;
                        renderPortraitFilesTab();
                        showToast("已连接 " + activeHostLabel + " 文件传输");
                        active.fileList(fileReqSeq.getAndIncrement(), "");
                    } else {
                        enterLandscapeRemoteUi(activeHostLabel);
                    }
                }
                case NativeSession.CLOSED -> disconnect(
                    message == null || message.isEmpty() ? "已断开连接" : message
                );
                default -> {}
            }
        });
    }

    @Override
    public void onFrame(long id, int displayId, int width, int height, int[] regions, int[] colors) {
        if (sessionPurpose != SessionPurpose.DESKTOP_LANDSCAPE) return;
        if (desktop.applyFrame(id, displayId, width, height, regions, colors)) {
            mainHandler.post(() -> {
                if (active != null && active.id == id) {
                    remoteWaitingBadge.setVisibility(View.GONE);
                }
            });
        }
    }

    @Override
    public void onH264Frame(
        long id,
        int displayId,
        int screenW,
        int screenH,
        int encW,
        int encH,
        byte[] annexB,
        boolean isKeyframe,
        int[] dirtyRects
    ) {
        if (sessionPurpose != SessionPurpose.DESKTOP_LANDSCAPE) return;
        if (desktop.applyH264Frame(id, displayId, screenW, screenH, encW, encH, annexB, isKeyframe, dirtyRects)) {
            mainHandler.post(() -> {
                if (active != null && active.id == id) {
                    remoteWaitingBadge.setVisibility(View.GONE);
                }
            });
        }
    }

    @Override
    public void onControlEvent(long id, String kind, String json) {
        mainHandler.post(() -> {
            if (active == null || active.id != id) return;
            if ("file_transfer_available".equals(kind)) {
                activeFileTransferReady = true;
                if (sessionPurpose == SessionPurpose.FILE_TRANSFER_PORTRAIT && tabRemoteDir.isEmpty()) {
                    active.fileList(fileReqSeq.getAndIncrement(), "");
                }
                updateTransferButtons();
            } else if ("clipboard".equals(kind)) {
                handleRemoteClipboardEvent(json);
            } else if ("file_list".equals(kind)) {
                handlePortraitFileListEvent(json);
            } else if ("file_op".equals(kind)) {
                handlePortraitFileOpEvent(json);
            }
            if (hud != null) {
                hud.applyControlEvent(kind, json, desktop.lastDecodeMs());
            }
        });
    }

    private void handleRemoteClipboardEvent(String json) {
        if (!prefs.clipboardSync()) return;
        try {
            String text = new JSONObject(json).optString("text", "");
            if (!text.isEmpty() && !text.equals(lastRemoteClipboard)) {
                lastRemoteClipboard = text;
                lastRemoteClipboardMs = System.currentTimeMillis();
                copyToLocalClipboard(text);
            }
        } catch (JSONException ignored) {}
    }

    private void handlePortraitFileListEvent(String json) {
        try {
            JSONObject ev = new JSONObject(json);
            if (!ev.optBoolean("ok", false)) {
                showToast("读取远端目录失败：" + ev.optString("error", ""));
                return;
            }
            JSONObject dir = ev.optJSONObject("dir");
            if (dir == null) return;
            tabRemoteDir = dir.optString("path", "");
            tabRemoteParent = dir.isNull("parent") ? "" : dir.optString("parent", "");
            tabRemoteEntries.clear();
            JSONArray entries = dir.optJSONArray("entries");
            if (entries != null) {
                for (int i = 0; i < entries.length(); i++) {
                    JSONObject e = entries.optJSONObject(i);
                    if (e == null) continue;
                    tabRemoteEntries.add(new RemoteFileEntry(
                        e.optString("name", ""),
                        e.optBoolean("is_file", false),
                        e.optLong("size", 0)
                    ));
                }
            }
            if (activeTab == 2 && filesViewingRemote) {
                renderPortraitFilesTab();
            }
        } catch (JSONException ignored) {}
    }

    private void handlePortraitFileOpEvent(String json) {
        try {
            JSONObject ev = new JSONObject(json);
            long reqId = ev.optLong("req_id", 0);
            String op = ev.optString("op", "");
            String name = ev.optString("name", "");
            boolean done = ev.optBoolean("done", false);
            boolean ok = ev.optBoolean("ok", false);
            long bytes = ev.optLong("bytes", 0);
            long total = ev.optLong("total", 0);

            if (!done) {
                int pct = total > 0 ? (int) ((bytes * 100L) / total) : 0;
                String verb = "upload".equals(op) ? "正在上传 · " : "正在下载 · ";
                setTransferProgress(verb + name, pct);
                return;
            }

            File tmp = pendingUploadTempFiles.remove(reqId);
            if (tmp != null) {
                //noinspection ResultOfMethodCallIgnored
                tmp.delete();
            }

            if ("mkdir".equals(op)) {
                if (ok) {
                    showToast("已新建文件夹 " + name);
                    if (active != null) active.fileList(fileReqSeq.getAndIncrement(), tabRemoteDir);
                } else {
                    showToast("创建文件夹失败：" + ev.optString("error", ""));
                }
                return;
            }

            if (ok) {
                setTransferProgress(("upload".equals(op) ? "上传完成 · " : "已下载到本机 · ") + name, 100);
                showToast(("upload".equals(op) ? "已上传 " : "已下载 ") + name);
                if ("upload".equals(op) && active != null) {
                    active.fileList(fileReqSeq.getAndIncrement(), tabRemoteDir);
                } else if (!filesViewingRemote) {
                    renderPortraitFilesTab();
                }
            } else {
                setTransferProgress("传输失败 · " + name, 0);
                showToast("传输失败：" + ev.optString("error", ""));
            }
            transferBusy = false;
            drainTransferQueue();
        } catch (JSONException ignored) {}
    }

    // ───────────────────────── Mesh, QR Scanning, Updates & Dialogs ─────────────────────────

    private void ensureMeshStartedIfConfigured(boolean forceRestart) {
        if (!prefs.hasMeshCredentials()) return;
        ioPool.execute(() -> {
            if (forceRestart) NativeMesh.stop();
            NativeMesh.MeshSnapshot snap = NativeMesh.snapshot();
            if (!snap.running() || forceRestart) {
                try {
                    NativeMesh.start(
                        prefs.networkName(),
                        prefs.networkSecret(),
                        prefs.deviceHostname(),
                        prefs.bootstrapPeers(),
                        prefs.virtualIpv4(),
                        prefs.lazyP2p()
                    );
                } catch (RuntimeException | LinkageError err) {
                    mainHandler.post(() -> showToast("组网启动失败：" + err.getMessage()));
                }
            }
            NativeMesh.MeshSnapshot after = NativeMesh.snapshot();
            mainHandler.post(() -> {
                if (isFinishing() || isDestroyed()) return;
                latestMesh = after;
                renderDevicesTab();
                refreshSettingsSummary();
            });
        });
    }

    private void launchQrScanner() {
        if (active != null && sessionPurpose == SessionPurpose.DESKTOP_LANDSCAPE) return;
        if (!getPackageManager().hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)) {
            showToast("设备没有可用摄像头，请手动输入");
            return;
        }
        qrScanner.launch(new ScanOptions()
            .setCaptureActivity(PortraitScannerActivity.class)
            .setDesiredBarcodeFormats(ScanOptions.QR_CODE)
            // Use the portrait direction declared by PortraitScannerActivity.
            .setOrientationLocked(false)
            .setBeepEnabled(false)
            .setBarcodeImageEnabled(false));
    }

    private void handleScannedQr(String raw) {
        final ConnectionInvite invite;
        try {
            invite = ConnectionInvite.parse(raw);
        } catch (IllegalArgumentException err) {
            showToast("请扫描电脑端 Lucidesk 生成的连接或私人网络二维码");
            return;
        }
        switch (invite.kind()) {
            case MESH_SYNC -> {
                prefs.saveMeshConfig(
                    invite.meshName(),
                    invite.meshSecret(),
                    invite.meshPeers(),
                    prefs.virtualIpv4(),
                    invite.desktopPort(),
                    prefs.lazyP2p()
                );
                if (!invite.assistUrl().isEmpty()) {
                    prefs.setAssistServer(invite.assistUrl());
                    if (assistServerValue != null) {
                        assistServerValue.setText(shortHostLabel(prefs.assistServer()));
                    }
                }
                showToast("已同步私人网络「" + invite.meshName() + "」，正在自动组网…");
                selectTab(0);
                ensureMeshStartedIfConfigured(true);
            }
            case ASSIST -> {
                prefs.setAssistServer(invite.address());
                if (assistServerValue != null) {
                    assistServerValue.setText(shortHostLabel(invite.address()));
                }
                startLegacyConnection(true, invite.address(), invite.code(), "扫码协助 " + invite.code());
            }
            case LAN -> {
                prefs.setLanAddress(invite.address());
                if (lanAddressInput != null) lanAddressInput.setText(invite.address());
                startLegacyConnection(false, invite.address(), invite.code(), invite.address());
            }
        }
    }

    private void promptAccessPasswordDialog(PendingMeshTarget target, boolean wrongPreviously) {
        LinearLayout content = new LinearLayout(this);
        content.setOrientation(LinearLayout.VERTICAL);
        content.setPadding(dp(20), dp(8), dp(20), dp(4));

        TextView msg = tk.labelView(this,
            wrongPreviously
                ? "访问密码不正确，请重新输入「" + target.hostname() + "」的固定访问密码。"
                : "「" + target.hostname() + "」已开启固定访问密码保护。",
            12.5f, wrongPreviously ? tk.red : tk.label2, wrongPreviously);
        msg.setPadding(0, 0, 0, dp(10));
        content.addView(msg);

        EditText pwInput = styleDialogEditText(new EditText(this), "输入 6~16 位访问密码");
        pwInput.setSingleLine(true);
        pwInput.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        pwInput.setSaveEnabled(false);
        pwInput.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        content.addView(pwInput);

        AlertDialog dialog = new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("需要访问密码")
            .setView(content)
            .setPositiveButton("连接", (d, w) -> {
                String pwd = pwInput.getText().toString().trim();
                if (!pwd.isEmpty()) {
                    startMeshConnection(target, pwd);
                } else {
                    showToast("请输入访问密码");
                }
            })
            .setNegativeButton("取消", null)
            .create();
        dialog.show();
        if (wrongPreviously) {
            pwInput.animate().translationX(-16f).setDuration(60).withEndAction(() ->
                pwInput.animate().translationX(16f).setDuration(60).withEndAction(() ->
                    pwInput.animate().translationX(0f).setDuration(60).start()).start()).start();
        }
    }

    private void openMeshConfigDialog() {
        ScrollView sv = new ScrollView(this);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setPadding(dp(20), dp(10), dp(20), dp(6));

        EditText etName = addDialogField(box, "网络名称（需与电脑一致）", prefs.networkName(), InputType.TYPE_CLASS_TEXT);
        EditText etSecret = addDialogField(box, "网络密钥", prefs.networkSecret(),
            InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        EditText etPeers = addDialogField(box, "引导节点（逗号分隔）", prefs.bootstrapPeers(),
            InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        EditText etIpv4 = addDialogField(box, "本机虚拟 IPv4（留空自动分配 DHCP）", prefs.virtualIpv4(),
            InputType.TYPE_CLASS_TEXT);
        EditText etPort = addDialogField(box, "电脑默认远控端口", String.valueOf(prefs.desktopPort()),
            InputType.TYPE_CLASS_NUMBER);

        LinearLayout lazyRow = new LinearLayout(this);
        lazyRow.setOrientation(LinearLayout.HORIZONTAL);
        lazyRow.setGravity(Gravity.CENTER_VERTICAL);
        lazyRow.setPadding(0, dp(10), 0, dp(4));
        lazyRow.addView(tk.labelView(this, "按需打洞（省电模式）", 13, tk.label, false),
            new LinearLayout.LayoutParams(0, -2, 1f));
        UiTokens.PillSwitch swLazy = new UiTokens.PillSwitch(this, prefs.lazyP2p(), tk.green, tk.fill);
        lazyRow.addView(swLazy);
        View.OnClickListener toggleLazy = v -> swLazy.setChecked(!swLazy.isChecked());
        lazyRow.setOnClickListener(toggleLazy);
        swLazy.setOnClickListener(toggleLazy);
        box.addView(lazyRow);
        sv.addView(box);

        AlertDialog.Builder b = new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("私人 P2P 网络配置")
            .setView(sv)
            .setPositiveButton("保存并组网", (d, w) -> {
                String name = etName.getText().toString().trim();
                String secret = etSecret.getText().toString().trim();
                if (name.isEmpty() || secret.isEmpty()) {
                    showToast("网络名称和密钥不能为空");
                    return;
                }
                int port = 21180;
                try {
                    port = Integer.parseInt(etPort.getText().toString().trim());
                } catch (NumberFormatException ignored) {}
                prefs.saveMeshConfig(name, secret, etPeers.getText().toString(),
                    etIpv4.getText().toString(), port, swLazy.isChecked());
                showToast("已保存网络配置，正在重新组网…");
                ensureMeshStartedIfConfigured(true);
            })
            .setNegativeButton("取消", null);
        if (prefs.hasMeshCredentials()) {
            b.setNeutralButton("停止组网", (d, w) -> ioPool.execute(() -> {
                NativeMesh.stop();
                NativeMesh.MeshSnapshot after = NativeMesh.snapshot();
                mainHandler.post(() -> {
                    latestMesh = after;
                    renderDevicesTab();
                    refreshSettingsSummary();
                    showToast("已停止私人 P2P 组网");
                });
            }));
        }
        b.show();
    }

    private void openAssistServerDialog() {
        EditText input = styleDialogEditText(new EditText(this), AppPrefs.DEFAULT_ASSIST_SERVER);
        input.setSingleLine(true);
        input.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        input.setText(prefs.assistServer());
        new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("临时协助服务器地址")
            .setView(wrapDialogInput(input))
            .setPositiveButton("保存", (d, w) -> {
                String url = input.getText().toString().trim();
                if (url.isEmpty()) {
                    prefs.setAssistServer(AppPrefs.DEFAULT_ASSIST_SERVER);
                } else if (!ConnectionInvite.validAssistUrl(url)) {
                    showToast("请输入有效的 HTTPS 根地址");
                    return;
                } else {
                    prefs.setAssistServer(url);
                }
                if (assistServerValue != null) assistServerValue.setText(shortHostLabel(prefs.assistServer()));
                showToast("已更新协助服务器地址");
            })
            .setNegativeButton("取消", null)
            .show();
    }

    private void openScaleModeDialog() {
        String[] options = {"完整画面（无裁切）", "铺满屏幕（默认）", "1:1 原画（平移浏览）"};
        new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("默认画面适配")
            .setSingleChoiceItems(options, prefs.scaleMode(), (d, which) -> {
                prefs.setScaleMode(which);
                desktop.setScaleMode(which);
                refreshSettingsSummary();
                d.dismiss();
            })
            .show();
    }

    private void openAppearanceDialog() {
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setPadding(dp(20), dp(12), dp(20), dp(8));

        box.addView(tk.labelView(this, "主题模式", 12.5f, tk.label2, true));
        String[] modeKeys = {"system", "light", "dark"};
        String[] modeLabels = {"跟随系统", "浅色", "深色"};
        final String[] chosenMode = {prefs.themeMode()};
        final String[] chosenAccent = {prefs.accentKey()};

        LinearLayout modeRow = new LinearLayout(this);
        modeRow.setOrientation(LinearLayout.HORIZONTAL);
        TextView[] modeBtns = new TextView[3];
        for (int i = 0; i < 3; i++) {
            final int idx = i;
            TextView b = tk.labelView(this, modeLabels[i], 12.5f, tk.label, true);
            b.setGravity(Gravity.CENTER);
            b.setPadding(dp(8), dp(9), dp(8), dp(9));
            modeBtns[i] = b;
            b.setOnClickListener(v -> {
                chosenMode[0] = modeKeys[idx];
                for (int j = 0; j < 3; j++) {
                    boolean on = j == idx;
                    modeBtns[j].setBackground(tk.rounded(this, on ? tk.accent : tk.fill, 10f, 0, 0));
                    modeBtns[j].setTextColor(on ? Color.WHITE : tk.label);
                }
            });
            boolean on = modeKeys[i].equals(chosenMode[0]);
            b.setBackground(tk.rounded(this, on ? tk.accent : tk.fill, 10f, 0, 0));
            b.setTextColor(on ? Color.WHITE : tk.label);
            LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(0, -2, 1f);
            if (i < 2) lp.setMarginEnd(dp(6));
            modeRow.addView(b, lp);
        }
        LinearLayout.LayoutParams mrLp = new LinearLayout.LayoutParams(-1, -2);
        mrLp.topMargin = dp(8);
        mrLp.bottomMargin = dp(14);
        box.addView(modeRow, mrLp);

        box.addView(tk.labelView(this, "强调色", 12.5f, tk.label2, true));
        String[] accKeys = {"blue", "purple", "pink", "orange", "green", "graphite"};
        int[] accColors = {0xFF007AFF, 0xFFAF52DE, 0xFFFF2D55, 0xFFFF9500, 0xFF34C759, 0xFF8E8E93};
        LinearLayout accRow = new LinearLayout(this);
        accRow.setOrientation(LinearLayout.HORIZONTAL);
        accRow.setGravity(Gravity.CENTER);
        FrameLayout[] dots = new FrameLayout[accKeys.length];
        for (int i = 0; i < accKeys.length; i++) {
            final int idx = i;
            FrameLayout dot = new FrameLayout(this);
            dots[i] = dot;
            boolean on = accKeys[i].equals(chosenAccent[0]);
            dot.setBackground(tk.pill(this, accColors[i], on ? tk.label : 0));
            if (on) {
                dot.addView(UiTokens.iconView(this, "check", 14, Color.WHITE),
                    new FrameLayout.LayoutParams(dp(14), dp(14), Gravity.CENTER));
            }
            dot.setOnClickListener(v -> {
                chosenAccent[0] = accKeys[idx];
                for (int j = 0; j < accKeys.length; j++) {
                    dots[j].removeAllViews();
                    boolean sel = j == idx;
                    dots[j].setBackground(tk.pill(this, accColors[j], sel ? tk.label : 0));
                    if (sel) {
                        dots[j].addView(UiTokens.iconView(this, "check", 14, Color.WHITE),
                            new FrameLayout.LayoutParams(dp(14), dp(14), Gravity.CENTER));
                    }
                }
            });
            LinearLayout.LayoutParams dLp = new LinearLayout.LayoutParams(dp(34), dp(34));
            if (i < accKeys.length - 1) dLp.setMarginEnd(dp(10));
            accRow.addView(dot, dLp);
        }
        LinearLayout.LayoutParams arLp = new LinearLayout.LayoutParams(-1, -2);
        arLp.topMargin = dp(10);
        box.addView(accRow, arLp);

        new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("外观与强调色")
            .setView(box)
            .setPositiveButton("应用", (d, w) -> {
                prefs.setThemeMode(chosenMode[0]);
                prefs.setAccentKey(chosenAccent[0]);
                rebuildUiForThemeChange();
            })
            .setNegativeButton("取消", null)
            .show();
    }

    private void openUpdateMirrorDialog() {
        EditText input = styleDialogEditText(new EditText(this), "留空直连 GitHub，或填 https://镜像前缀/");
        input.setSingleLine(true);
        input.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        input.setText(prefs.updateMirror());
        new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("APK 下载镜像前缀")
            .setView(wrapDialogInput(input))
            .setPositiveButton("保存", (d, w) -> {
                prefs.setUpdateMirror(input.getText().toString().trim());
                showToast("已保存下载镜像设置");
            })
            .setNegativeButton("取消", null)
            .show();
    }

    private void silentCheckUpdateOnce() {
        checkUpdates(true);
    }

    private void checkUpdates(boolean silent) {
        if (checkingUpdate) return;
        checkingUpdate = true;
        if (!silent) showToast("正在检查 GitHub 最新版本…");
        ioPool.execute(() -> {
            try {
                AppUpdate release = AppUpdate.check(prefs.updateMirror());
                long installed = installedVersionCode();
                mainHandler.post(() -> {
                    checkingUpdate = false;
                    if (isFinishing() || isDestroyed()) return;
                    cachedUpdate = release;
                    refreshSettingsSummary();
                    if (!silent) presentUpdateResult(release, installed);
                });
            } catch (IOException | JSONException err) {
                mainHandler.post(() -> {
                    checkingUpdate = false;
                    if (isFinishing() || isDestroyed() || silent) return;
                    if (!getLifecycle().getCurrentState().isAtLeast(Lifecycle.State.RESUMED)) return;
                    new AlertDialog.Builder(this, dialogThemeRes())
                        .setTitle("暂时无法检查更新")
                        .setMessage("请确认手机可访问 GitHub，或直接打开发布页手动查看。")
                        .setPositiveButton("打开发布页", (d, w) -> openWebsite(Uri.parse(AppUpdate.RELEASES)))
                        .setNegativeButton("关闭", null)
                        .show();
                });
            }
        });
    }

    private void presentUpdateResult(AppUpdate release, long installedCode) {
        if (release.versionCode() <= installedCode) {
            showToast("当前已是最新版本 (v" + installedVersionName() + ")");
            return;
        }
        if (release.apk() == null) {
            showToast(release.tag() + " 暂无 Android APK 安装包");
            return;
        }
        if (!getLifecycle().getCurrentState().isAtLeast(Lifecycle.State.RESUMED)) return;
        boolean debug = (getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0;
        StringBuilder body = new StringBuilder();
        body.append(debug
            ? "浏览器将下载官方 APK。若手机提示签名不同，请先卸载测试版后安装。"
            : "浏览器将下载官方 APK，下载完成后点击打开即可覆盖升级。");
        if (release.notes() != null && !release.notes().isEmpty()) {
            String notes = release.notes().length() > 360
                ? release.notes().substring(0, 360) + "…"
                : release.notes();
            body.append("\n\n更新内容：\n").append(notes);
        }
        new AlertDialog.Builder(this, dialogThemeRes())
            .setTitle("发现新版本 " + release.tag())
            .setMessage(body.toString())
            .setPositiveButton("下载 APK", (d, w) -> openWebsite(release.apk()))
            .setNegativeButton("稍后", null)
            .show();
    }

    private void openWebsite(Uri uri) {
        try {
            startActivity(new Intent(Intent.ACTION_VIEW, uri));
        } catch (ActivityNotFoundException err) {
            showToast("当前设备没有可打开链接的浏览器");
        }
    }

    // ───────────────────────── Orientation, Cutout & System Bars ─────────────────────────

    @SuppressLint("SourceLockedOrientationActivity")
    private void applyPortraitLock() {
        setRequestedOrientation(ActivityInfo.SCREEN_ORIENTATION_PORTRAIT);
    }

    @SuppressLint("SourceLockedOrientationActivity")
    private void setRemotePresentation(boolean remote) {
        if (remote == immersive) return;
        immersive = remote;
        setRequestedOrientation(remote
            ? ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            : ActivityInfo.SCREEN_ORIENTATION_PORTRAIT);
        if (Build.VERSION.SDK_INT >= 28) {
            WindowManager.LayoutParams attr = getWindow().getAttributes();
            attr.layoutInDisplayCutoutMode = remote
                ? WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                : WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_DEFAULT;
            getWindow().setAttributes(attr);
        }
        applySystemBars();
        applyStatusBarStyle();
        root.requestApplyInsets();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus) {
            if (immersive) applySystemBars();
            if (active != null && prefs.clipboardSync()) {
                pushLocalClipboardIfChanged();
            }
        }
    }

    @SuppressWarnings("deprecation")
    private void applySystemBars() {
        if (Build.VERSION.SDK_INT >= 30) {
            WindowInsetsController ctrl = getWindow().getInsetsController();
            if (ctrl == null) return;
            if (immersive) {
                ctrl.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                ctrl.hide(WindowInsets.Type.systemBars());
            } else {
                ctrl.show(WindowInsets.Type.systemBars());
            }
        } else {
            getWindow().getDecorView().setSystemUiVisibility(immersive
                ? View.SYSTEM_UI_FLAG_LAYOUT_STABLE | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                : 0);
        }
    }

    @SuppressWarnings("deprecation")
    private void applyStatusBarStyle() {
        getWindow().setStatusBarColor(immersive ? Color.BLACK : tk.bgBase);
        getWindow().setNavigationBarColor(immersive ? Color.BLACK : tk.bgBase);
        if (Build.VERSION.SDK_INT >= 30) {
            WindowInsetsController ctrl = getWindow().getInsetsController();
            if (ctrl != null) {
                int mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                    | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                ctrl.setSystemBarsAppearance((!immersive && !tk.dark) ? mask : 0, mask);
            }
        }
    }

    // ───────────────────────── Small UI & System Helpers ─────────────────────────

    private void addStatusChip(
        LinearLayout parent,
        boolean showDot,
        String text,
        int textColor,
        int bgColor,
        Runnable onClick
    ) {
        LinearLayout chip = new LinearLayout(this);
        chip.setOrientation(LinearLayout.HORIZONTAL);
        chip.setGravity(Gravity.CENTER_VERTICAL);
        chip.setPadding(dp(10), dp(5), dp(10), dp(5));
        chip.setBackground(tk.pill(this, bgColor, bgColor == tk.glassCard ? tk.sep : 0));
        if (showDot) {
            chip.addView(tk.statusDot(this, textColor, 6));
            View sp = new View(this);
            chip.addView(sp, new LinearLayout.LayoutParams(dp(5), dp(1)));
        }
        chip.addView(tk.labelView(this, text, 11.5f, textColor, true));
        if (onClick != null) chip.setOnClickListener(v -> onClick.run());
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-2, -2);
        lp.setMarginEnd(dp(7));
        parent.addView(chip, lp);
    }

    private FrameLayout circleIconBtn(String icon, String desc, int bgColor, int tint, Runnable action) {
        FrameLayout btn = new FrameLayout(this);
        btn.setContentDescription(desc);
        btn.setBackground(tk.pill(this, bgColor, bgColor == tk.glassCard ? tk.sep : 0));
        btn.addView(UiTokens.iconView(this, icon, 17, tint),
            new FrameLayout.LayoutParams(dp(17), dp(17), Gravity.CENTER));
        btn.setOnClickListener(v -> action.run());
        return btn;
    }

    private FrameLayout squareIconBtn(String icon, String desc, Runnable action) {
        FrameLayout btn = new FrameLayout(this);
        btn.setContentDescription(desc);
        btn.setBackground(tk.rounded(this, tk.fill, 11f, 0, 0));
        btn.addView(UiTokens.iconView(this, icon, 16, tk.label),
            new FrameLayout.LayoutParams(dp(16), dp(16), Gravity.CENTER));
        btn.setOnClickListener(v -> action.run());
        return btn;
    }

    private TextView primaryPillBtn(String text, Runnable action) {
        TextView btn = tk.labelView(this, text, 13.5f, Color.WHITE, true);
        btn.setGravity(Gravity.CENTER);
        btn.setBackground(tk.rounded(this, tk.accent, 12f, 0, 0));
        btn.setOnClickListener(v -> action.run());
        return btn;
    }

    private TextView secondaryPillBtn(String text, Runnable action) {
        TextView btn = tk.labelView(this, text, 13, tk.accent, true);
        btn.setGravity(Gravity.CENTER);
        btn.setBackground(tk.rounded(this, tk.accentSoft, 12f, 0, 0));
        btn.setOnClickListener(v -> action.run());
        return btn;
    }

    private EditText makeFormEditText(String hint, int inputType) {
        EditText et = new EditText(this);
        et.setHint(hint);
        et.setHintTextColor(tk.label3);
        et.setTextColor(tk.label);
        et.setTextSize(13.5f);
        et.setSingleLine(true);
        et.setInputType(inputType);
        et.setPadding(dp(12), dp(10), dp(12), dp(10));
        et.setBackground(tk.rounded(this, tk.fill2, 12f, tk.sep, 0.75f));
        return et;
    }

    private EditText styleDialogEditText(EditText et, String hint) {
        et.setHint(hint);
        et.setTextColor(tk.label);
        et.setHintTextColor(tk.label3);
        et.setTextSize(14f);
        return et;
    }

    private EditText addDialogField(LinearLayout parent, String label, String value, int inputType) {
        TextView lbl = tk.labelView(this, label, 11.5f, tk.label2, true);
        lbl.setPadding(0, dp(8), 0, dp(3));
        parent.addView(lbl);
        EditText et = styleDialogEditText(new EditText(this), "");
        et.setSingleLine(true);
        et.setInputType(inputType);
        et.setText(value == null ? "" : value);
        et.setTextSize(13.5f);
        parent.addView(et);
        return et;
    }

    private LinearLayout wrapDialogInput(EditText input) {
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setPadding(dp(20), dp(10), dp(20), dp(4));
        box.addView(input, new LinearLayout.LayoutParams(-1, -2));
        return box;
    }

    private TextView sectionHeader(String title) {
        TextView tv = tk.labelView(this, title, 12, tk.label2, true);
        tv.setPadding(dp(6), dp(14), 0, dp(6));
        return tv;
    }

    private LinearLayout settingsNavRow(
        String icon,
        int topColor,
        int bottomColor,
        TextView titleView,
        TextView subView,
        View trailingView,
        Runnable onClick
    ) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(dp(14), dp(11), dp(14), dp(11));

        row.addView(tk.settingsIconSquare(this, icon, topColor, bottomColor));

        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        col.setPadding(dp(12), 0, dp(8), 0);
        col.addView(titleView);
        if (subView != null) col.addView(subView);
        row.addView(col, new LinearLayout.LayoutParams(0, -2, 1f));

        if (trailingView != null) {
            row.addView(trailingView);
        } else {
            row.addView(UiTokens.iconView(this, "chevR", 14, tk.label3));
        }
        row.setOnClickListener(v -> onClick.run());
        return row;
    }

    private LinearLayout settingsSwitchRow(
        String icon,
        int topColor,
        int bottomColor,
        TextView titleView,
        TextView subView,
        UiTokens.PillSwitch sw,
        Runnable onRowClick,
        Runnable onSwitchClick
    ) {
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        row.setPadding(dp(14), dp(11), dp(14), dp(11));

        row.addView(tk.settingsIconSquare(this, icon, topColor, bottomColor));

        LinearLayout col = new LinearLayout(this);
        col.setOrientation(LinearLayout.VERTICAL);
        col.setPadding(dp(12), 0, dp(8), 0);
        col.addView(titleView);
        if (subView != null) col.addView(subView);
        row.addView(col, new LinearLayout.LayoutParams(0, -2, 1f));

        row.addView(sw);
        sw.setOnClickListener(v -> onSwitchClick.run());
        row.setOnClickListener(v -> {
            if (onRowClick != null) onRowClick.run();
            else onSwitchClick.run();
        });
        return row;
    }

    private View hairlineSep() {
        View v = new View(this);
        v.setBackgroundColor(tk.sep);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-1, Math.max(1, dp(0.6f)));
        lp.setMarginStart(dp(54));
        v.setLayoutParams(lp);
        return v;
    }

    private void copyToLocalClipboard(String text) {
        if (clipboardManager != null && text != null) {
            clipboardManager.setPrimaryClip(ClipData.newPlainText("Lucidesk", text));
        }
    }

    private String readLocalClipboardText() {
        if (clipboardManager == null || !clipboardManager.hasPrimaryClip()) return null;
        ClipData clip = clipboardManager.getPrimaryClip();
        if (clip == null || clip.getItemCount() == 0) return null;
        CharSequence cs = clip.getItemAt(0).coerceToText(this);
        return cs == null ? null : cs.toString();
    }

    private void pushLocalClipboardIfChanged() {
        String current = readLocalClipboardText();
        if (active != null && current != null && !current.isEmpty() && !current.equals(lastRemoteClipboard)) {
            lastRemoteClipboard = current;
            active.setClipboardText(current);
        }
    }

    private void hideSoftKeyboard(View view) {
        if (view == null) return;
        InputMethodManager imm = getSystemService(InputMethodManager.class);
        if (imm != null) imm.hideSoftInputFromWindow(view.getWindowToken(), 0);
    }

    private String queryDisplayName(Uri uri) {
        String fallback = "upload_" + System.currentTimeMillis() + ".bin";
        try (Cursor c = getContentResolver().query(uri, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                String n = c.getString(0);
                if (n != null && !n.trim().isEmpty()) {
                    return n.replaceAll("[/\\\\]", "_");
                }
            }
        } catch (RuntimeException ignored) {}
        return fallback;
    }

    private File uniqueDestinationFile(File dir, String name) {
        String clean = name.replaceAll("[/\\\\]", "_");
        File f = new File(dir, clean);
        if (!f.exists()) return f;
        int dot = clean.lastIndexOf('.');
        String stem = dot > 0 ? clean.substring(0, dot) : clean;
        String ext = dot > 0 ? clean.substring(dot) : "";
        for (int i = 1; i < 1000; i++) {
            File cand = new File(dir, stem + " (" + i + ")" + ext);
            if (!cand.exists()) return cand;
        }
        return new File(dir, System.currentTimeMillis() + "_" + clean);
    }

    private String shortHostLabel(String url) {
        try {
            String host = Uri.parse(url).getHost();
            if (host != null && !host.isEmpty()) return host;
        } catch (RuntimeException ignored) {}
        return url;
    }

    private String scaleModeLabel(int mode) {
        return switch (mode) {
            case AppPrefs.SCALE_FILL -> "铺满屏幕";
            case AppPrefs.SCALE_ONE_TO_ONE -> "1:1 原画";
            default -> "完整画面";
        };
    }

    private String osdSummaryText() {
        String style = prefs.osdStyle() == AppPrefs.OSD_CARD ? "双行卡片" : "单行胶囊";
        return (prefs.osdEnabled() ? "已开启 · " : "已关闭 · ") + style + "（点击切换样式）";
    }

    private String themeModeLabel(String mode) {
        if ("dark".equals(mode)) return "深色";
        if ("light".equals(mode)) return "浅色";
        return "跟随系统";
    }

    private int dialogThemeRes() {
        return tk.dark
            ? android.R.style.Theme_Material_Dialog_Alert
            : android.R.style.Theme_Material_Light_Dialog_Alert;
    }

    @SuppressWarnings("deprecation")
    private long installedVersionCode() {
        try {
            PackageInfo info = getPackageManager().getPackageInfo(getPackageName(), 0);
            return Build.VERSION.SDK_INT >= 28 ? info.getLongVersionCode() : info.versionCode;
        } catch (PackageManager.NameNotFoundException e) {
            return 1L;
        }
    }

    private String installedVersionName() {
        try {
            PackageInfo info = getPackageManager().getPackageInfo(getPackageName(), 0);
            return info.versionName == null ? "0.1.0" : info.versionName;
        } catch (PackageManager.NameNotFoundException e) {
            return "0.1.0";
        }
    }

    private int dp(float v) {
        return UiTokens.dp(this, v);
    }
}
