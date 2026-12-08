package io.github.l1ear.lucidesk;

import android.content.Context;
import android.content.SharedPreferences;
import android.os.Build;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.List;

/** Persistent preferences for Lucidesk Android full controller (no host/controlled settings). */
final class AppPrefs {
    static final int SCALE_FIT = 0;
    static final int SCALE_FILL = 1;
    static final int SCALE_ONE_TO_ONE = 2;

    static final int OSD_PILL = 0;
    static final int OSD_CARD = 1;

    static final int COLOR_YUV420 = 0;
    static final int COLOR_HYBRID_444 = 1;
    static final int COLOR_PURE_444 = 2;

    static final String DEFAULT_BOOTSTRAP = "tcp://dreamlife.indevs.in:11010";
    static final String DEFAULT_ASSIST_SERVER = "https://assist.lucidesk.app";

    record SavedDevice(
        String hostname,
        String virtualIpv4,
        String osHint,
        String fingerprint,
        long lastSeenMs
    ) {}

    record RecentManual(
        String label,
        boolean relay,
        String address,
        long timestampMs
    ) {}

    private final SharedPreferences sp;

    AppPrefs(Context ctx) {
        this.sp = ctx.getSharedPreferences("lucidesk_mobile_v2", Context.MODE_PRIVATE);
        migrateLegacy(ctx);
    }

    private void migrateLegacy(Context ctx) {
        if (sp.getBoolean("migrated_v1", false)) return;
        SharedPreferences legacy = ctx.getSharedPreferences("connection", Context.MODE_PRIVATE);
        String oldServer = legacy.getString("server", "");
        String oldAddr = legacy.getString("address", "");
        SharedPreferences.Editor ed = sp.edit().putBoolean("migrated_v1", true);
        if (oldServer != null && !oldServer.isEmpty() && sp.getString("assist_server", "").isEmpty()) {
            ed.putString("assist_server", oldServer);
        }
        if (oldAddr != null && !oldAddr.isEmpty() && sp.getString("lan_address", "").isEmpty()) {
            ed.putString("lan_address", oldAddr);
        }
        ed.apply();
    }

    String networkName() { return sp.getString("mesh_name", ""); }
    String networkSecret() { return sp.getString("mesh_secret", ""); }
    String bootstrapPeers() { return sp.getString("mesh_peers", DEFAULT_BOOTSTRAP); }
    String virtualIpv4() { return sp.getString("mesh_ipv4", ""); }
    int desktopPort() { return sp.getInt("desktop_port", 21180); }
    boolean lazyP2p() { return sp.getBoolean("mesh_lazy_p2p", true); }

    boolean hasMeshCredentials() {
        return !networkName().trim().isEmpty() && !networkSecret().trim().isEmpty();
    }

    String deviceHostname() {
        String custom = sp.getString("device_hostname", "").trim();
        if (!custom.isEmpty()) return custom;
        String model = Build.MODEL == null ? "Android" : Build.MODEL.trim().replaceAll("[^A-Za-z0-9_-]", "-");
        return model.isEmpty() ? "Lucidesk-Android" : model;
    }

    void saveMeshConfig(String name, String secret, String peers, String ipv4, int port, boolean lazy) {
        String cleanPeers = (peers == null || peers.trim().isEmpty()) ? DEFAULT_BOOTSTRAP : peers.trim();
        sp.edit()
            .putString("mesh_name", name == null ? "" : name.trim())
            .putString("mesh_secret", secret == null ? "" : secret.trim())
            .putString("mesh_peers", cleanPeers)
            .putString("mesh_ipv4", ipv4 == null ? "" : ipv4.trim())
            .putInt("desktop_port", port > 0 && port <= 65535 ? port : 21180)
            .putBoolean("mesh_lazy_p2p", lazy)
            .apply();
    }

    String assistServer() {
        String val = sp.getString("assist_server", "").trim();
        return val.isEmpty() ? DEFAULT_ASSIST_SERVER : val;
    }

    void setAssistServer(String url) {
        sp.edit().putString("assist_server", url == null ? "" : url.trim()).apply();
    }

    String lanAddress() { return sp.getString("lan_address", ""); }
    void setLanAddress(String addr) { sp.edit().putString("lan_address", addr == null ? "" : addr.trim()).apply(); }

    int scaleMode() { return sp.getInt("scale_mode", SCALE_FILL); }
    void setScaleMode(int mode) { sp.edit().putInt("scale_mode", mode).apply(); }

    boolean osdEnabled() { return sp.getBoolean("osd_enabled", true); }
    void setOsdEnabled(boolean enabled) { sp.edit().putBoolean("osd_enabled", enabled).apply(); }

    int osdStyle() { return sp.getInt("osd_style", OSD_PILL); }
    void setOsdStyle(int style) { sp.edit().putInt("osd_style", style).apply(); }

    boolean clipboardSync() { return sp.getBoolean("clipboard_sync", true); }
    void setClipboardSync(boolean enabled) { sp.edit().putBoolean("clipboard_sync", enabled).apply(); }

    int colorMode() { return sp.getInt("color_mode", COLOR_HYBRID_444); }
    void setColorMode(int mode) { sp.edit().putInt("color_mode", mode).apply(); }

