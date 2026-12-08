package io.github.l1ear.lucidesk;

import java.nio.ByteBuffer;
import java.util.concurrent.atomic.AtomicLong;

final class NativeSession {
    static final int STAGE = 0;
    static final int CONNECTED = 1;
    static final int CLOSED = 2;
    static final int NEED_PASSWORD = 3;
    static final int PEER_FINGERPRINT = 4;

    static final int MOVE = 0;
    static final int CLICK = 1;
    static final int RIGHT_CLICK = 2;
    static final int DRAG_START = 3;
    static final int DRAG_END = 4;
    static final int SCROLL = 5;
    static final int RELEASE_ALL = 6;

    static final int CTRL = 1;
    static final int ALT = 2;
    static final int SHIFT = 4;
    static final int META = 8;

    static final int VD_DISABLE_ALL = 0;
    static final int VD_ENABLE_EXCLUSIVE = 1;
    static final int VD_ADD_EXTENDED = 2;
    static final int VD_REMOVE_LAST = 3;
    static final int VD_INSTALL_DRIVER = 4;

    private static final AtomicLong NEXT_ID = new AtomicLong();

    static {
        System.loadLibrary("my_remote_android");
    }

    interface Listener {
        void onStatus(long id, int state, String message);
        void onFrame(long id, int displayId, int width, int height, int[] regions, int[] colors);
        void onH264Frame(
            long id,
            int displayId,
            int screenW,
            int screenH,
            int encW,
            int encH,
            byte[] annexB,
            boolean isKeyframe,
            int[] dirtyRects
        );
        void onControlEvent(long id, String kind, String json);
    }

    final long id = NEXT_ID.incrementAndGet();
    private final Listener listener;

    NativeSession(Listener listener) {
        this.listener = listener;
    }

    void start(boolean relay, String address, String code) {
        nativeStart(id, relay, address, code);
    }

    void startMesh(
        String address,
        String networkName,
        String networkSecret,
        String accessPassword,
        String expectedFingerprint,
        boolean useMeshForward,
        int colorMode
    ) {
        nativeStartMesh(
            id,
            address,
            networkName,
            networkSecret,
            accessPassword == null ? "" : accessPassword,
            expectedFingerprint == null ? "" : expectedFingerprint,
            useMeshForward,
            colorMode
        );
    }

    void close() {
        nativeStop(id);
    }

    void pointer(int displayId, int x, int y, int action, int wheel) {
        nativePointer(id, displayId, x, y, action, wheel);
    }

    void key(String key, int modifiers) {
        nativeKey(id, key, modifiers);
    }

    void type(String text) {
        nativeType(id, text);
    }

    void setColorMode(int colorMode) {
        nativeSetColorMode(id, colorMode);
    }

    void setStreamQuality(int displayId, int bitrateMbps, int maxFps) {
        nativeSetStreamQuality(id, displayId, bitrateMbps, maxFps);
    }

    void switchMonitor(int displayId) {
        nativeSwitchMonitor(id, displayId);
    }

    void setPrivacy(Boolean curtain, Boolean autoLock) {
        int c = curtain == null ? -1 : (curtain ? 1 : 0);
        int l = autoLock == null ? -1 : (autoLock ? 1 : 0);
        nativeSetPrivacy(id, c, l);
    }

    void lockAndDisconnect() {
        nativeLockAndDisconnect(id);
    }

    void sendCtrlAltDel() {
        nativeSendCad(id);
    }

    void setDisplayConfig(int width, int height, int scalePercent, Boolean restoreOnDisconnect) {
        int r = restoreOnDisconnect == null ? -1 : (restoreOnDisconnect ? 1 : 0);
        nativeSetDisplayConfig(id, width, height, scalePercent, r);
    }

    void restoreDisplay() {
        nativeRestoreDisplay(id);
    }

    void virtualDisplay(int action, int width, int height) {
        nativeVirtualDisplay(id, action, width, height);
    }

