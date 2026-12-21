package io.github.l1ear.lucidesk;

import android.app.AlertDialog;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.ActivityInfo;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.graphics.Color;
import android.graphics.Insets;
import android.graphics.Rect;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.text.InputFilter;
import android.text.InputType;
import android.util.DisplayMetrics;
import android.view.Gravity;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;
import android.widget.Button;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.RadioButton;
import android.widget.RadioGroup;
import android.widget.ScrollView;
import android.widget.TextView;

import androidx.activity.result.ActivityResultLauncher;
import androidx.fragment.app.FragmentActivity;
import androidx.lifecycle.Lifecycle;

import com.journeyapps.barcodescanner.ScanContract;
import com.journeyapps.barcodescanner.ScanOptions;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.IOException;
import java.util.Map;

public final class MainActivity extends FragmentActivity implements NativeSession.Listener {
    private static final int BACKGROUND = 0xfff2f5f8;
    private static final int TEXT = 0xff142638;
    private static final int MUTED_TEXT = 0xff426078;

    private record Shortcut(String label, String key, int modifiers) {}
    private static final Shortcut[] SHORTCUTS = {
        new Shortcut("Enter", "enter", 0),
        new Shortcut("退格", "backspace", 0),
        new Shortcut("Tab", "tab", 0),
        new Shortcut("Esc", "escape", 0),
        new Shortcut("Delete", "delete", 0),
        new Shortcut("←", "left", 0),
        new Shortcut("→", "right", 0),
        new Shortcut("↑", "up", 0),
        new Shortcut("↓", "down", 0),
        new Shortcut("Ctrl+A", "a", NativeSession.CTRL),
        new Shortcut("Ctrl+C", "c", NativeSession.CTRL),
        new Shortcut("Ctrl+V", "v", NativeSession.CTRL),
        new Shortcut("Ctrl+S", "s", NativeSession.CTRL),
        new Shortcut("Alt+Tab", "tab", NativeSession.ALT),
        new Shortcut("Win+D", "d", NativeSession.META),
    };

    private static final int MODE_LAN = 0;
    private static final int MODE_EXT_DISPLAY = 1;
    private static final int MODE_RELAY = 2;

    private LinearLayout root;
    private ScrollView form;
    private RadioButton directChoice;
    private RadioButton extDisplayChoice;
    private RadioButton relayChoice;
    private EditText address;
    private EditText credential;
    private TextView hint;
    private TextView status;
    private Button scan;
    private Button update;
    private Button connect;
    private Button cancel;
    private FrameLayout remoteStage;
    private LinearLayout toolbar;
    private Button tools;
    private Button touchToggle;
    private Button fit;
    private TextView remoteStatus;
    private RemoteView desktop;
    private NativeSession active;
    private SharedPreferences preferences;
    private SharedPreferences bindings;
    private LinearLayout boundDesktops;
    private int selectedMode;
    private boolean activeExtendedDisplay;
    private boolean immersive;
    private final ActivityResultLauncher<ScanOptions> scanner =
        registerForActivityResult(new ScanContract(), result -> connectScanned(result.getContents()));

    @Override
    public void onCreate(Bundle savedState) {
        super.onCreate(savedState);
        preferences = getSharedPreferences("connection", MODE_PRIVATE);
        bindings = getSharedPreferences("bound_desktops", MODE_PRIVATE);
        root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(BACKGROUND);
        root.setOnApplyWindowInsetsListener((view, windowInsets) -> {
            if (immersive) {
                view.setPadding(0, 0, 0, 0);
            } else if (Build.VERSION.SDK_INT >= 30) {
                Insets insets = windowInsets.getInsets(
                    WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout()
                );
                view.setPadding(insets.left, insets.top, insets.right, insets.bottom);
            } else {
                view.setPadding(
                    windowInsets.getSystemWindowInsetLeft(), windowInsets.getSystemWindowInsetTop(),
                    windowInsets.getSystemWindowInsetRight(), windowInsets.getSystemWindowInsetBottom()
                );
            }
            return windowInsets;
        });

        status = text("", 14, MUTED_TEXT);
        status.setPadding(dp(16), dp(8), dp(16), dp(8));
        status.setAccessibilityLiveRegion(View.ACCESSIBILITY_LIVE_REGION_POLITE);
        status.setVisibility(View.GONE);
        root.addView(status);
        addConnectionForm();

        addRemoteStage();

        setContentView(root);
        root.requestApplyInsets();
    }

