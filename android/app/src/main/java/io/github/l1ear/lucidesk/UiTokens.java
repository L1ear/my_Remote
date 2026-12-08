package io.github.l1ear.lucidesk;

import android.content.Context;
import android.content.res.Configuration;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.ColorFilter;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.PixelFormat;
import android.graphics.RadialGradient;
import android.graphics.Rect;
import android.graphics.RectF;
import android.graphics.Shader;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.view.Gravity;
import android.view.View;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;

/**
 * Fusion Style (Apple Glass x Material 3) design tokens and crisp vector icon drawables,
 * aligned with design/apple_ui_preview.html mobile screens.
 */
final class UiTokens {
    final boolean dark;
    final int accent;
    final int accentSoft;
    final int bgBase;
    final int glassStrong;
    final int glassCard;
    final int glassTab;
    final int fill;
    final int fill2;
    final int sep;
    final int glassStroke;
    final int label;
    final int label2;
    final int label3;
    final int green;
    final int greenSoft;
    final int orange;
    final int orangeSoft;
    final int red;
    final int redSoft;
    final int darkHudBg;
    final int darkHudCard;
    final int darkHudStroke;

    private UiTokens(boolean dark, String accentKey) {
        this.dark = dark;
        this.green = dark ? 0xFF30D158 : 0xFF34C759;
        this.greenSoft = dark ? 0x2930D158 : 0x1F34C759;
        this.orange = dark ? 0xFFFF9F0A : 0xFFFF9500;
        this.orangeSoft = dark ? 0x2EFF9F0A : 0x24FF9500;
        this.red = dark ? 0xFFFF453A : 0xFFFF3B30;
        this.redSoft = dark ? 0x33FF453A : 0x22FF3B30;
        this.accent = resolveAccent(dark, accentKey);
        this.accentSoft = withAlpha(this.accent, dark ? 0x34 : 0x22);

        if (dark) {
            this.bgBase = 0xFF121318;
            this.glassStrong = 0xD824262E;
            this.glassCard = 0xCC24262E;
            this.glassTab = 0xE622242C;
            this.fill = 0x3D787880;
            this.fill2 = 0x29787880;
            this.sep = 0x70545458;
            this.glassStroke = 0x24FFFFFF;
            this.label = 0xEBFFFFFF;
            this.label2 = 0x9EEBEBF5;
            this.label3 = 0x5CEBEBF5;
        } else {
            this.bgBase = 0xFFF4F5F8;
            this.glassStrong = 0xE8FFFFFF;
            this.glassCard = 0xDCFFFFFF;
            this.glassTab = 0xEBFFFFFF;
            this.fill = 0x1F787880;
            this.fill2 = 0x14787880;
            this.sep = 0x243C3C43;
            this.glassStroke = 0xCCFFFFFF;
            this.label = 0xFF1D1D1F;
            this.label2 = 0xB83C3C43;
            this.label3 = 0x733C3C43;
        }
        this.darkHudBg = 0xD91A1C22;
        this.darkHudCard = 0x1FFFFFFF;
        this.darkHudStroke = 0x29FFFFFF;
    }

    static UiTokens resolve(Context ctx, String themeMode, String accentKey) {
        boolean dark;
        if ("dark".equals(themeMode)) {
            dark = true;
        } else if ("light".equals(themeMode)) {
            dark = false;
        } else {
            int night = ctx.getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
            dark = night == Configuration.UI_MODE_NIGHT_YES;
        }
        return new UiTokens(dark, accentKey);
    }

    private static int resolveAccent(boolean dark, String key) {
        if (key == null) return dark ? 0xFF0A84FF : 0xFF007AFF;
        return switch (key) {
            case "purple" -> dark ? 0xFFBF5AF2 : 0xFFAF52DE;
            case "pink" -> dark ? 0xFFFF375F : 0xFFFF2D55;
            case "orange" -> dark ? 0xFFFF9F0A : 0xFFFF9500;
            case "green" -> dark ? 0xFF30D158 : 0xFF34C759;
            case "graphite" -> dark ? 0xFF98989D : 0xFF8E8E93;
            default -> dark ? 0xFF0A84FF : 0xFF007AFF;
        };
    }

    static int withAlpha(int color, int alpha) {
        return (color & 0x00FFFFFF) | ((alpha & 0xFF) << 24);
    }

