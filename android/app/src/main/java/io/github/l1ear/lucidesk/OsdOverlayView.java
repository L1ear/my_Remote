package io.github.l1ear.lucidesk;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.RectF;
import android.graphics.Shader;
import android.graphics.Typeface;
import android.view.View;

import java.util.Locale;

/**
 * Touch-passthrough Apple Glass bottom-right Network OSD supporting both styles from
 * design/apple_ui_preview.html:
 * - Single-line segmented glass pill (OSD_PILL)
 * - Dual-line compact card with live RTT sparkline (OSD_CARD)
 */
final class OsdOverlayView extends View {
    private final float density;
    private final Paint bgPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint strokePaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint chipPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint textPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint boldPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint sepPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint sparkPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Path sparkPath = new Path();

    private int style = AppPrefs.OSD_PILL;
    private String linkKind = "p2p";
    private String linkLabel = "直连";
    private double rttMs = 0.0;
    private double lossPct = 0.0;
    private int fps = 0;
    private double mbps = 0.0;
    private final double[] rttHistory = new double[24];
    private int rttCount = 0;

    OsdOverlayView(Context ctx) {
        super(ctx);
        this.density = ctx.getResources().getDisplayMetrics().density;
        setClickable(false);
        setFocusable(false);

        bgPaint.setStyle(Paint.Style.FILL);
        strokePaint.setStyle(Paint.Style.STROKE);
        strokePaint.setStrokeWidth(Math.max(1f, density * 0.75f));
        chipPaint.setStyle(Paint.Style.FILL);

        textPaint.setTextSize(density * 10.5f);
        textPaint.setColor(0xA6FFFFFF);
        boldPaint.setTextSize(density * 11f);
        boldPaint.setTypeface(Typeface.DEFAULT_BOLD);
        boldPaint.setColor(Color.WHITE);

        sepPaint.setColor(0x30FFFFFF);
        sepPaint.setStrokeWidth(Math.max(1f, density * 0.6f));

        sparkPaint.setStyle(Paint.Style.STROKE);
        sparkPaint.setStrokeWidth(density * 1.5f);
        sparkPaint.setStrokeCap(Paint.Cap.ROUND);
        sparkPaint.setStrokeJoin(Paint.Join.ROUND);
    }

    void setOsdStyle(int style) {
        if (this.style != style) {
            this.style = style;
            requestLayout();
            invalidate();
        }
    }

    void update(String linkKind, String linkLabel, double rttMs, double lossPct, int fps, double mbps) {
        this.linkKind = linkKind == null ? "p2p" : linkKind;
        this.linkLabel = linkLabel == null ? "直连" : linkLabel;
        this.rttMs = rttMs;
        this.lossPct = lossPct;
        this.fps = fps;
        this.mbps = mbps;
        if (rttCount < rttHistory.length) {
            rttHistory[rttCount++] = rttMs;
        } else {
            System.arraycopy(rttHistory, 1, rttHistory, 0, rttHistory.length - 1);
            rttHistory[rttHistory.length - 1] = rttMs;
        }
        requestLayout();
        invalidate();
    }

    private boolean isDegraded() {
        return lossPct >= 2.0 || rttMs >= 120.0;
    }

    @Override
    protected void onMeasure(int widthMeasureSpec, int heightMeasureSpec) {
        float w;
        float h;
        if (style == AppPrefs.OSD_CARD) {
            w = 216f * density;
            h = (isDegraded() ? 72f : 48f) * density;
        } else {
            w = 252f * density;
            h = (isDegraded() ? 52f : 26f) * density;
        }
        setMeasuredDimension(Math.round(w), Math.round(h));
    }