    private void addConnectionForm() {
        form = new ScrollView(this);
        form.setFillViewport(true);
        LinearLayout fields = new LinearLayout(this);
        fields.setOrientation(LinearLayout.VERTICAL);
        fields.setPadding(dp(24), dp(20), dp(24), dp(24));

        TextView title = text("Lucidesk", 30, TEXT);
        title.setGravity(Gravity.START);
        title.setTypeface(android.graphics.Typeface.DEFAULT_BOLD);
        fields.addView(title);

        scan = new Button(this);
        scan.setText("扫码连接");
        scan.setOnClickListener(view -> scanConnection());
        fields.addView(scan);
        fields.addView(text("用 App 扫描电脑「手机远控 / 副屏」里的连接码，支持远程控制或无线扩展副屏。", 14, MUTED_TEXT));

        boundDesktops = new LinearLayout(this);
        boundDesktops.setOrientation(LinearLayout.VERTICAL);
        fields.addView(boundDesktops);
        renderBoundDesktops();

        LinearLayout actions = new LinearLayout(this);
        Button manual = new Button(this);
        manual.setText("手动输入");
        actions.addView(manual, new LinearLayout.LayoutParams(0, -2, 1));
        update = new Button(this);
        update.setText("检查更新");
        update.setOnClickListener(view -> checkUpdates());
        actions.addView(update, new LinearLayout.LayoutParams(0, -2, 1));
        fields.addView(actions);

        cancel = new Button(this);
        cancel.setText("取消连接");
        cancel.setOnClickListener(view -> disconnect("已取消连接"));
        cancel.setVisibility(View.GONE);
        fields.addView(cancel);

        LinearLayout manualFields = new LinearLayout(this);
        manualFields.setOrientation(LinearLayout.VERTICAL);
        manualFields.setVisibility(View.GONE);
        fields.addView(manualFields);
        manual.setOnClickListener(view -> {
            boolean opening = manualFields.getVisibility() == View.GONE;
            manualFields.setVisibility(opening ? View.VISIBLE : View.GONE);
            manual.setText(opening ? "收起手动输入" : "手动输入");
        });

        RadioGroup modes = new RadioGroup(this);
        modes.setOrientation(RadioGroup.HORIZONTAL);
        directChoice = new RadioButton(this);
        directChoice.setId(View.generateViewId());
        directChoice.setText("局域网远控");
        modes.addView(directChoice);
        extDisplayChoice = new RadioButton(this);
        extDisplayChoice.setId(View.generateViewId());
        extDisplayChoice.setText("扩展副屏");
        modes.addView(extDisplayChoice);
        relayChoice = new RadioButton(this);
        relayChoice.setId(View.generateViewId());
        relayChoice.setText("临时协助");
        modes.addView(relayChoice);
        manualFields.addView(modes);

        address = new EditText(this);
        address.setSingleLine();
        address.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        manualFields.addView(address);

        credential = new EditText(this);
        credential.setSingleLine();
        credential.setSaveEnabled(false);
        credential.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        manualFields.addView(credential);

        hint = text("", 14, MUTED_TEXT);
        hint.setPadding(0, dp(8), 0, dp(10));
        manualFields.addView(hint);

        connect = new Button(this);
        connect.setText("连接");
        connect.setOnClickListener(view -> startConnection(
            selectedMode == MODE_RELAY,
            selectedMode == MODE_EXT_DISPLAY,
            address.getText().toString().trim(),
            credential.getText().toString().trim()
        ));
        manualFields.addView(connect);

        int savedMode = preferences.getInt("mode", preferences.getBoolean("relay", false) ? MODE_RELAY : MODE_LAN);
        int checkedId = savedMode == MODE_RELAY
            ? relayChoice.getId()
            : (savedMode == MODE_EXT_DISPLAY ? extDisplayChoice.getId() : directChoice.getId());
        modes.check(checkedId);
        changeMode(savedMode);
        modes.setOnCheckedChangeListener((group, id) -> {
            if (id == relayChoice.getId()) changeMode(MODE_RELAY);
            else if (id == extDisplayChoice.getId()) changeMode(MODE_EXT_DISPLAY);
            else changeMode(MODE_LAN);
        });
        form.addView(fields);
        root.addView(form, new LinearLayout.LayoutParams(-1, 0, 1));
    }