    static int dp(Context ctx, float dp) {
        return Math.round(ctx.getResources().getDisplayMetrics().density * dp);
    }

    static float dpf(Context ctx, float dp) {
        return ctx.getResources().getDisplayMetrics().density * dp;
    }

    GradientDrawable rounded(Context ctx, int fillColor, float radiusDp, int strokeColor, float strokeDp) {
        GradientDrawable d = new GradientDrawable();
        d.setShape(GradientDrawable.RECTANGLE);
        d.setColor(fillColor);
        d.setCornerRadius(dpf(ctx, radiusDp));
        if (strokeDp > 0f && strokeColor != 0) {
            d.setStroke(Math.max(1, dp(ctx, strokeDp)), strokeColor);
        }
        return d;
    }

    GradientDrawable card(Context ctx, float radiusDp) {
        return rounded(ctx, glassStrong, radiusDp, dark ? glassStroke : sep, 0.75f);
    }

    GradientDrawable pill(Context ctx, int fillColor, int strokeColor) {
        return rounded(ctx, fillColor, 999f, strokeColor, strokeColor == 0 ? 0f : 0.75f);
    }

    GradientDrawable scanHeroBg(Context ctx) {
        int start = withAlpha(accent, dark ? 0x44 : 0x26);
        int end = glassStrong;
        GradientDrawable d = new GradientDrawable(
            GradientDrawable.Orientation.TL_BR,
            new int[] {start, end}
        );
        d.setCornerRadius(dpf(ctx, 20f));
        d.setStroke(Math.max(1, dp(ctx, 0.75f)), dark ? glassStroke : withAlpha(accent, 0x33));
        return d;
    }

    GradientDrawable iconBadge(Context ctx, int topColor, int bottomColor, float radiusDp) {
        GradientDrawable d = new GradientDrawable(
            GradientDrawable.Orientation.TOP_BOTTOM,
            new int[] {topColor, bottomColor}
        );
        d.setCornerRadius(dpf(ctx, radiusDp));
        return d;
    }

