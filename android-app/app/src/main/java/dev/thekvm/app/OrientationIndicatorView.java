package dev.thekvm.app;

import android.animation.Animator;
import android.animation.AnimatorListenerAdapter;
import android.animation.ValueAnimator;
import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.RectF;
import android.graphics.Typeface;
import android.util.AttributeSet;
import android.util.DisplayMetrics;
import android.util.TypedValue;
import android.view.MotionEvent;
import android.view.View;
import android.view.animation.AccelerateDecelerateInterpolator;
import android.view.animation.DecelerateInterpolator;

import androidx.annotation.Nullable;

/**
 * Compact strip above the trackpad showing which way the trackpad is rotated.
 * A squircle phone silhouette, a clockwise rotation arrow and the current
 * 0/90/180/270 degree readout are drawn directly with Canvas paths, so the
 * illustration stays crisp at every density and needs no bitmap asset.
 *
 * The phone turns clockwise (or the shortest way for an out-of-band jump)
 * whenever the engine's rotation state changes. Repeated state snapshots with
 * the same rotation are ignored, so a state refresh never restarts the
 * animation.
 */
public class OrientationIndicatorView extends View {

    private static final long ROTATE_DURATION_MS = 560L;
    private static final long PULSE_DURATION_MS = 650L;

    private final Paint stripPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint stripOutlinePaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint phoneFillPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint phoneStrokePaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint topMarkerPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint homeMarkerPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint arrowPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint arrowHeadPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint captionPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint degreePaint = new Paint(Paint.ANTI_ALIAS_FLAG);

    private final Path phonePath = new Path();
    private final Path arrowHeadPath = new Path();
    private final RectF stripRect = new RectF();
    private final RectF phoneRect = new RectF();
    private final RectF arcRect = new RectF();

    private final float density;
    private final String captionText;

    /** Logical target orientation, 0..3 quarter turns. */
    private int rotationQuarter;
    private boolean hasRotation;
    /** Animated clockwise screen angle; may accumulate past 360 while turning. */
    private float displayAngle;
    /** Continuous target angle matching the last state update. */
    private float animationTargetAngle;
    private ValueAnimator rotateAnimator;
    private ValueAnimator pulseAnimator;
    private float pulse;
    private String degreeText;

    public OrientationIndicatorView(Context context) {
        this(context, null);
    }

    public OrientationIndicatorView(Context context, @Nullable AttributeSet attrs) {
        this(context, attrs, 0);
    }