    private void addRemoteStage() {
        remoteStage = new FrameLayout(this);
        remoteStage.setVisibility(View.GONE);
        root.addView(remoteStage, new LinearLayout.LayoutParams(-1, 0, 1));

        desktop = new RemoteView(this);
        remoteStage.addView(desktop, new FrameLayout.LayoutParams(-1, -1));

        remoteStatus = text("", 14, Color.WHITE);
        remoteStatus.setPadding(dp(12), dp(6), dp(12), dp(6));
        remoteStatus.setBackgroundColor(0xc0000000);
        remoteStage.addView(remoteStatus, new FrameLayout.LayoutParams(-2, -2, Gravity.CENTER));

        LinearLayout controls = new LinearLayout(this);
        controls.setOrientation(LinearLayout.VERTICAL);
        controls.setGravity(Gravity.END);
        FrameLayout.LayoutParams position = new FrameLayout.LayoutParams(-2, -2, Gravity.TOP | Gravity.END);
        remoteStage.addView(controls, position);
        controls.setOnApplyWindowInsetsListener((view, insets) -> {
            int top = 0;
            int right = 0;
            if (Build.VERSION.SDK_INT >= 28 && insets.getDisplayCutout() != null) {
                top = insets.getDisplayCutout().getSafeInsetTop();
                right = insets.getDisplayCutout().getSafeInsetRight();
            }
            view.setPadding(dp(6), dp(6) + top, dp(6) + right, dp(6));
            return insets;
        });
        tools = new Button(this);
        tools.setText("工具");
        controls.addView(tools);
        toolbar = new LinearLayout(this);
        toolbar.setVisibility(View.GONE);
        controls.addView(toolbar);
        tools.setOnClickListener(view -> {
            boolean opening = toolbar.getVisibility() == View.GONE;
            toolbar.setVisibility(opening ? View.VISIBLE : View.GONE);
            tools.setText(opening ? "收起工具" : "工具");
        });
        addControl("键盘", this::openKeyboard);
        addControl("快捷键", this::openShortcuts);
        touchToggle = new Button(this);
        touchToggle.setText("触控: 开");
        toolbar.addView(touchToggle);
        touchToggle.setOnClickListener(view ->
            touchToggle.setText(desktop.toggleTouchInput() ? "触控: 开" : "仅显示")
        );
        fit = new Button(this);
        fit.setText("完整画面");
        toolbar.addView(fit);
        fit.setOnClickListener(view -> fit.setText(desktop.toggleFill() ? "完整画面" : "铺满屏幕"));
        addControl("断开", () -> disconnect("已断开连接"));
    }

    private void changeMode(int mode) {
        selectedMode = mode;
        boolean relay = mode == MODE_RELAY;
        boolean ext = mode == MODE_EXT_DISPLAY;
        address.setHint(relay ? "协助服务器 HTTPS 地址" : "电脑 IPv4 地址或 IPv4:端口");
        address.setText(preferences.getString(relay ? "server" : "address", ""));
        credential.setText("");
        credential.setHint(relay ? "8 位远控码" : (ext ? "扩展副屏配对码" : "桌面配对码"));
        credential.setInputType(relay
            ? InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_VARIATION_PASSWORD
            : InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        credential.setFilters(new InputFilter[] {new InputFilter.LengthFilter(relay ? 8 : 256)});
        hint.setText(relay
            ? "电脑生成远控码后，请电脑端确认本次请求。两端使用同一台协助服务器。"
            : (ext
                ? "打开电脑「手机远控 / 副屏」，点击「开启手机扩展副屏」后扫码或展开「手动输入」。"
                : "打开电脑「手机远控 / 副屏」，生成局域网连接码后扫码或展开「手动输入」。"));
    }

    private void scanConnection() {
        if (active != null) return;
        if (!getPackageManager().hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)) {
            setStatus("设备没有可用摄像头，请使用手动输入");
            return;
        }
        scanner.launch(new ScanOptions()
            .setCaptureActivity(PortraitScannerActivity.class)
            .setDesiredBarcodeFormats(ScanOptions.QR_CODE)
            // Use the portrait direction declared by the scanner activity.
            .setOrientationLocked(false)
            .setBeepEnabled(false)
            .setBarcodeImageEnabled(false));
    }