    Drawable auroraBackground() {
        return new Drawable() {
            private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);

            @Override
            public void draw(Canvas canvas) {
                Rect b = getBounds();
                if (b.isEmpty()) return;
                paint.setShader(null);
                paint.setColor(bgBase);
                canvas.drawRect(b, paint);

                float w = b.width();
                float h = b.height();
                paint.setShader(new RadialGradient(
                    w * 0.12f, h * 0.04f, Math.max(w, h) * 0.62f,
                    withAlpha(accent, dark ? 0x30 : 0x1E), 0x00000000, Shader.TileMode.CLAMP
                ));
                canvas.drawRect(b, paint);

                paint.setShader(new RadialGradient(
                    w * 0.94f, h * 0.90f, Math.max(w, h) * 0.56f,
                    dark ? 0x285E5CE6 : 0x1E5AC8FA, 0x00000000, Shader.TileMode.CLAMP
                ));
                canvas.drawRect(b, paint);
            }

            @Override public void setAlpha(int alpha) {}
            @Override public void setColorFilter(ColorFilter cf) {}
            @Override public int getOpacity() { return PixelFormat.OPAQUE; }
        };
    }

    /** Stylized miniature desktop wallpaper preview for online PC cards. */
    Drawable deviceThumb(Context ctx, String osHint) {
        final float r = dpf(ctx, 12f);
        final String os = osHint == null ? "Windows" : osHint;
        return new Drawable() {
            private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);
            private final Path clip = new Path();

            @Override
            public void draw(Canvas canvas) {
                Rect b = getBounds();
                if (b.isEmpty()) return;
                RectF rf = new RectF(b);
                clip.reset();
                clip.addRoundRect(rf, r, r, Path.Direction.CW);
                int save = canvas.save();
                canvas.clipPath(clip);

                int[] colors;
                if ("macOS".equalsIgnoreCase(os)) {
                    colors = new int[] {0xFFF7A35C, 0xFFE2507A, 0xFF5E3BC2};
                } else if ("Linux".equalsIgnoreCase(os)) {
                    colors = new int[] {0xFFE95420, 0xFF77216F, 0xFF2C001E};
                } else {
                    colors = new int[] {0xFF1E5BD8, 0xFF0D2C7A, 0xFF0A1A40};
                }
                paint.setShader(new LinearGradient(0, 0, rf.width(), rf.height(), colors, null, Shader.TileMode.CLAMP));
                canvas.drawRect(rf, paint);
                paint.setShader(null);

                // Mini light & dark desktop windows inside preview
                paint.setColor(0xDEFFFFFF);
                float mw1L = rf.width() * 0.16f;
                float mw1T = rf.height() * 0.22f;
                canvas.drawRoundRect(new RectF(mw1L, mw1T, mw1L + rf.width() * 0.44f, mw1T + rf.height() * 0.48f),
                    r * 0.35f, r * 0.35f, paint);

                paint.setColor(0xD81E1E22);
                float mw2L = rf.width() * 0.46f;
                float mw2T = rf.height() * 0.34f;
                canvas.drawRoundRect(new RectF(mw2L, mw2T, mw2L + rf.width() * 0.38f, mw2T + rf.height() * 0.44f),
                    r * 0.35f, r * 0.35f, paint);

                // Taskbar / Dock
                if ("macOS".equalsIgnoreCase(os)) {
                    paint.setColor(0x5AFFFFFF);
                    canvas.drawRoundRect(new RectF(rf.width() * 0.30f, rf.height() - dp(ctx, 11),
                        rf.width() * 0.70f, rf.height() - dp(ctx, 4)), dp(ctx, 3), dp(ctx, 3), paint);
                } else {
                    paint.setColor(0x8A14141E);
                    canvas.drawRect(0, rf.height() - dp(ctx, 10), rf.width(), rf.height(), paint);
                }
                canvas.restoreToCount(save);
            }

            @Override public void setAlpha(int alpha) {}
            @Override public void setColorFilter(ColorFilter cf) {}
            @Override public int getOpacity() { return PixelFormat.TRANSLUCENT; }
        };
    }

    /** Compact status dot view (green/orange/gray). */
    View statusDot(Context ctx, int color, int sizeDp) {
        View dot = new View(ctx);
        int px = dp(ctx, sizeDp);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(px, px);
        lp.gravity = Gravity.CENTER_VERTICAL;
        dot.setLayoutParams(lp);
        dot.setBackground(pill(ctx, color, 0));
        return dot;
    }

    /** Crisp custom-drawn Apple-style switch toggle. */
    static final class PillSwitch extends View {
        private boolean checked;
        private int onColor;
        private int offColor;
        private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);

        PillSwitch(Context ctx, boolean initial, int onColor, int offColor) {
            super(ctx);
            this.checked = initial;
            this.onColor = onColor;
            this.offColor = offColor;
            setMinimumWidth(dp(ctx, 44));
            setMinimumHeight(dp(ctx, 26));
        }

        void setChecked(boolean value) {
            if (checked != value) {
                checked = value;
                invalidate();
            }
        }

        boolean isChecked() {
            return checked;
        }

        void updateColors(int onColor, int offColor) {
            this.onColor = onColor;
            this.offColor = offColor;
            invalidate();
        }

        @Override
        protected void onMeasure(int widthMeasureSpec, int heightMeasureSpec) {
            setMeasuredDimension(dp(getContext(), 44), dp(getContext(), 26));
        }

        @Override
        protected void onDraw(Canvas canvas) {
            float w = getWidth();
            float h = getHeight();
            float r = h / 2f;
            paint.setColor(checked ? onColor : offColor);
            canvas.drawRoundRect(new RectF(0, 0, w, h), r, r, paint);
            float pad = dp(getContext(), 2.5f);
            float knobR = r - pad;
            float cx = checked ? (w - pad - knobR) : (pad + knobR);
            paint.setColor(Color.WHITE);
            canvas.drawCircle(cx, r, knobR, paint);
        }
    }

    /** Crisp 24x24 viewport vector icon renderer matching apple_ui_preview.html SF Symbols. */
    static ImageView iconView(Context ctx, String name, int sizeDp, int tintColor) {
        ImageView iv = new ImageView(ctx);
        int px = dp(ctx, sizeDp);
        iv.setLayoutParams(new LinearLayout.LayoutParams(px, px));
        iv.setImageDrawable(vectorIcon(name, tintColor));
        return iv;
    }

    static Drawable vectorIcon(String name, int tintColor) {
        return new Drawable() {
            private final Paint stroke = new Paint(Paint.ANTI_ALIAS_FLAG);
            private final Paint fill = new Paint(Paint.ANTI_ALIAS_FLAG);

            {
                stroke.setStyle(Paint.Style.STROKE);
                stroke.setStrokeCap(Paint.Cap.ROUND);
                stroke.setStrokeJoin(Paint.Join.ROUND);
                stroke.setColor(tintColor);
                fill.setStyle(Paint.Style.FILL);
                fill.setColor(tintColor);
            }

            @Override
            public void draw(Canvas c) {
                Rect b = getBounds();
                if (b.isEmpty()) return;
                float s = Math.min(b.width(), b.height()) / 24f;
                int saved = c.save();
                c.translate(b.left + (b.width() - 24f * s) / 2f, b.top + (b.height() - 24f * s) / 2f);
                c.scale(s, s);
                stroke.setStrokeWidth(1.85f);
                drawGlyph(c, name, stroke, fill);
                c.restoreToCount(saved);
            }

            @Override public void setAlpha(int alpha) { stroke.setAlpha(alpha); fill.setAlpha(alpha); }
            @Override public void setColorFilter(ColorFilter cf) { stroke.setColorFilter(cf); fill.setColorFilter(cf); }
            @Override public int getOpacity() { return PixelFormat.TRANSLUCENT; }
        };
    }

    private static void drawGlyph(Canvas c, String name, Paint p, Paint f) {
        if (name == null) return;
        switch (name) {
            case "desktop" -> {
                c.drawRoundRect(new RectF(2.5f, 3.5f, 21.5f, 16.5f), 2.5f, 2.5f, p);
                c.drawLine(8.5f, 20.5f, 15.5f, 20.5f, p);
                c.drawLine(12f, 16.5f, 12f, 20.5f, p);
            }
            case "scan" -> {
                Path path = new Path();
                path.moveTo(4, 8); path.lineTo(4, 5.5f); path.lineTo(8, 5.5f);
                path.moveTo(16, 5.5f); path.lineTo(20, 5.5f); path.lineTo(20, 8);
                path.moveTo(20, 16); path.lineTo(20, 18.5f); path.lineTo(16, 18.5f);
                path.moveTo(8, 18.5f); path.lineTo(4, 18.5f); path.lineTo(4, 16);
                c.drawPath(path, p);
                c.drawLine(6.5f, 12f, 17.5f, 12f, p);
            }
            case "folder" -> {
                Path path = new Path();
                path.moveTo(3, 7.5f);
                path.quadTo(3, 5, 5.5f, 5);
                path.lineTo(9.2f, 5);
                path.lineTo(11.2f, 7);
                path.lineTo(18.5f, 7);
                path.quadTo(21, 7, 21, 9.5f);
                path.lineTo(21, 17.5f);
                path.quadTo(21, 20, 18.5f, 20);
                path.lineTo(5.5f, 20);
                path.quadTo(3, 20, 3, 17.5f);
                path.close();
                c.drawPath(path, p);
            }
            case "gear" -> {
                c.drawCircle(12, 12, 3.2f, p);
                c.drawCircle(12, 12, 7.4f, p);
                for (int i = 0; i < 8; i++) {
                    double a = Math.PI * i / 4.0;
                    float x1 = (float) (12 + Math.cos(a) * 7.4);
                    float y1 = (float) (12 + Math.sin(a) * 7.4);
                    float x2 = (float) (12 + Math.cos(a) * 9.8);
                    float y2 = (float) (12 + Math.sin(a) * 9.8);
                    c.drawLine(x1, y1, x2, y2, p);
                }
            }
            case "search" -> {
                c.drawCircle(11, 11, 6.8f, p);
                c.drawLine(16.2f, 16.2f, 20.5f, 20.5f, p);
            }
            case "sliders" -> {
                c.drawLine(4, 7, 13.5f, 7, p);
                c.drawLine(18.5f, 7, 20, 7, p);
                c.drawCircle(16, 7, 2.3f, p);
                c.drawLine(4, 17, 7.5f, 17, p);
                c.drawLine(12.5f, 17, 20, 17, p);
                c.drawCircle(10, 17, 2.3f, p);
            }
            case "command" -> {
                c.drawRoundRect(new RectF(8.5f, 8.5f, 15.5f, 15.5f), 1.5f, 1.5f, p);
                c.drawCircle(6.2f, 6.2f, 2.4f, p);
                c.drawCircle(17.8f, 6.2f, 2.4f, p);
                c.drawCircle(6.2f, 17.8f, 2.4f, p);
                c.drawCircle(17.8f, 17.8f, 2.4f, p);
            }
            case "fit" -> {
                Path path = new Path();
                path.moveTo(4, 9); path.lineTo(4, 4.5f); path.lineTo(9, 4.5f);
                path.moveTo(15, 4.5f); path.lineTo(20, 4.5f); path.lineTo(20, 9);
                path.moveTo(20, 15); path.lineTo(20, 19.5f); path.lineTo(15, 19.5f);
                path.moveTo(9, 19.5f); path.lineTo(4, 19.5f); path.lineTo(4, 15);
                c.drawPath(path, p);
            }
            case "x" -> {
                c.drawLine(6.5f, 6.5f, 17.5f, 17.5f, p);
                c.drawLine(17.5f, 6.5f, 6.5f, 17.5f, p);
            }
            case "check" -> {
                Path path = new Path();
                path.moveTo(5, 12.5f);
                path.lineTo(9.8f, 17.2f);
                path.lineTo(19, 7.5f);
                c.drawPath(path, p);
            }
            case "chevR" -> {
                Path path = new Path();
                path.moveTo(9, 6); path.lineTo(15, 12); path.lineTo(9, 18);
                c.drawPath(path, p);
            }
            case "eye" -> {
                Path path = new Path();
                path.moveTo(2.5f, 12);
                path.quadTo(12, 4.5f, 21.5f, 12);
                path.quadTo(12, 19.5f, 2.5f, 12);
                c.drawPath(path, p);
                c.drawCircle(12, 12, 2.8f, p);
            }
            case "eyeOff" -> {
                Path path = new Path();
                path.moveTo(3, 12);
                path.quadTo(12, 5.5f, 21, 12);
                path.moveTo(3, 12);
                path.quadTo(12, 18.5f, 21, 12);
                c.drawPath(path, p);
                c.drawLine(4.5f, 19.5f, 19.5f, 4.5f, p);
            }
            case "mouse" -> {
                c.drawRoundRect(new RectF(6.5f, 3, 17.5f, 21), 5.5f, 5.5f, p);
                c.drawLine(12, 6.8f, 12, 10.5f, p);
            }
            case "lock" -> {
                c.drawRoundRect(new RectF(5, 10.5f, 19, 20.5f), 2.5f, 2.5f, p);
                c.drawArc(new RectF(8, 5, 16, 14), 180, 180, false, p);
            }
            case "unlock" -> {
                c.drawRoundRect(new RectF(5, 10.5f, 19, 20.5f), 2.5f, 2.5f, p);
                c.drawArc(new RectF(8, 5, 16, 14), 180, 140, false, p);
            }
            case "cad" -> {
                c.drawRoundRect(new RectF(3, 5.5f, 21, 18.5f), 3, 3, p);
                c.drawLine(7, 10, 9.5f, 10, p);
                c.drawLine(11, 10, 13.5f, 10, p);
                c.drawLine(15, 10, 17.5f, 10, p);
                c.drawLine(8, 14.5f, 16, 14.5f, p);
            }
            case "zap" -> {
                Path path = new Path();
                path.moveTo(13, 2.5f);
                path.lineTo(4.5f, 13.5f);
                path.lineTo(11.5f, 13.5f);
                path.lineTo(10.5f, 21.5f);
                path.lineTo(19.5f, 10.5f);
                path.lineTo(12.5f, 10.5f);
                path.close();
                c.drawPath(path, p);
            }
            case "network" -> {
                c.drawCircle(12, 5.5f, 2.4f, p);
                c.drawCircle(5.5f, 18, 2.4f, p);
                c.drawCircle(18.5f, 18, 2.4f, p);
                c.drawLine(12, 8, 12, 12, p);
                c.drawLine(12, 12, 7.2f, 16.2f, p);
                c.drawLine(12, 12, 16.8f, 16.2f, p);
            }
            case "pulse" -> {
                Path path = new Path();
                path.moveTo(3, 12);
                path.lineTo(7, 12);
                path.lineTo(9.5f, 6);
                path.lineTo(14.5f, 18);
                path.lineTo(17, 12);
                path.lineTo(21, 12);
                c.drawPath(path, p);
            }
            case "copy" -> {
                c.drawRoundRect(new RectF(8.5f, 8.5f, 20, 20), 2.5f, 2.5f, p);
                Path path = new Path();
                path.moveTo(15.5f, 8.5f);
                path.lineTo(15.5f, 6);
                path.quadTo(15.5f, 4, 13.5f, 4);
                path.lineTo(6, 4);
                path.quadTo(4, 4, 4, 6);
                path.lineTo(4, 13.5f);
                path.quadTo(4, 15.5f, 6, 15.5f);
                path.lineTo(8.5f, 15.5f);
                c.drawPath(path, p);
            }
            case "globe" -> {
                c.drawCircle(12, 12, 8.8f, p);
                c.drawLine(3.5f, 12, 20.5f, 12, p);
                c.drawOval(new RectF(8.2f, 3.2f, 15.8f, 20.8f), p);
            }
            case "key" -> {
                c.drawCircle(8, 15, 4.2f, p);
                c.drawLine(11.2f, 11.8f, 19.5f, 3.5f, p);
                c.drawLine(16.2f, 6.8f, 19, 9.6f, p);
            }
            case "arrowDown" -> {
                c.drawLine(12, 4, 12, 19, p);
                Path path = new Path();
                path.moveTo(6.5f, 13.5f); path.lineTo(12, 19); path.lineTo(17.5f, 13.5f);
                c.drawPath(path, p);
            }
            case "arrowUp" -> {
                c.drawLine(12, 20, 12, 5, p);
                Path path = new Path();
                path.moveTo(6.5f, 10.5f); path.lineTo(12, 5); path.lineTo(17.5f, 10.5f);
                c.drawPath(path, p);
            }
            case "appearance" -> {
                c.drawCircle(12, 12, 8.8f, p);
                c.drawArc(new RectF(3.2f, 3.2f, 20.8f, 20.8f), -90, 180, true, f);
            }
            case "display" -> {
                c.drawRoundRect(new RectF(2.5f, 4, 21.5f, 16.5f), 2.2f, 2.2f, p);
                c.drawLine(9, 20, 15, 20, p);
            }
            case "refresh" -> {
                c.drawArc(new RectF(4.2f, 4.2f, 19.8f, 19.8f), 25, 300, false, p);
                Path path = new Path();
                path.moveTo(19.5f, 4.5f); path.lineTo(19.5f, 9.2f); path.lineTo(14.8f, 9.2f);
                c.drawPath(path, p);
            }
            case "win" -> {
                c.drawRect(3.5f, 4.5f, 11, 11.2f, f);
                c.drawRect(12.5f, 3.8f, 20.5f, 11.2f, f);
                c.drawRect(3.5f, 12.6f, 11, 19.2f, f);
                c.drawRect(12.5f, 12.6f, 20.5f, 20.2f, f);
            }
            case "apple" -> {
                c.drawCircle(12, 14, 5.5f, f);
                c.drawLine(12, 8, 14.5f, 4.5f, p);
            }
            case "plus" -> {
                c.drawLine(12, 5, 12, 19, p);
                c.drawLine(5, 12, 19, 12, p);
            }
            default -> c.drawCircle(12, 12, 6, p);
        }
    }

    /** Create a rounded colored icon square used in Settings rows. */
    LinearLayout settingsIconSquare(Context ctx, String iconName, int topColor, int bottomColor) {
        LinearLayout box = new LinearLayout(ctx);
        int px = dp(ctx, 28);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(px, px);
        lp.gravity = Gravity.CENTER_VERTICAL;
        box.setLayoutParams(lp);
        box.setGravity(Gravity.CENTER);
        box.setBackground(iconBadge(ctx, topColor, bottomColor, 8f));
        box.addView(iconView(ctx, iconName, 16, Color.WHITE));
        return box;
    }

    TextView labelView(Context ctx, String text, float sp, int color, boolean bold) {
        TextView tv = new TextView(ctx);
        tv.setText(text);
        tv.setTextSize(sp);
        tv.setTextColor(color);
        if (bold) tv.setTypeface(android.graphics.Typeface.DEFAULT_BOLD);
        return tv;
    }
}
