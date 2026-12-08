package io.github.l1ear.lucidesk;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.Point;
import android.graphics.RectF;
import android.os.SystemClock;
import android.view.MotionEvent;
import android.view.ScaleGestureDetector;
import android.view.View;
import android.view.ViewConfiguration;

/**
 * Full-bleed landscape remote desktop surface supporting:
 * - Hybrid 4:4:4 lossless tiles + MediaCodec H.264 dirty-rect compositing on a unified ARGB buffer
 * - Multi-monitor pointer routing (`activeDisplayId`)
 * - Fit / Fill / 1:1 scale modes, pinch-zoom & pan, tap=left-click, long-press=right-click,
 *   drag=left-drag, 2-finger scroll
 * - View-only mode & subtle tap ripple feedback
 */
final class RemoteView extends View {
    private final Object frameLock = new Object();
    private final Paint paint = new Paint(Paint.FILTER_BITMAP_FLAG);
    private final Paint rippleStroke = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint rippleFill = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final ScaleGestureDetector pinch;
    private final int touchSlop;
    private final float scrollStep;
    private final H264Decoder h264Decoder = new H264Decoder();

    private NativeSession session;
    private Bitmap bitmap;
    private int[] backingArgb;
    private int activeDisplayId = 1;
    private int scaleMode = AppPrefs.SCALE_FILL;
    private boolean viewOnly;
    private float zoom = 1f;
    private float panX;
    private float panY;

    private Runnable onInteraction;
    private Runnable onH264Fallback;

    private Point down;
    private float downX;
    private float downY;
    private boolean dragging;
    private boolean rightClicked;
    private boolean multiTouch;
    private boolean twoFingerReady;
    private float twoFingerX;
    private float twoFingerY;
    private float wheelRemainder;
    private long lastMove;

    private float rippleX;
    private float rippleY;
    private long rippleStartMs;

    private final Runnable rightClick = () -> {
        if (down != null && !dragging && !multiTouch && !viewOnly) {
            rightClicked = true;
            triggerRipple(downX, downY);
            send(down, NativeSession.RIGHT_CLICK, 0);
        }
    };

    RemoteView(Context context) {
        super(context);
        setBackgroundColor(Color.BLACK);
        setContentDescription("远端桌面");
        touchSlop = ViewConfiguration.get(context).getScaledTouchSlop();
        scrollStep = 24 * getResources().getDisplayMetrics().density;

        rippleStroke.setStyle(Paint.Style.STROKE);
        rippleStroke.setStrokeWidth(UiTokens.dpf(context, 2f));
        rippleStroke.setColor(0xD0FFFFFF);
        rippleFill.setStyle(Paint.Style.FILL);
        rippleFill.setColor(0x2EFFFFFF);

        pinch = new ScaleGestureDetector(context, new ScaleGestureDetector.SimpleOnScaleGestureListener() {
            @Override
            public boolean onScale(ScaleGestureDetector detector) {
                scaleAt(detector.getFocusX(), detector.getFocusY(), detector.getScaleFactor());
                return true;
            }
        });
        pinch.setQuickScaleEnabled(false);
    }

    void setOnInteraction(Runnable callback) {
        this.onInteraction = callback;
    }

    void setOnH264Fallback(Runnable callback) {
        this.onH264Fallback = callback;
    }

    void setSession(NativeSession next) {
        cancelGesture();
        h264Decoder.release();
        synchronized (frameLock) {
            session = next;
            bitmap = null;
            backingArgb = null;
            activeDisplayId = 1;
            resetViewport();
        }
        invalidate();
    }

    void setActiveDisplayId(int displayId) {
        cancelGesture();
        h264Decoder.release();
        synchronized (frameLock) {
            activeDisplayId = Math.max(1, displayId);
            bitmap = null;
            backingArgb = null;
            resetViewport();
        }
        invalidate();
    }

    int getActiveDisplayId() {
        synchronized (frameLock) {
            return activeDisplayId;
        }
    }

    void setViewOnly(boolean value) {
        if (value) cancelGesture();
        viewOnly = value;
    }

    boolean isViewOnly() {
        return viewOnly;
    }

    void setScaleMode(int mode) {
        synchronized (frameLock) {
            scaleMode = mode;
            resetViewport();
        }
        invalidate();
    }

    int getScaleMode() {
        synchronized (frameLock) {
            return scaleMode;
        }
    }

    int cycleScaleMode() {
        int next;
        synchronized (frameLock) {
            scaleMode = (scaleMode + 1) % 3;
            next = scaleMode;
            resetViewport();
        }
        invalidate();
        return next;
    }

    double lastDecodeMs() {
        return h264Decoder.lastDecodeMs();
    }

    boolean hasFrame() {
        synchronized (frameLock) {
            return bitmap != null;
        }
    }

    private void ensureBuffersLocked(int width, int height) {
        if (bitmap == null || bitmap.getWidth() != width || bitmap.getHeight() != height) {
            bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
            bitmap.eraseColor(Color.BLACK);
            backingArgb = new int[width * height];
            java.util.Arrays.fill(backingArgb, Color.BLACK);
            resetViewport();
        }
    }