    private void renderBoundDesktops() {
        boundDesktops.removeAllViews();
        Map<String, ?> entries = bindings.getAll();
        if (entries.isEmpty()) return;
        boundDesktops.addView(text("已绑定电脑", 17, TEXT));
        entries.keySet().stream().sorted().forEach(fingerprint -> {
            if (!(entries.get(fingerprint) instanceof String saved)) return;
            final String name;
            try {
                name = new JSONObject(saved).getJSONObject("desktop").optString("name", "电脑");
            } catch (JSONException error) {
                return;
            }
            LinearLayout row = new LinearLayout(this);
            Button open = new Button(this);
            open.setText(name.trim().isEmpty() ? "连接电脑" : name);
            open.setEnabled(active == null);
            open.setOnClickListener(view -> startSession(NativeSession.MOBILE_SAVED, saved, ""));
            row.addView(open, new LinearLayout.LayoutParams(0, -2, 1));

            Button remove = new Button(this);
            remove.setText("移除");
            remove.setContentDescription("从本机移除 " + name);
            remove.setEnabled(active == null);
            remove.setOnClickListener(view -> {
                bindings.edit().remove(fingerprint).apply();
                renderBoundDesktops();
            });
            row.addView(remove);
            boundDesktops.addView(row);
        });
    }

    private void connectScanned(String value) {
        if (value == null || active != null) return;
        if (value.startsWith("lucidesk://mobile/v1#")) {
            startSession(NativeSession.MOBILE_PAIR, value, Build.MODEL);
            return;
        }
        final ConnectionInvite invitation;
        try {
            invitation = ConnectionInvite.parse(value);
        } catch (IllegalArgumentException error) {
            setStatus("请扫描电脑「手机远控 / 副屏」里生成的连接二维码");
            return;
        }
        if (invitation.relay()) {
            relayChoice.setChecked(true);
        } else if (invitation.extendedDisplay()) {
            extDisplayChoice.setChecked(true);
        } else {
            directChoice.setChecked(true);
        }
        address.setText(invitation.address());
        startConnection(invitation.relay(), invitation.extendedDisplay(), invitation.address(), invitation.code());
    }

    private void checkUpdates() {
        update.setEnabled(false);
        setStatus("正在检查更新…");
        new Thread(() -> {
            try {
                AppUpdate release = AppUpdate.check();
                PackageInfo installed = getPackageManager().getPackageInfo(getPackageName(), 0);
                long installedCode = Build.VERSION.SDK_INT >= 28 ? installed.getLongVersionCode() : installed.versionCode;
                runOnUiThread(() -> showUpdate(release, installedCode));
            } catch (IOException | JSONException | PackageManager.NameNotFoundException error) {
                runOnUiThread(() -> {
                    if (isFinishing() || isDestroyed()) return;
                    update.setEnabled(true);
                    if (active != null) return;
                    setStatus("暂时无法检查更新");
                    if (!getLifecycle().getCurrentState().isAtLeast(Lifecycle.State.RESUMED)) return;
                    new AlertDialog.Builder(this)
                        .setMessage("请检查手机能否访问 GitHub，也可以直接打开发布页查看。")
                        .setPositiveButton("打开发布页", (dialog, which) -> openWebsite(Uri.parse(AppUpdate.RELEASES)))
                        .setNegativeButton("关闭", null)
                        .show();
                });
            }
        }, "lucidesk-update-check").start();
    }

