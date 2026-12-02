package io.github.l1ear.lucidesk;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.SharedPreferences;
import android.graphics.Color;
import android.graphics.Insets;
import android.os.Build;
import android.os.Bundle;
import android.text.InputFilter;
import android.text.InputType;
import android.view.Gravity;
import android.view.View;
import android.view.WindowInsets;
import android.view.inputmethod.InputMethodManager;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.RadioButton;
import android.widget.RadioGroup;
import android.widget.ScrollView;
import android.widget.TextView;

public final class MainActivity extends Activity implements NativeSession.Listener {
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

    private LinearLayout root;
    private ScrollView form;
    private RadioButton directChoice;
    private RadioButton relayChoice;
    private EditText address;
    private EditText credential;
    private TextView hint;
    private TextView status;
    private Button connect;
    private LinearLayout toolbar;
    private RemoteView desktop;
    private NativeSession active;
    private SharedPreferences preferences;
    private String connectedHost;
    private boolean showingRelay;

    @Override
    public void onCreate(Bundle savedState) {
        super.onCreate(savedState);
        preferences = getSharedPreferences("connection", MODE_PRIVATE);
        root = new LinearLayout(this);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setBackgroundColor(BACKGROUND);
        root.setOnApplyWindowInsetsListener((view, windowInsets) -> {
            if (Build.VERSION.SDK_INT >= 30) {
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

        desktop = new RemoteView(this);
        desktop.setVisibility(View.GONE);
        root.addView(desktop, new LinearLayout.LayoutParams(-1, 0, 1));

        toolbar = new LinearLayout(this);
        toolbar.setPadding(dp(4), dp(2), dp(4), dp(2));
        addControl("键盘", this::openKeyboard);
        addControl("快捷键", this::openShortcuts);
        addControl("适应", desktop::fit);
        addControl("断开", () -> disconnect("已断开连接"));
        toolbar.setVisibility(View.GONE);
        root.addView(toolbar);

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

        RadioGroup modes = new RadioGroup(this);
        modes.setOrientation(RadioGroup.HORIZONTAL);
        directChoice = new RadioButton(this);
        directChoice.setId(View.generateViewId());
        directChoice.setText("局域网配对");
        modes.addView(directChoice);
        relayChoice = new RadioButton(this);
        relayChoice.setId(View.generateViewId());
        relayChoice.setText("临时协助");
        modes.addView(relayChoice);
        fields.addView(modes);

        address = new EditText(this);
        address.setSingleLine();
        address.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI);
        fields.addView(address);

        credential = new EditText(this);
        credential.setSingleLine();
        credential.setSaveEnabled(false);
        credential.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        fields.addView(credential);

        hint = text("", 14, MUTED_TEXT);
        hint.setPadding(0, dp(8), 0, dp(10));
        fields.addView(hint);

        connect = new Button(this);
        connect.setText("连接");
        connect.setOnClickListener(view -> {
            if (active == null) startConnection();
            else disconnect("已取消连接");
        });
        fields.addView(connect);

        boolean relay = preferences.getBoolean("relay", false);
        modes.check(relay ? relayChoice.getId() : directChoice.getId());
        changeMode(relay);
        modes.setOnCheckedChangeListener((group, checkedId) -> changeMode(checkedId == relayChoice.getId()));
        form.addView(fields);
        root.addView(form, new LinearLayout.LayoutParams(-1, 0, 1));
    }

    private void changeMode(boolean relay) {
        showingRelay = relay;
        address.setHint(relay ? "协助服务器 HTTPS 地址" : "电脑 IPv4 地址或 IPv4:端口");
        address.setText(preferences.getString(relay ? "server" : "address", ""));
        credential.setText("");
        credential.setHint(relay ? "8 位远控码" : "桌面配对码");
        credential.setInputType(relay
            ? InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_VARIATION_PASSWORD
            : InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        credential.setFilters(new InputFilter[] {new InputFilter.LengthFilter(relay ? 8 : 256)});
        hint.setText(relay
            ? "电脑生成远控码后，请电脑端确认本次请求。两端使用同一台协助服务器。"
            : "输入电脑使用 desktop-host 启动时显示的配对码。");
    }

    private void startConnection() {
        String endpoint = address.getText().toString().trim();
        String code = credential.getText().toString().trim();
        if (endpoint.isEmpty() || code.isEmpty()) {
            setStatus("请输入地址和配对凭据");
            return;
        }
        getSystemService(InputMethodManager.class).hideSoftInputFromWindow(credential.getWindowToken(), 0);
        preferences.edit().putBoolean("relay", showingRelay)
            .putString(showingRelay ? "server" : "address", endpoint).apply();
        try {
            NativeSession session = new NativeSession(this);
            active = session;
            desktop.setSession(session);
            setConnecting(true);
            setStatus("正在连接…");
            session.start(showingRelay, endpoint, code);
            credential.setText("");
        } catch (RuntimeException | LinkageError error) {
            disconnect(error.getMessage() == null ? "无法启动远控连接" : error.getMessage());
        }
    }

    private void setConnecting(boolean connecting) {
        directChoice.setEnabled(!connecting);
        relayChoice.setEnabled(!connecting);
        address.setEnabled(!connecting);
        credential.setEnabled(!connecting);
        connect.setText(connecting ? "取消" : "连接");
    }

    @Override
    public void onStatus(long id, int state, String message) {
        runOnUiThread(() -> {
            if (active == null || active.id != id) return;
            switch (state) {
                case NativeSession.WAITING_APPROVAL -> setStatus(message);
                case NativeSession.CONNECTED -> {
                    connectedHost = message;
                    setStatus(message + " · 等待画面");
                    form.setVisibility(View.GONE);
                    desktop.setVisibility(View.VISIBLE);
                    desktop.setKeepScreenOn(true);
                    toolbar.setVisibility(View.VISIBLE);
                }
                case NativeSession.CLOSED -> disconnect(message.isEmpty() ? "已断开连接" : message);
            }
        });
    }

    @Override
    public void onFrame(long id, int width, int height, int[] regions, int[] colors) {
        if (desktop.applyFrame(id, width, height, regions, colors)) {
            runOnUiThread(() -> {
                if (active != null && active.id == id) {
                    setStatus(connectedHost);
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
        if (previous != null) previous.close();
        desktop.setSession(null);
        desktop.setKeepScreenOn(false);
        desktop.setVisibility(View.GONE);
        toolbar.setVisibility(View.GONE);
        form.setVisibility(View.VISIBLE);
        setConnecting(false);
        setStatus(message);
    }

    @Override
    protected void onStop() {
        if (active != null) disconnect("应用转入后台，连接已结束");
        super.onStop();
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
        toolbar.addView(button, new LinearLayout.LayoutParams(0, -2, 1));
    }

    private int dp(int value) {
        return Math.round(getResources().getDisplayMetrics().density * value);
    }
}
