package io.github.l1ear.lucidesk;

import java.util.concurrent.atomic.AtomicLong;

final class NativeSession {
    static final int WAITING_APPROVAL = 0;
    static final int CONNECTED = 1;
    static final int CLOSED = 2;

    static final int DIRECT = 0;
    static final int LEGACY_RELAY = 1;
    static final int MOBILE_PAIR = 2;
    static final int MOBILE_SAVED = 3;

    static final int MOVE = 0;
    static final int CLICK = 1;
    static final int RIGHT_CLICK = 2;
    static final int DRAG_START = 3;
    static final int DRAG_END = 4;
    static final int SCROLL = 5;
    static final int RELEASE_ALL = 6;

    static final int CTRL = 1;
    static final int ALT = 2;
    static final int META = 8;

    private static final AtomicLong NEXT_ID = new AtomicLong();

    static {
        System.loadLibrary("my_remote_android");
    }

    interface Listener {
        void onStatus(long id, int state, String message);
        boolean onBound(String fingerprint, String savedDesktop);
        void onFrame(long id, int width, int height, int[] regions, int[] colors);
    }

    final long id = NEXT_ID.incrementAndGet();
    private final Listener listener;

    NativeSession(Listener listener) {
        this.listener = listener;
    }

    void start(int mode, String address, String code,
               boolean extendedDisplay, int displayWidth, int displayHeight, int dpiScale) {
        nativeStart(id, mode, address, code, extendedDisplay, displayWidth, displayHeight, dpiScale);
    }

    void close() {
        nativeStop(id);
    }

    void pointer(int x, int y, int action, int wheel) {
        nativePointer(id, x, y, action, wheel);
    }

    void key(String key, int modifiers) {
        nativeKey(id, key, modifiers);
    }

    void type(String text) {
        nativeType(id, text);
    }

    @SuppressWarnings("unused") // Called from Rust through JNI.
    private void onStatus(long sessionId, int state, String message) {
        listener.onStatus(sessionId, state, message);
    }

    @SuppressWarnings("unused") // Called from Rust through JNI.
    private void onFrame(long sessionId, int width, int height, int[] regions, int[] colors) {
        listener.onFrame(sessionId, width, height, regions, colors);
    }

    @SuppressWarnings("unused") // Called from Rust after desktop approval.
    private boolean onBound(String fingerprint, String savedDesktop) {
        return listener.onBound(fingerprint, savedDesktop);
    }

    private native void nativeStart(long sessionId, int mode, String address, String code,
                                    boolean extendedDisplay, int displayWidth, int displayHeight, int dpiScale);
    private static native void nativeStop(long sessionId);
    private static native void nativePointer(long sessionId, int x, int y, int action, int wheel);
    private static native void nativeKey(long sessionId, String key, int modifiers);
    private static native void nativeType(long sessionId, String text);
}