    private void showUpdate(AppUpdate release, long installedCode) {
        if (isFinishing() || isDestroyed()) return;
        update.setEnabled(true);
        if (active != null) return;
        if (release.versionCode() <= installedCode) {
            setStatus("当前已是最新版本");
        } else if (release.apk() == null) {
            setStatus(release.tag() + " 暂无 Android 安装包");
        } else {
            boolean debug = (getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0;
            setStatus("发现新版本 " + release.tag());
            if (!getLifecycle().getCurrentState().isAtLeast(Lifecycle.State.RESUMED)) return;
            new AlertDialog.Builder(this)
                .setTitle("更新到 " + release.tag())
                .setMessage(debug
                    ? "浏览器将下载官方 APK。若手机提示签名不同，请卸载测试版后安装。"
                    : "浏览器将下载官方 APK。下载完成后，打开 APK 并确认安装。")
                .setPositiveButton("下载 APK", (dialog, which) -> openWebsite(release.apk()))
                .setNegativeButton("取消", null)
                .show();
        }
    }

    private void openWebsite(Uri uri) {
        try {
            startActivity(new Intent(Intent.ACTION_VIEW, uri));
        } catch (ActivityNotFoundException error) {
            setStatus("当前设备没有可打开下载链接的浏览器");
        }
    }

    private int[] computeExtendedDisplayMetrics() {
        int w;
        int h;
        if (Build.VERSION.SDK_INT >= 30) {
            Rect bounds = getWindowManager().getMaximumWindowMetrics().getBounds();
            w = bounds.width();
            h = bounds.height();
        } else {
            DisplayMetrics dm = getResources().getDisplayMetrics();
            w = dm.widthPixels;
            h = dm.heightPixels;
        }
        int longSide = Math.max(w, h);
        int shortSide = Math.min(w, h);
        if (longSide <= 0 || shortSide <= 0) {
            return new int[] {1920, 1080, 125};
        }
        double scale = Math.min(1.0, Math.min(2560.0 / longSide, 1600.0 / shortSide));
        int targetW = Math.max(640, ((int) Math.round(longSide * scale)) & ~1);
        int targetH = Math.max(480, ((int) Math.round(shortSide * scale)) & ~1);
        int dpiScale = targetW >= 2000 ? 150 : (targetW >= 1600 ? 125 : 100);
        return new int[] {targetW, targetH, dpiScale};
    }

    private void startConnection(boolean relay, boolean extendedDisplay, String endpoint, String code) {
        if (active != null) return;
        if (endpoint.isEmpty() || code.isEmpty()) {
            setStatus("请输入地址和配对凭据");
            return;
        }
        getSystemService(InputMethodManager.class).hideSoftInputFromWindow(credential.getWindowToken(), 0);
        int modeValue = relay ? MODE_RELAY : (extendedDisplay ? MODE_EXT_DISPLAY : MODE_LAN);
        preferences.edit()
            .putBoolean("relay", relay)
            .putInt("mode", modeValue)
            .putString(relay ? "server" : "address", endpoint)
            .apply();
        startSession(relay ? NativeSession.LEGACY_RELAY : NativeSession.DIRECT, endpoint, code, extendedDisplay && !relay);
        credential.setText("");
    }

    private void startSession(int mode, String endpoint, String code) {
        startSession(mode, endpoint, code, false);
    }

    private void startSession(int mode, String endpoint, String code, boolean extendedDisplay) {
        if (active != null) return;
        try {
            NativeSession session = new NativeSession(this);
            active = session;
            activeExtendedDisplay = extendedDisplay && mode == NativeSession.DIRECT;
            desktop.setSession(session);
            setConnecting(true);
            setStatus(activeExtendedDisplay ? "正在创建无线扩展副屏并连接…" : "正在连接…");
            int[] metrics = activeExtendedDisplay ? computeExtendedDisplayMetrics() : new int[] {0, 0, 100};
            session.start(mode, endpoint, code, activeExtendedDisplay, metrics[0], metrics[1], metrics[2]);
        } catch (RuntimeException | LinkageError error) {
            disconnect(error.getMessage() == null ? "无法启动远控连接" : error.getMessage());
        }
    }

    private void setConnecting(boolean connecting) {
        directChoice.setEnabled(!connecting);
        extDisplayChoice.setEnabled(!connecting);
        relayChoice.setEnabled(!connecting);
        address.setEnabled(!connecting);
        credential.setEnabled(!connecting);
        scan.setEnabled(!connecting);
        connect.setEnabled(!connecting);
        cancel.setVisibility(connecting ? View.VISIBLE : View.GONE);
        renderBoundDesktops();
    }

    @Override
    public void onStatus(long id, int state, String message) {
        runOnUiThread(() -> {
            if (active == null || active.id != id) return;
            switch (state) {
                case NativeSession.WAITING_APPROVAL -> setStatus(message);
                case NativeSession.CONNECTED -> {
                    setStatus("");
                    form.setVisibility(View.GONE);
                    if (activeExtendedDisplay) {
                        desktop.setFill(false);
                        fit.setText("铺满屏幕");
                        remoteStatus.setText(message + " · 扩展副屏等待画面");
                    } else {
                        remoteStatus.setText(message + " · 等待画面");
                    }
                    touchToggle.setText("触控: 开");
                    remoteStatus.setVisibility(desktop.hasFrame() ? View.GONE : View.VISIBLE);
                    remoteStage.setVisibility(View.VISIBLE);
                    desktop.setKeepScreenOn(true);
                    setRemotePresentation(true);
                }
                case NativeSession.CLOSED -> disconnect(message.isEmpty() ? "已断开连接" : message);
            }
        });
    }

    @Override
    public boolean onBound(String fingerprint, String savedDesktop) {
        boolean stored = bindings.edit().putString(fingerprint, savedDesktop).commit();
        if (stored) runOnUiThread(this::renderBoundDesktops);
        return stored;
    }

    @Override
    public void onFrame(long id, int width, int height, int[] regions, int[] colors) {
        if (desktop.applyFrame(id, width, height, regions, colors)) {
            runOnUiThread(() -> {
                if (active != null && active.id == id) {
                    remoteStatus.setVisibility(View.GONE);
                }
            });
        }
    }

    private void openKeyboard() {
        NativeSession session = active;
        if (session == null || !desktop.hasFrame()) return;
        LinearLayout content = new LinearLayout(this);
        content.setPadding(dp(20), dp(6), dp(20), 0);
        EditText input = new EditText(this);
        input.setFilters(new InputFilter[] {new InputFilter.LengthFilter(512)});
        input.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE);
        input.setImeOptions(android.view.inputmethod.EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING);
        input.setHint("输入要发送到电脑的文字");
        content.addView(input, new LinearLayout.LayoutParams(-1, -2));
        AlertDialog dialog = new AlertDialog.Builder(this)
            .setTitle("发送文字")
            .setView(content)
            .setNegativeButton("取消", null)
            .setPositiveButton("发送", (window, choice) -> {
                if (active == session) session.type(input.getText().toString());
            })
            .create();
        input.requestFocus();
        dialog.getWindow().setSoftInputMode(android.view.WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE);
        dialog.show();
    }