    @Override
    protected void onDraw(Canvas c) {
        float w = getWidth();
        float h = getHeight();
        boolean bad = isDegraded();
        float topOffset = bad ? 24f * density : 0f;

        if (bad) {
            String warnText = lossPct >= 2.0 ? "丢包偏高，建议降低码率" : "网络延迟偏高";
            float warnW = boldPaint.measureText(warnText) + 18f * density;
            float warnH = 20f * density;
            RectF wr = new RectF(w - warnW, 0, w, warnH);
            bgPaint.setColor(0xD4FF453A);
            c.drawRoundRect(wr, warnH / 2f, warnH / 2f, bgPaint);
            boldPaint.setColor(Color.WHITE);
            c.drawText(warnText, wr.left + 9f * density, wr.centerY() + 3.8f * density, boldPaint);
        }

        RectF body = new RectF(0, topOffset, w, h);
        float radius = style == AppPrefs.OSD_CARD ? 12f * density : (h - topOffset) / 2f;
        bgPaint.setColor(0x880A0A0E);
        c.drawRoundRect(body, radius, radius, bgPaint);
        strokePaint.setColor(bad ? 0x80FF453A : 0x26FFFFFF);
        c.drawRoundRect(body, radius, radius, strokePaint);

        boolean relay = "relay".equals(linkKind);
        int lkColor = relay ? 0xFFFF9F0A : 0xFF30D158;
        int lkBg = relay ? 0x2EFF9F0A : 0x2B30D158;
        int rttColor = rttMs >= 100 ? 0xFFFF453A : (rttMs >= 40 ? 0xFFFF9F0A : 0xFF30D158);
        int lossColor = lossPct >= 2.0 ? 0xFFFF453A : (lossPct >= 0.5 ? 0xFFFF9F0A : Color.WHITE);

        String msVal = String.format(Locale.US, "%.0f", rttMs);
        String lossVal = String.format(Locale.US, "%.1f", lossPct);
        String fpsVal = String.valueOf(fps);
        String bwVal = String.format(Locale.US, "%.1f", mbps);

        if (style == AppPrefs.OSD_CARD) {
            float row1Y = body.top + 14f * density;
            String chipTxt = (relay ? "↻ " : "⚡ ") + ("p2p".equals(linkKind) ? "P2P 直连" : linkLabel);
            float chipW = boldPaint.measureText(chipTxt) + 12f * density;
            RectF cr = new RectF(body.left + 6f * density, body.top + 5f * density,
                body.left + 6f * density + chipW, body.top + 22f * density);
            chipPaint.setColor(lkBg);
            c.drawRoundRect(cr, 8.5f * density, 8.5f * density, chipPaint);
            boldPaint.setColor(lkColor);
            c.drawText(chipTxt, cr.left + 6f * density, row1Y + 2.5f * density, boldPaint);

            // Mini sparkline on top-right
            float spL = body.right - 68f * density;
            float spR = body.right - 8f * density;
            float spT = body.top + 6f * density;
            float spB = body.top + 21f * density;
            drawSparkline(c, spL, spT, spR, spB, rttColor);

            float row2Base = body.bottom - 7f * density;
            float x = body.left + 9f * density;
            x = drawMetric(c, x, row2Base, msVal, "ms", rttColor, false);
            x = drawMetric(c, x, row2Base, lossVal, "%", lossColor, true);
            x = drawMetric(c, x, row2Base, fpsVal, "fps", Color.WHITE, true);
            drawMetric(c, x, row2Base, bwVal, "M", Color.WHITE, true);
        } else {
            float cy = body.centerY();
            float baseY = cy + 3.8f * density;
            String chipTxt = (relay ? "↻" : "⚡") + linkLabel;
            float chipW = boldPaint.measureText(chipTxt) + 12f * density;
            RectF cr = new RectF(body.left + 4f * density, body.top + 3.5f * density,
                body.left + 4f * density + chipW, body.bottom - 3.5f * density);
            chipPaint.setColor(lkBg);
            c.drawRoundRect(cr, cr.height() / 2f, cr.height() / 2f, chipPaint);
            boldPaint.setColor(lkColor);
            c.drawText(chipTxt, cr.left + 6f * density, baseY, boldPaint);

            float x = cr.right + 7f * density;
            x = drawMetric(c, x, baseY, msVal, "ms", rttColor, false);
            x = drawMetric(c, x, baseY, lossVal, "%", lossColor, true);
            x = drawMetric(c, x, baseY, fpsVal, "fps", Color.WHITE, true);
            drawMetric(c, x, baseY, bwVal, "M", Color.WHITE, true);
        }
    }