    boolean applyFrame(long id, int displayId, int width, int height, int[] regions, int[] colors) {
        boolean first;
        synchronized (frameLock) {
            if (session == null || session.id != id || displayId != activeDisplayId) return false;
            first = bitmap == null;
            ensureBuffersLocked(width, height);
            int offset = 0;
            for (int index = 0; index < regions.length; index += 4) {
                int rx = regions[index];
                int ry = regions[index + 1];
                int tileWidth = regions[index + 2];
                int tileHeight = regions[index + 3];
                bitmap.setPixels(colors, offset, tileWidth, rx, ry, tileWidth, tileHeight);
                // Keep backingArgb synchronized so subsequent H.264 dirty-rect updates preserve crisp 4:4:4 text.
                for (int row = 0; row < tileHeight; row++) {
                    System.arraycopy(
                        colors,
                        offset + row * tileWidth,
                        backingArgb,
                        (ry + row) * width + rx,
                        tileWidth
                    );
                }
                offset += tileWidth * tileHeight;
            }
        }
        postInvalidateOnAnimation();
        return first;
    }

    boolean applyH264Frame(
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
        boolean first;
        boolean updated = false;
        synchronized (frameLock) {
            if (session == null || session.id != id || displayId != activeDisplayId) return false;
            first = bitmap == null;
            ensureBuffersLocked(screenW, screenH);
            try {
                updated = h264Decoder.decodeIntoArgb(
                    encW,
                    encH,
                    screenW,
                    screenH,
                    annexB,
                    isKeyframe,
                    first ? null : dirtyRects,
                    backingArgb
                );
                if (updated) {
                    bitmap.setPixels(backingArgb, 0, screenW, 0, 0, screenW, screenH);
                }
            } catch (IllegalStateException decodeErr) {
                Runnable fallback = onH264Fallback;
                if (fallback != null) post(fallback);
                return false;
            }
        }
        if (updated) {
            postInvalidateOnAnimation();
        }
        return first && updated;
    }

    @Override
    protected void onDraw(Canvas canvas) {
        super.onDraw(canvas);
        synchronized (frameLock) {
            if (bitmap != null) {
                canvas.drawBitmap(bitmap, null, bounds(), paint);
            }
        }
        if (rippleStartMs > 0) {
            long elapsed = SystemClock.uptimeMillis() - rippleStartMs;
            if (elapsed < 320) {
                float t = elapsed / 320f;
                float r = UiTokens.dpf(getContext(), 10f + 16f * t);
                int alpha = (int) ((1f - t) * 200);
                rippleStroke.setAlpha(alpha);
                rippleFill.setAlpha(alpha / 3);
                canvas.drawCircle(rippleX, rippleY, r, rippleFill);
                canvas.drawCircle(rippleX, rippleY, r, rippleStroke);
                postInvalidateOnAnimation();
            } else {
                rippleStartMs = 0;
            }
        }
    }

    private void triggerRipple(float x, float y) {
        rippleX = x;
        rippleY = y;
        rippleStartMs = SystemClock.uptimeMillis();
        postInvalidateOnAnimation();
    }

    @Override
    protected void onSizeChanged(int width, int height, int oldWidth, int oldHeight) {
        super.onSizeChanged(width, height, oldWidth, oldHeight);
        cancelGesture();
        synchronized (frameLock) {
            resetViewport();
        }
        invalidate();
    }

    private void resetViewport() {
        zoom = 1f;
        panX = 0;
        panY = 0;
    }

    private RectF bounds() {
        float widthScale = (float) getWidth() / bitmap.getWidth();
        float heightScale = (float) getHeight() / bitmap.getHeight();
        float baseScale = switch (scaleMode) {
            case AppPrefs.SCALE_FILL -> Math.max(widthScale, heightScale);
            case AppPrefs.SCALE_ONE_TO_ONE -> 1f;
            default -> Math.min(widthScale, heightScale);
        };
        float width = bitmap.getWidth() * baseScale * zoom;
        float height = bitmap.getHeight() * baseScale * zoom;
        float left = (getWidth() - width) / 2 + panX;
        float top = (getHeight() - height) / 2 + panY;
        return new RectF(left, top, left + width, top + height);
    }

    private void limitPan() {
        RectF box = bounds();
        float maxX = Math.max(0, (box.width() - getWidth()) / 2);
        float maxY = Math.max(0, (box.height() - getHeight()) / 2);
        panX = Math.max(-maxX, Math.min(panX, maxX));
        panY = Math.max(-maxY, Math.min(panY, maxY));
    }

    private void scaleAt(float x, float y, float factor) {
        synchronized (frameLock) {
            if (bitmap == null) return;
            float newZoom = Math.max(1f, Math.min(4f, zoom * factor));
            float change = newZoom / zoom;
            panX = x - getWidth() / 2f + (panX - x + getWidth() / 2f) * change;
            panY = y - getHeight() / 2f + (panY - y + getHeight() / 2f) * change;
            zoom = newZoom;
            limitPan();
        }
        invalidate();
    }

