package io.github.l1ear.lucidesk;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.Point;
import android.graphics.RectF;
import android.view.MotionEvent;
import android.view.ScaleGestureDetector;
import android.view.View;
import android.view.ViewConfiguration;

final class RemoteView extends View {
    private final Object frameLock = new Object();
    private final Paint paint = new Paint(Paint.FILTER_BITMAP_FLAG);
    private final ScaleGestureDetector pinch;
    private final int touchSlop;
    private final float scrollStep;

    // Protected by frameLock because native frame callbacks run off the UI thread.
    private NativeSession session;
    private Bitmap bitmap;
    private boolean fill = true;
    private boolean touchInputEnabled = true;
    private float zoom = 1f;
    private float panX;
    private float panY;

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

    private final Runnable rightClick = () -> {
        if (down != null && !dragging && !multiTouch) {
            rightClicked = true;
            send(down, NativeSession.RIGHT_CLICK, 0);
        }
    };

    RemoteView(Context context) {
        super(context);
        setBackgroundColor(Color.BLACK);
        setContentDescription("远端桌面");
        touchSlop = ViewConfiguration.get(context).getScaledTouchSlop();
        scrollStep = 24 * getResources().getDisplayMetrics().density;
        pinch = new ScaleGestureDetector(context, new ScaleGestureDetector.SimpleOnScaleGestureListener() {
            @Override
            public boolean onScale(ScaleGestureDetector detector) {
                scaleAt(detector.getFocusX(), detector.getFocusY(), detector.getScaleFactor());
                return true;
            }
        });
        pinch.setQuickScaleEnabled(false);
    }

    void setSession(NativeSession next) {
        cancelGesture();
        synchronized (frameLock) {
            session = next;
            bitmap = null;
            fill = true;
            touchInputEnabled = true;
            resetViewport();
        }
        invalidate();
    }

    void setFill(boolean fillMode) {
        synchronized (frameLock) {
            fill = fillMode;
            resetViewport();
        }
        invalidate();
    }

    boolean toggleTouchInput() {
        boolean next;
        synchronized (frameLock) {
            touchInputEnabled = !touchInputEnabled;
            next = touchInputEnabled;
        }
        if (!next) cancelGesture();
        return next;
    }

    boolean hasFrame() {
        synchronized (frameLock) {
            return bitmap != null;
        }
    }

    boolean applyFrame(long id, int width, int height, int[] regions, int[] colors) {
        boolean first;
        synchronized (frameLock) {
            if (session == null || session.id != id) return false;
            first = bitmap == null;
            if (first || bitmap.getWidth() != width || bitmap.getHeight() != height) {
                bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
                bitmap.eraseColor(Color.BLACK);
                resetViewport();
            }
            int offset = 0;
            for (int index = 0; index < regions.length; index += 4) {
                int tileWidth = regions[index + 2];
                int tileHeight = regions[index + 3];
                bitmap.setPixels(colors, offset, tileWidth, regions[index], regions[index + 1], tileWidth, tileHeight);
                offset += tileWidth * tileHeight;
            }
        }
        postInvalidateOnAnimation();
        return first;
    }

    @Override
    protected void onDraw(Canvas canvas) {
        super.onDraw(canvas);
        synchronized (frameLock) {
            if (bitmap != null) canvas.drawBitmap(bitmap, null, bounds(), paint);
        }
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

    boolean toggleFill() {
        boolean filling;
        synchronized (frameLock) {
            fill = !fill;
            filling = fill;
            resetViewport();
        }
        invalidate();
        return filling;
    }

    private void resetViewport() {
        zoom = 1f;
        panX = 0;
        panY = 0;
    }

    private RectF bounds() {
        float widthScale = (float) getWidth() / bitmap.getWidth();
        float heightScale = (float) getHeight() / bitmap.getHeight();
        float baseScale = fill ? Math.max(widthScale, heightScale) : Math.min(widthScale, heightScale);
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
            float newZoom = Math.max(1, Math.min(4, zoom * factor));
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
        if (point == null) return;
        synchronized (frameLock) {
            if (session != null && (touchInputEnabled || action == NativeSession.RELEASE_ALL)) {
                session.pointer(point.x, point.y, action, wheel);
            }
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
        boolean allowTouch;
        synchronized (frameLock) {
            allowTouch = touchInputEnabled;
        }
        pinch.onTouchEvent(event);
        switch (event.getActionMasked()) {
            case MotionEvent.ACTION_DOWN -> {
                cancelGesture();
                multiTouch = false;
                downX = event.getX();
                downY = event.getY();
                down = allowTouch ? point(downX, downY, false) : null;
                lastMove = 0;
                if (down != null) postDelayed(rightClick, ViewConfiguration.getLongPressTimeout());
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
                    moveOneFinger(event);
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
                } else if (down != null && !rightClicked && !multiTouch) {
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
            if (zoom > 1f) {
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