    public OrientationIndicatorView(Context context, @Nullable AttributeSet attrs, int defStyleAttr) {
        super(context, attrs, defStyleAttr);
        DisplayMetrics metrics = context.getResources().getDisplayMetrics();
        density = Math.max(0.1f, metrics.density);
        // Keep the two tiny readout lines inside the fixed 44dp strip even at
        // large system font scales; TalkBack gets the full description.
        float scaledDensity = TypedValue.applyDimension(
                TypedValue.COMPLEX_UNIT_SP, 1f, metrics);
        float textDensity = Math.min(scaledDensity, density * 1.2f);
        captionText = context.getString(R.string.orientation_caption);
        degreeText = context.getString(R.string.orientation_degrees, 0);

        int surface = context.getColor(R.color.surface);
        int outline = context.getColor(R.color.outline);
        int purple = context.getColor(R.color.brand_purple);
        int purpleContainer = context.getColor(R.color.brand_purple_container);
        int teal = context.getColor(R.color.brand_teal);
        int text = context.getColor(R.color.text);
        int muted = context.getColor(R.color.muted);

        stripPaint.setStyle(Paint.Style.FILL);
        stripPaint.setColor(surface);

        stripOutlinePaint.setStyle(Paint.Style.STROKE);
        stripOutlinePaint.setStrokeWidth(dp(1f));
        stripOutlinePaint.setColor(outline);
        stripOutlinePaint.setAlpha(170);

        phoneFillPaint.setStyle(Paint.Style.FILL);
        phoneFillPaint.setColor(purpleContainer);

        phoneStrokePaint.setStyle(Paint.Style.STROKE);
        phoneStrokePaint.setStrokeWidth(dp(1.4f));
        phoneStrokePaint.setStrokeJoin(Paint.Join.ROUND);
        phoneStrokePaint.setColor(purple);

        topMarkerPaint.setStyle(Paint.Style.STROKE);
        topMarkerPaint.setStrokeWidth(dp(1.7f));
        topMarkerPaint.setStrokeCap(Paint.Cap.ROUND);
        topMarkerPaint.setColor(teal);

        homeMarkerPaint.setStyle(Paint.Style.STROKE);
        homeMarkerPaint.setStrokeWidth(dp(1.3f));
        homeMarkerPaint.setStrokeCap(Paint.Cap.ROUND);
        homeMarkerPaint.setColor(muted);
        homeMarkerPaint.setAlpha(190);

        arrowPaint.setStyle(Paint.Style.STROKE);
        arrowPaint.setStrokeCap(Paint.Cap.ROUND);
        arrowPaint.setStrokeJoin(Paint.Join.ROUND);
        arrowPaint.setColor(teal);

        arrowHeadPaint.setStyle(Paint.Style.FILL);
        arrowHeadPaint.setColor(teal);

        captionPaint.setColor(muted);
        captionPaint.setTextSize(textDensity * 10f);
        captionPaint.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL));

        degreePaint.setColor(text);
        degreePaint.setTextSize(textDensity * 15f);
        degreePaint.setTypeface(Typeface.DEFAULT_BOLD);

        setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_YES);
        // Purely illustrative overlay: never steal a trackpad gesture.
        setClickable(false);
        setFocusable(false);
        updateLabels(0);
    }

    private float dp(float value) {
        return value * density;
    }

    /** Engine values are quarter turns 0..3; also accept degree values 0/90/180/270. */
    private static int normalizeQuarter(int rotation) {
        if (rotation >= -3 && rotation <= 3) {
            return ((rotation % 4) + 4) % 4;
        }
        int degrees = ((rotation % 360) + 360) % 360;
        return Math.round(degrees / 90f) & 3;
    }

    /**
     * Update the illustrated orientation from {@link AppState#rotation}.
     * The first call initializes without animating; later calls animate only
     * when the normalized orientation actually changes.
     */
    public void setTrackpadRotation(int rotation) {
        int quarter = normalizeQuarter(rotation);
        if (!hasRotation) {
            hasRotation = true;
            rotationQuarter = quarter;
            displayAngle = quarter * 90f;
            animationTargetAngle = displayAngle;
            updateLabels(quarter * 90);
            invalidate();
            return;
        }
        if (quarter == rotationQuarter) {
            return;
        }

        int deltaQuarter = (quarter - rotationQuarter + 4) & 3;
        rotationQuarter = quarter;
        // Native cycles +1 (clockwise). If state jumps by 3 quarters, turn
        // the shorter counter-clockwise quarter instead of a long spin.
        float step = deltaQuarter == 3 ? -90f : deltaQuarter * 90f;

        float from = displayAngle;
        float to = animationTargetAngle + step;
        cancelAnimators();
        animationTargetAngle = to;
        updateLabels(quarter * 90);

        rotateAnimator = ValueAnimator.ofFloat(0f, 1f);
        rotateAnimator.setDuration(ROTATE_DURATION_MS);
        rotateAnimator.setInterpolator(new AccelerateDecelerateInterpolator());
        rotateAnimator.addUpdateListener(animation -> {
            float fraction = (float) animation.getAnimatedValue();
            displayAngle = from + (to - from) * fraction;
            invalidate();
        });
        rotateAnimator.addListener(new AnimatorListenerAdapter() {
            @Override
            public void onAnimationEnd(Animator animation) {
                displayAngle = to;
                rotateAnimator = null;
                invalidate();
            }
        });
        rotateAnimator.start();

        pulse = 0f;
        pulseAnimator = ValueAnimator.ofFloat(0f, 1f);
        pulseAnimator.setDuration(PULSE_DURATION_MS);
        pulseAnimator.setInterpolator(new DecelerateInterpolator());
        pulseAnimator.addUpdateListener(animation -> {
            float fraction = (float) animation.getAnimatedValue();
            pulse = (float) Math.sin(Math.PI * fraction);
            invalidate();
        });
        pulseAnimator.addListener(new AnimatorListenerAdapter() {
            @Override
            public void onAnimationEnd(Animator animation) {
                pulse = 0f;
                pulseAnimator = null;
                invalidate();
            }
        });
        pulseAnimator.start();
        invalidate();
    }

    private void updateLabels(int degrees) {
        Context context = getContext();
        degreeText = context.getString(R.string.orientation_degrees, degrees);
        setContentDescription(context.getString(R.string.accessibility_orientation, degrees));
    }

    private void cancelAnimators() {
        if (rotateAnimator != null) {
            rotateAnimator.removeAllUpdateListeners();
            rotateAnimator.removeAllListeners();
            rotateAnimator.cancel();
            rotateAnimator = null;
        }
        if (pulseAnimator != null) {
            pulseAnimator.removeAllUpdateListeners();
            pulseAnimator.removeAllListeners();
            pulseAnimator.cancel();
            pulseAnimator = null;
        }
        pulse = 0f;
    }

    @Override
    public boolean onTouchEvent(MotionEvent event) {
        // Return false so taps/drags starting over the indicator fall
        // through to the TrackpadView underneath.
        return false;
    }

    @Override
    protected void onDetachedFromWindow() {
        boolean wasRotating = rotateAnimator != null;
        float target = animationTargetAngle;
        cancelAnimators();
        if (wasRotating && hasRotation) {
            displayAngle = target;
        }
        super.onDetachedFromWindow();
    }

    @Override
    protected void onMeasure(int widthMeasureSpec, int heightMeasureSpec) {
        int desiredWidth = (int) Math.ceil(dp(180f));
        int desiredHeight = (int) Math.ceil(dp(44f));
        setMeasuredDimension(
                resolveSize(desiredWidth, widthMeasureSpec),
                resolveSize(desiredHeight, heightMeasureSpec));
    }

    @Override
    protected void onDraw(Canvas canvas) {
        super.onDraw(canvas);
        int width = getWidth();
        int height = getHeight();
        if (width <= 0 || height <= 0) {
            return;
        }
        float w = width;
        float h = height;

        float inset = dp(0.5f);
        float stripRadius = dp(14f);
        stripRect.set(inset, inset, w - inset, h - inset);
        canvas.drawRoundRect(stripRect, stripRadius, stripRadius, stripPaint);
        canvas.drawRoundRect(stripRect, stripRadius, stripRadius, stripOutlinePaint);

        float artSize = dp(44f);
        float textGap = dp(8f);
        float captionWidth = captionPaint.measureText(captionText);
        float degreeWidth = degreePaint.measureText(degreeText);
        float textWidth = Math.max(captionWidth, degreeWidth);
        float totalWidth = artSize + textGap + textWidth;
        float startX = Math.max(dp(10f), (w - totalWidth) / 2f);

        float cx = startX + artSize / 2f;
        float cy = h / 2f;
        float arcRadius = Math.min(dp(18f), cy - dp(4f)) + pulse * dp(0.8f);

        // Curved clockwise rotation arrow around the phone.
        int arrowAlpha = Math.min(255, 150 + Math.round(105f * pulse));
        arrowPaint.setAlpha(arrowAlpha);
        arrowHeadPaint.setAlpha(arrowAlpha);
        arrowPaint.setStrokeWidth(dp(1.7f) + dp(0.8f) * pulse);
        arcRect.set(cx - arcRadius, cy - arcRadius, cx + arcRadius, cy + arcRadius);
        float arcStart = -90f;
        float arcSweep = 300f;
        canvas.drawArc(arcRect, arcStart, arcSweep, false, arrowPaint);

        double endRadians = Math.toRadians(arcStart + arcSweep);
        float cosEnd = (float) Math.cos(endRadians);
        float sinEnd = (float) Math.sin(endRadians);
        float endX = cx + arcRadius * cosEnd;
        float endY = cy + arcRadius * sinEnd;
        // Canvas y grows down, so this tangent points clockwise.
        float tangentX = -sinEnd;
        float tangentY = cosEnd;
        float headLength = dp(4.3f) + dp(0.7f) * pulse;
        float headHalf = dp(2.1f) + dp(0.3f) * pulse;
        arrowHeadPath.reset();
        arrowHeadPath.moveTo(endX + tangentX * headLength, endY + tangentY * headLength);
        arrowHeadPath.lineTo(
                endX - tangentX * dp(0.2f) + cosEnd * headHalf,
                endY - tangentY * dp(0.2f) + sinEnd * headHalf);
        arrowHeadPath.lineTo(
                endX - tangentX * dp(0.2f) - cosEnd * headHalf,
                endY - tangentY * dp(0.2f) - sinEnd * headHalf);
        arrowHeadPath.close();
        canvas.drawPath(arrowHeadPath, arrowHeadPaint);

        // Squircle phone silhouette, rotated to the current trackpad state.
        canvas.save();
        canvas.translate(cx, cy);
        canvas.rotate(displayAngle);
        float phoneWidth = dp(16.5f);
        float phoneHeight = dp(26.5f);
        float phoneCorner = dp(6f);
        phoneRect.set(-phoneWidth / 2f, -phoneHeight / 2f,
                phoneWidth / 2f, phoneHeight / 2f);
        phonePath.reset();
        phonePath.addRoundRect(phoneRect, phoneCorner, phoneCorner, Path.Direction.CW);
        canvas.drawPath(phonePath, phoneFillPaint);
        canvas.drawPath(phonePath, phoneStrokePaint);
        // Teal earpiece at the phone's top edge makes 0 vs 180 degrees obvious.
        float markerY = -phoneHeight / 2f + dp(3.3f);
        canvas.drawLine(-dp(2.8f), markerY, dp(2.8f), markerY, topMarkerPaint);
        float homeY = phoneHeight / 2f - dp(3.2f);
        canvas.drawLine(-dp(2.2f), homeY, dp(2.2f), homeY, homeMarkerPaint);
        canvas.restore();

        // Small caption and bold degree readout beside the illustration.
        Paint.FontMetrics captionMetrics = captionPaint.getFontMetrics();
        Paint.FontMetrics degreeMetrics = degreePaint.getFontMetrics();
        float captionHeight = captionMetrics.descent - captionMetrics.ascent;
        float degreeHeight = degreeMetrics.descent - degreeMetrics.ascent;
        float lineGap = dp(0.5f);
        float totalTextHeight = captionHeight + lineGap + degreeHeight;
        float textTop = cy - totalTextHeight / 2f;
        float textX = startX + artSize + textGap;
        canvas.drawText(captionText, textX, textTop - captionMetrics.ascent, captionPaint);
        canvas.drawText(degreeText, textX,
                textTop + captionHeight + lineGap - degreeMetrics.ascent, degreePaint);
    }
}