    private void openShortcuts() {
        NativeSession session = active;
        if (session == null || !desktop.hasFrame()) return;
        String[] labels = new String[SHORTCUTS.length];
        for (int index = 0; index < labels.length; index++) labels[index] = SHORTCUTS[index].label;
        new AlertDialog.Builder(this)
            .setTitle("快捷键")
            .setItems(labels, (dialog, selected) -> {
                if (active == session) {
                    Shortcut shortcut = SHORTCUTS[selected];
                    session.key(shortcut.key, shortcut.modifiers);
                }
            })
            .show();
    }

    private void disconnect(String message) {
        NativeSession previous = active;
        active = null;
        activeExtendedDisplay = false;
        if (previous != null) previous.close();
        desktop.setSession(null);
        desktop.setKeepScreenOn(false);
        remoteStage.setVisibility(View.GONE);
        toolbar.setVisibility(View.GONE);
        tools.setText("工具");
        touchToggle.setText("触控: 开");
        fit.setText("完整画面");
        form.setVisibility(View.VISIBLE);
        setRemotePresentation(false);
        setConnecting(false);
        setStatus(message);
    }

    @Override
    protected void onStop() {
        if (active != null) disconnect("应用转入后台，连接已结束");
        super.onStop();
    }

    private void setRemotePresentation(boolean remote) {
        if (remote == immersive) return;
        immersive = remote;
        setRequestedOrientation(remote
            ? ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            : ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED);
        if (Build.VERSION.SDK_INT >= 28) {
            WindowManager.LayoutParams attributes = getWindow().getAttributes();
            attributes.layoutInDisplayCutoutMode = remote
                ? WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                : WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_DEFAULT;
            getWindow().setAttributes(attributes);
        }
        applySystemBars();
        root.requestApplyInsets();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (hasFocus && immersive) applySystemBars();
    }

    private void applySystemBars() {
        if (Build.VERSION.SDK_INT >= 30) {
            WindowInsetsController controller = getWindow().getInsetsController();
            if (controller == null) return;
            if (immersive) {
                controller.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                controller.hide(WindowInsets.Type.systemBars());
            } else {
                controller.show(WindowInsets.Type.systemBars());
            }
        } else {
            getWindow().getDecorView().setSystemUiVisibility(immersive
                ? View.SYSTEM_UI_FLAG_LAYOUT_STABLE | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_FULLSCREEN
                    | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                : 0);
        }
    }

    private void setStatus(String message) {
        status.setText(message);
        status.setVisibility(message == null || message.isEmpty() ? View.GONE : View.VISIBLE);
    }

    private TextView text(String value, int size, int color) {
        TextView view = new TextView(this);
        view.setText(value);
        view.setTextSize(size);
        view.setTextColor(color);
        return view;
    }

    private void addControl(String label, Runnable action) {
        Button button = new Button(this);
        button.setText(label);
        button.setOnClickListener(view -> action.run());
        toolbar.addView(button, new LinearLayout.LayoutParams(-2, -2));
    }

    private int dp(int value) {
        return Math.round(getResources().getDisplayMetrics().density * value);
    }
}