    private float drawMetric(Canvas c, float x, float baseY, String val, String unit, int valColor, boolean drawSep) {
        if (drawSep) {
            c.drawLine(x, baseY - 9f * density, x, baseY + 1f * density, sepPaint);
            x += 6f * density;
        }
        boldPaint.setColor(valColor);
        c.drawText(val, x, baseY, boldPaint);
        x += boldPaint.measureText(val) + 1.5f * density;
        c.drawText(unit, x, baseY, textPaint);
        return x + textPaint.measureText(unit) + 6f * density;
    }

    private void drawSparkline(Canvas c, float left, float top, float right, float bottom, int color) {
        if (rttCount < 2) return;
        double max = 20.0;
        for (int i = 0; i < rttCount; i++) max = Math.max(max, rttHistory[i] * 1.2);
        sparkPath.reset();
        float stepX = (right - left) / (rttCount - 1);
        for (int i = 0; i < rttCount; i++) {
            float px = left + i * stepX;
            float ratio = (float) Math.min(1.0, Math.max(0.0, rttHistory[i] / max));
            float py = bottom - ratio * (bottom - top);
            if (i == 0) sparkPath.moveTo(px, py);
            else sparkPath.lineTo(px, py);
        }
        sparkPaint.setColor(color);
        c.drawPath(sparkPath, sparkPaint);
    }

    /** Larger RTT chart view used inside the Control Center "网络" tab. */
    static final class SparklineView extends View {
        private final float density;
        private final Paint linePaint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final Paint fillPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final Path linePath = new Path();
        private final Path fillPath = new Path();
        private final double[] samples = new double[30];
        private int count = 0;

        SparklineView(Context ctx) {
            super(ctx);
            this.density = ctx.getResources().getDisplayMetrics().density;
            linePaint.setStyle(Paint.Style.STROKE);
            linePaint.setStrokeWidth(density * 2f);
            linePaint.setStrokeCap(Paint.Cap.ROUND);
            linePaint.setStrokeJoin(Paint.Join.ROUND);
            fillPaint.setStyle(Paint.Style.FILL);
        }

        void push(double value) {
            if (count < samples.length) {
                samples[count++] = value;
            } else {
                System.arraycopy(samples, 1, samples, 0, samples.length - 1);
                samples[samples.length - 1] = value;
            }
            invalidate();
        }

        void reset() {
            count = 0;
            invalidate();
        }

        @Override
        protected void onDraw(Canvas c) {
            if (count < 2) return;
            float w = getWidth();
            float h = getHeight();
            float pad = 4f * density;
            double max = 25.0;
            double latest = samples[count - 1];
            for (int i = 0; i < count; i++) max = Math.max(max, samples[i] * 1.25);
            int color = latest >= 100 ? 0xFFFF453A : (latest >= 40 ? 0xFFFF9F0A : 0xFF30D158);

            linePath.reset();
            fillPath.reset();
            float step = w / (count - 1);
            for (int i = 0; i < count; i++) {
                float x = i * step;
                float y = (h - pad) - (float) (samples[i] / max) * (h - pad * 2);
                if (i == 0) {
                    linePath.moveTo(x, y);
                    fillPath.moveTo(x, h);
                    fillPath.lineTo(x, y);
                } else {
                    linePath.lineTo(x, y);
                    fillPath.lineTo(x, y);
                }
            }
            fillPath.lineTo(w, h);
            fillPath.close();

            fillPaint.setShader(new LinearGradient(
                0, 0, 0, h,
                UiTokens.withAlpha(color, 0x66),
                UiTokens.withAlpha(color, 0x00),
                Shader.TileMode.CLAMP
            ));
            c.drawPath(fillPath, fillPaint);
            linePaint.setColor(color);
            c.drawPath(linePath, linePaint);
        }
    }
}