    private Point point(float x, float y, boolean clamp) {
        synchronized (frameLock) {
            if (bitmap == null || getWidth() == 0 || getHeight() == 0) return null;
            RectF box = bounds();
            if (!clamp && !box.contains(x, y)) return null;
            int width = bitmap.getWidth();
            int height = bitmap.getHeight();
            return new Point(
                Math.max(0, Math.min(width - 1, (int) ((x - box.left) / box.width() * width))),
                Math.max(0, Math.min(height - 1, (int) ((y - box.top) / box.height() * height)))
            );
        }
    }

    private void send(Point point, int action, int wheel) {
        if (point == null || viewOnly) return;
        synchronized (frameLock) {
            if (session != null) session.pointer(activeDisplayId, point.x, point.y, action, wheel);
        }
    }

    private void cancelGesture() {
        removeCallbacks(rightClick);
        if (dragging) send(new Point(), NativeSession.RELEASE_ALL, 0);
        dragging = false;
        rightClicked = false;
        down = null;
    }

    @Override
    public void onWindowFocusChanged(boolean focused) {
        super.onWindowFocusChanged(focused);
        if (!focused) cancelGesture();
    }

    @Override
    public boolean onTouchEvent(MotionEvent event) {
        if (event.getActionMasked() == MotionEvent.ACTION_DOWN && onInteraction != null) {
            onInteraction.run();
        }
        pinch.onTouchEvent(event);
        switch (event.getActionMasked()) {
            case MotionEvent.ACTION_DOWN -> {
                cancelGesture();
                multiTouch = false;
                downX = event.getX();
                downY = event.getY();
                down = point(downX, downY, false);
                lastMove = 0;
                if (down != null && !viewOnly) {
                    postDelayed(rightClick, ViewConfiguration.getLongPressTimeout());
                }
            }
            case MotionEvent.ACTION_POINTER_DOWN -> {
                cancelGesture();
                multiTouch = true;
                wheelRemainder = 0;
                twoFingerReady = false;
            }
            case MotionEvent.ACTION_MOVE -> {
                if (event.getPointerCount() == 2) {
                    moveTwoFingers(event);
                } else if (!multiTouch && down != null && !rightClicked) {
                    if (viewOnly) {
                        panBy(event.getX() - downX, event.getY() - downY);
                        downX = event.getX();
                        downY = event.getY();
                    } else {
                        moveOneFinger(event);
                    }
                }
            }
            case MotionEvent.ACTION_POINTER_UP -> {
                wheelRemainder = 0;
                twoFingerReady = false;
            }
            case MotionEvent.ACTION_UP -> {
                if (dragging) {
                    Point end = point(event.getX(), event.getY(), true);
                    if (end != null) {
                        send(end, NativeSession.DRAG_END, 0);
                        dragging = false;
                    }
                } else if (down != null && !rightClicked && !multiTouch && !viewOnly) {
                    triggerRipple(event.getX(), event.getY());
                    send(down, NativeSession.CLICK, 0);
                    performClick();
                }
                cancelGesture();
            }
            case MotionEvent.ACTION_CANCEL -> cancelGesture();
            default -> {}
        }
        return true;
    }

    private void panBy(float dx, float dy) {
        synchronized (frameLock) {
            if (bitmap == null) return;
            panX += dx;
            panY += dy;
            limitPan();
        }
        invalidate();
    }

    private void moveOneFinger(MotionEvent event) {
        if (!dragging) {
            if (Math.hypot(event.getX() - downX, event.getY() - downY) <= touchSlop) return;
            removeCallbacks(rightClick);
            dragging = true;
            send(down, NativeSession.DRAG_START, 0);
        }
        if (event.getEventTime() - lastMove >= 16) {
            send(point(event.getX(), event.getY(), true), NativeSession.MOVE, 0);
            lastMove = event.getEventTime();
        }
    }

    private void moveTwoFingers(MotionEvent event) {
        float x = (event.getX(0) + event.getX(1)) / 2;
        float y = (event.getY(0) + event.getY(1)) / 2;
        if (!twoFingerReady) {
            twoFingerX = x;
            twoFingerY = y;
            twoFingerReady = true;
            return;
        }
        float dx = x - twoFingerX;
        float dy = y - twoFingerY;
        twoFingerX = x;
        twoFingerY = y;
        if (pinch.isInProgress()) {
            wheelRemainder = 0;
            return;
        }
        synchronized (frameLock) {
            if (bitmap == null) return;
            if (zoom > 1f || scaleMode == AppPrefs.SCALE_ONE_TO_ONE || viewOnly) {
                panX += dx;
                panY += dy;
                limitPan();
                invalidate();
                return;
            }
        }
        wheelRemainder += dy;
        int steps = (int) (wheelRemainder / scrollStep);
        if (steps != 0) {
            send(point(x, y, false), NativeSession.SCROLL, steps * 120);
            wheelRemainder -= steps * scrollStep;
        }
    }

    @Override
    public boolean performClick() {
        return super.performClick();
    }
}