    void setClipboardText(String text) {
        if (text != null) nativeSetClipboard(id, text);
    }

    void requestKeyFrame() {
        nativeRequestKeyFrame(id);
    }

    void fileList(long reqId, String path) {
        nativeFileList(id, reqId, path == null ? "" : path);
    }

    void fileCreateDir(long reqId, String directory, String name) {
        nativeFileCreateDir(id, reqId, directory, name);
    }

    void fileDownload(long reqId, String remoteDir, String name, String localPath) {
        nativeFileDownload(id, reqId, remoteDir, name, localPath);
    }

    void fileUpload(long reqId, String localPath, String remoteDir, String name) {
        nativeFileUpload(id, reqId, localPath, remoteDir, name);
    }

    @SuppressWarnings("unused") // Called from Rust through JNI.
    private void onStatus(long sessionId, int state, String message) {
        listener.onStatus(sessionId, state, message);
    }

    @SuppressWarnings("unused") // Called from Rust through JNI.
    private void onFrame(long sessionId, int displayId, int width, int height, int[] regions, int[] colors) {
        listener.onFrame(sessionId, displayId, width, height, regions, colors);
    }

    @SuppressWarnings("unused") // Called from Rust through JNI.
    private void onH264Frame(
        long sessionId,
        int displayId,
        int screenW,
        int screenH,
        int encW,
        int encH,
        byte[] annexB,
        boolean isKeyframe,
        int[] dirtyRects
    ) {
        listener.onH264Frame(sessionId, displayId, screenW, screenH, encW, encH, annexB, isKeyframe, dirtyRects);
    }

    @SuppressWarnings("unused") // Called from Rust through JNI.
    private void onControlEvent(long sessionId, String kind, String json) {
        listener.onControlEvent(sessionId, kind, json);
    }

    private native void nativeStart(long sessionId, boolean relay, String address, String code);

    private native void nativeStartMesh(
        long sessionId,
        String address,
        String networkName,
        String networkSecret,
        String accessPassword,
        String expectedFingerprint,
        boolean useMeshForward,
        int colorMode
    );

    private static native void nativeStop(long sessionId);
    private static native void nativePointer(long sessionId, int displayId, int x, int y, int action, int wheel);
    private static native void nativeKey(long sessionId, String key, int modifiers);
    private static native void nativeType(long sessionId, String text);
    private static native void nativeSetColorMode(long sessionId, int colorMode);
    private static native void nativeSetStreamQuality(long sessionId, int displayId, int bitrateMbps, int maxFps);
    private static native void nativeSwitchMonitor(long sessionId, int displayId);
    private static native void nativeSetPrivacy(long sessionId, int curtain, int autoLock);
    private static native void nativeLockAndDisconnect(long sessionId);
    private static native void nativeSendCad(long sessionId);
    private static native void nativeSetDisplayConfig(
        long sessionId,
        int width,
        int height,
        int scalePercent,
        int restoreOnDisconnect
    );
    private static native void nativeRestoreDisplay(long sessionId);
    private static native void nativeVirtualDisplay(long sessionId, int action, int width, int height);
    private static native void nativeSetClipboard(long sessionId, String text);
    private static native void nativeRequestKeyFrame(long sessionId);
    private static native void nativeFileList(long sessionId, long reqId, String path);
    private static native void nativeFileCreateDir(long sessionId, long reqId, String directory, String name);
    private static native void nativeFileDownload(long sessionId, long reqId, String remoteDir, String name, String localPath);
    private static native void nativeFileUpload(long sessionId, long reqId, String localPath, String remoteDir, String name);

    static native boolean nativeYuv420ToArgb(
        ByteBuffer yBuf,
        int yRowStride,
        ByteBuffer uBuf,
        ByteBuffer vBuf,
        int uvRowStride,
        int uvPixelStride,
        int srcW,
        int srcH,
        int dstW,
        int dstH,
        int[] dirtyRects,
        int[] outArgb
    );
}