    int bitrateMbps() { return sp.getInt("bitrate_mbps", 14); }
    void setBitrateMbps(int mbps) { sp.edit().putInt("bitrate_mbps", mbps).apply(); }

    int maxFps() { return sp.getInt("max_fps", 60); }
    void setMaxFps(int fps) { sp.edit().putInt("max_fps", fps).apply(); }

    String themeMode() { return sp.getString("theme_mode", "system"); }
    void setThemeMode(String mode) { sp.edit().putString("theme_mode", mode).apply(); }

    String accentKey() { return sp.getString("accent_key", "blue"); }
    void setAccentKey(String key) { sp.edit().putString("accent_key", key).apply(); }

    String updateMirror() { return sp.getString("update_mirror", ""); }
    void setUpdateMirror(String mirror) { sp.edit().putString("update_mirror", mirror == null ? "" : mirror.trim()).apply(); }

    List<SavedDevice> savedDevices() {
        List<SavedDevice> list = new ArrayList<>();
        String raw = sp.getString("saved_devices", "[]");
        try {
            JSONArray arr = new JSONArray(raw);
            for (int i = 0; i < arr.length(); i++) {
                JSONObject o = arr.getJSONObject(i);
                String ip = o.optString("ip", "").trim();
                if (ip.isEmpty()) continue;
                list.add(new SavedDevice(
                    o.optString("hostname", ip),
                    ip,
                    o.optString("os", "Windows"),
                    o.optString("fp", ""),
                    o.optLong("last_seen", 0L)
                ));
            }
        } catch (JSONException ignored) {}
        return list;
    }

    String pinnedFingerprint(String virtualIpv4) {
        for (SavedDevice d : savedDevices()) {
            if (d.virtualIpv4().equals(virtualIpv4)) return d.fingerprint();
        }
        return "";
    }

    void upsertSavedDevice(String hostname, String virtualIpv4, String osHint, String fingerprint) {
        if (virtualIpv4 == null || virtualIpv4.trim().isEmpty()) return;
        String ip = virtualIpv4.trim();
        List<SavedDevice> list = savedDevices();
        boolean updated = false;
        long now = System.currentTimeMillis();
        for (int i = 0; i < list.size(); i++) {
            SavedDevice old = list.get(i);
            if (old.virtualIpv4().equals(ip)) {
                String name = (hostname != null && !hostname.isEmpty()) ? hostname : old.hostname();
                String os = (osHint != null && !osHint.isEmpty()) ? osHint : old.osHint();
                String fp = (fingerprint != null && !fingerprint.isEmpty()) ? fingerprint : old.fingerprint();
                list.set(i, new SavedDevice(name, ip, os, fp, now));
                updated = true;
                break;
            }
        }
        if (!updated) {
            list.add(new SavedDevice(
                (hostname != null && !hostname.isEmpty()) ? hostname : ip,
                ip,
                (osHint != null && !osHint.isEmpty()) ? osHint : "Windows",
                fingerprint == null ? "" : fingerprint,
                now
            ));
        }
        saveDevices(list);
    }

    void removeSavedDevice(String virtualIpv4) {
        List<SavedDevice> list = savedDevices();
        list.removeIf(d -> d.virtualIpv4().equals(virtualIpv4));
        saveDevices(list);
    }

    private void saveDevices(List<SavedDevice> list) {
        JSONArray arr = new JSONArray();
        for (SavedDevice d : list) {
            try {
                arr.put(new JSONObject()
                    .put("hostname", d.hostname())
                    .put("ip", d.virtualIpv4())
                    .put("os", d.osHint())
                    .put("fp", d.fingerprint())
                    .put("last_seen", d.lastSeenMs()));
            } catch (JSONException ignored) {}
        }
        sp.edit().putString("saved_devices", arr.toString()).apply();
    }

    List<RecentManual> recentManuals() {
        List<RecentManual> list = new ArrayList<>();
        String raw = sp.getString("recent_manuals", "[]");
        try {
            JSONArray arr = new JSONArray(raw);
            for (int i = 0; i < arr.length(); i++) {
                JSONObject o = arr.getJSONObject(i);
                list.add(new RecentManual(
                    o.optString("label", ""),
                    o.optBoolean("relay", true),
                    o.optString("address", ""),
                    o.optLong("ts", 0L)
                ));
            }
        } catch (JSONException ignored) {}
        return list;
    }

    void recordRecentManual(String label, boolean relay, String address) {
        if (address == null || address.trim().isEmpty()) return;
        List<RecentManual> list = recentManuals();
        list.removeIf(r -> r.relay() == relay && r.address().equals(address));
        list.add(0, new RecentManual(
            label == null || label.isEmpty() ? address : label,
            relay,
            address,
            System.currentTimeMillis()
        ));
        while (list.size() > 6) list.remove(list.size() - 1);
        JSONArray arr = new JSONArray();
        for (RecentManual r : list) {
            try {
                arr.put(new JSONObject()
                    .put("label", r.label())
                    .put("relay", r.relay())
                    .put("address", r.address())
                    .put("ts", r.timestampMs()));
            } catch (JSONException ignored) {}
        }
        sp.edit().putString("recent_manuals", arr.toString()).apply();
    }
}
