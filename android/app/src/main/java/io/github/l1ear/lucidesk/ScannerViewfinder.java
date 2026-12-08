package io.github.l1ear.lucidesk;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.Rect;
import android.graphics.RectF;
import android.util.AttributeSet;

import com.google.zxing.ResultPoint;
import com.journeyapps.barcodescanner.ViewfinderView;

public final class ScannerViewfinder extends ViewfinderView {
    private static final int SHADE = 0xbb101a30;
    private final RectF window = new RectF();
    private final Path shade = new Path();
    private final Path corners = new Path();
    private final Paint guide = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final float density;

    public ScannerViewfinder(Context context, AttributeSet attrs) {
        super(context, attrs);
        density = getResources().getDisplayMetrics().density;
        guide.setStrokeCap(Paint.Cap.ROUND);
        guide.setStrokeJoin(Paint.Join.ROUND);
    }

    @Override
    public void onDraw(Canvas canvas) {
        Rect frame = cameraPreview == null ? null : cameraPreview.getFramingRect();
        if (frame == null) {
            canvas.drawColor(SHADE);
            return;
        }

        window.set(frame);
        float radius = 17 * density;
        shade.rewind();
        shade.setFillType(Path.FillType.EVEN_ODD);
        shade.addRect(0, 0, getWidth(), getHeight(), Path.Direction.CW);
        shade.addRoundRect(window, radius, radius, Path.Direction.CW);
        guide.setStyle(Paint.Style.FILL);
        guide.setColor(SHADE);
        canvas.drawPath(shade, guide);

        guide.setStyle(Paint.Style.STROKE);
        guide.setStrokeWidth(density);
        guide.setColor(0x99e0eeff);
        canvas.drawRoundRect(window, radius, radius, guide);

        float arm = 30 * density;
        corners.rewind();
        appendCorner(window.left, window.top, 1, 1, radius, arm);
        appendCorner(window.right, window.top, -1, 1, radius, arm);
        appendCorner(window.left, window.bottom, 1, -1, radius, arm);
        appendCorner(window.right, window.bottom, -1, -1, radius, arm);
        guide.setStrokeWidth(3 * density);
        guide.setColor(0xffc3dcff);
        canvas.drawPath(corners, guide);
    }

    private void appendCorner(float x, float y, int xDirection, int yDirection, float radius, float arm) {
        corners.moveTo(x + xDirection * arm, y);
        corners.lineTo(x + xDirection * radius, y);
        corners.quadTo(x, y, x, y + yDirection * radius);
        corners.lineTo(x, y + yDirection * arm);
    }

    @Override
    public void addPossibleResultPoint(ResultPoint point) {
        // The frame is the only aiming guide.
    }
}
