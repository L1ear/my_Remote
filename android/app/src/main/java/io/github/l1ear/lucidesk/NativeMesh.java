package io.github.l1ear.lucidesk;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.List;

/** JNI bridge to embedded EasyTier (no_tun user-space P2P mesh). */
final class NativeMesh {
    static {
        System.loadLibrary("my_remote_android");
    }

    record MeshPeer(
        long peerId,
        String hostname,
        String virtualIpv4,
        String osHint,
        String linkKind,
        String linkLabel,
        double rttMs,
        boolean hasRtt,
        String natType
    ) {}

    record MeshSnapshot(
        boolean hasEmbeddedEasytier,
        boolean running,
        String networkName,
        String myHostname,
        String myVirtualIpv4,
        String natLabel,
        int bootstrapTotal,
        int bootstrapReachable,
        String errorMsg,
        List<MeshPeer> peers
    ) {
        static MeshSnapshot empty() {
            return new MeshSnapshot(false, false, "", "", "", "未组网", 0, 0, null, List.of());
        }
    }

    static boolean start(
        String networkName,
        String networkSecret,
        String hostname,
        String peersCsv,
        String virtualIpv4,
        boolean lazyP2p
    ) {
        return nativeStart(
            networkName == null ? "" : networkName,
            networkSecret == null ? "" : networkSecret,
            hostname == null ? "" : hostname,
            peersCsv == null ? "" : peersCsv,
            virtualIpv4 == null ? "" : virtualIpv4,
            lazyP2p
        );
    }

    static void stop() {
        nativeStop();
    }

    static MeshSnapshot snapshot() {
        try {
            String raw = nativeSnapshotJson();
            if (raw == null || raw.isEmpty()) return MeshSnapshot.empty();
            JSONObject obj = new JSONObject(raw);
            List<MeshPeer> peers = new ArrayList<>();
            JSONArray arr = obj.optJSONArray("peers");
            if (arr != null) {
                for (int i = 0; i < arr.length(); i++) {
                    JSONObject p = arr.getJSONObject(i);
                    boolean hasRtt = !p.isNull("rtt_ms");
                    peers.add(new MeshPeer(
                        p.optLong("peer_id", 0),
                        p.optString("hostname", ""),
                        p.optString("virtual_ipv4", ""),
                        p.optString("os_hint", "Windows"),
                        p.optString("link_kind", "p2p"),
                        p.optString("link_label", "P2P 直连"),
                        hasRtt ? p.optDouble("rtt_ms", 0.0) : 0.0,
                        hasRtt,
                        p.optString("nat_type", "")
                    ));
                }
            }
            return new MeshSnapshot(
                obj.optBoolean("has_embedded_easytier", false),
                obj.optBoolean("running", false),
                obj.optString("network_name", ""),
                obj.optString("my_hostname", ""),
                obj.isNull("my_virtual_ipv4") ? "" : obj.optString("my_virtual_ipv4", ""),
                obj.optString("nat_label", "探测中"),
                obj.optInt("bootstrap_total", 0),
                obj.optInt("bootstrap_reachable", 0),
                obj.isNull("error_msg") ? null : obj.optString("error_msg", null),
                peers
            );
        } catch (JSONException | UnsatisfiedLinkError e) {
            return MeshSnapshot.empty();
        }
    }

    private static native boolean nativeStart(
        String networkName,
        String networkSecret,
        String hostname,
        String peersCsv,
        String virtualIpv4,
        boolean lazyP2p
    );

    private static native void nativeStop();
    private static native String nativeSnapshotJson();
}
