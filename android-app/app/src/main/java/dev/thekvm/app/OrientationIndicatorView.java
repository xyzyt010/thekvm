package dev.thekvm.app;

import android.animation.Animator;
import android.animation.AnimatorListenerAdapter;
import android.animation.ValueAnimator;
import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.RectF;
import android.util.AttributeSet;
import android.view.MotionEvent;
import android.view.View;
import android.view.animation.AccelerateDecelerateInterpolator;
import android.view.animation.DecelerateInterpolator;

import androidx.annotation.Nullable;

/**
 * Clean, text-free orientation illustration: a symmetric phone silhouette
 * with two curved rotation arrows, echoing Android's auto-rotate icon. It
 * turns smoothly between portrait (0°) and landscape (90°) whenever the
 * trackpad rotation changes. Both ends of the phone use the same colour and
 * bezel so neither side reads as highlighted. The view is purely
 * decorative and never consumes touches from the trackpad underneath.
 */
public class OrientationIndicatorView extends View {

    private static final long ROTATE_DURATION_MS = 520L;
    private static final long PULSE_DURATION_MS = 650L;

    /** Last orientation shown by any instance in this process, so the
     *  animation still plays when the Activity is recreated for a screen
     *  orientation change. */
    private static int sLastShownRotation = -1;

    private final Paint phoneFillPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint phoneStrokePaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint screenPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint arrowPaint = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint arrowHeadPaint = new Paint(Paint.ANTI_ALIAS_FLAG);

    private final Path phonePath = new Path();
    private final Path arrowHeadPath = new Path();
    private final RectF phoneRect = new RectF();
    private final RectF screenRect = new RectF();
    private final RectF arcRect = new RectF();

    private final float density;

    private int rotationPosition; // 0 = portrait, 1 = landscape
    private boolean initialized;
    private float displayAngle;
    private float animationTargetAngle;
    private ValueAnimator rotateAnimator;
    private ValueAnimator pulseAnimator;
    private float pulse;

    public OrientationIndicatorView(Context context) {
        this(context, null);
    }

    public OrientationIndicatorView(Context context, @Nullable AttributeSet attrs) {
        this(context, attrs, 0);
    }

    public OrientationIndicatorView(Context context, @Nullable AttributeSet attrs, int defStyleAttr) {
        super(context, attrs, defStyleAttr);
        density = Math.max(0.1f, context.getResources().getDisplayMetrics().density);

        int purple = context.getColor(R.color.brand_purple);
        int purpleContainer = context.getColor(R.color.brand_purple_container);
        int teal = context.getColor(R.color.brand_teal);
        int background = context.getColor(R.color.bg);

        // Uniform body: same fill and stroke on both ends.
        phoneFillPaint.setStyle(Paint.Style.FILL);
        phoneFillPaint.setColor(purpleContainer);

        phoneStrokePaint.setStyle(Paint.Style.STROKE);
        phoneStrokePaint.setStrokeWidth(dp(1.5f));
        phoneStrokePaint.setStrokeJoin(Paint.Join.ROUND);
        phoneStrokePaint.setColor(purple);

        screenPaint.setStyle(Paint.Style.FILL);
        screenPaint.setColor(background);
        screenPaint.setAlpha(205);

        arrowPaint.setStyle(Paint.Style.STROKE);
        arrowPaint.setStrokeCap(Paint.Cap.ROUND);
        arrowPaint.setStrokeJoin(Paint.Join.ROUND);
        arrowPaint.setColor(teal);

        arrowHeadPaint.setStyle(Paint.Style.FILL);
        arrowHeadPaint.setColor(teal);

        setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_YES);
        setClickable(false);
        setFocusable(false);
        updateContentDescription(0);
    }

    private float dp(float value) {
        return value * density;
    }

    /** Only two positions exist: 0 = portrait, 1 = landscape. */
    private static int normalizePosition(int rotation) {
        if (rotation >= -3 && rotation <= 3) {
            return ((rotation % 4) + 4) % 4 % 2;
        }
        int degrees = ((rotation % 360) + 360) % 360;
        return (Math.round(degrees / 90f) & 1);
    }

    /**
     * Update from {@link AppState#rotation}. The first call on a new view
     * animates from whatever orientation this process last showed (so the
     * transition survives the orientation-change Activity recreation);
     * later calls animate only when the position actually changes.
     */
    public void setTrackpadRotation(int rotation) {
        int position = normalizePosition(rotation);
        if (!initialized) {
            initialized = true;
            rotationPosition = position;
            if (sLastShownRotation >= 0 && sLastShownRotation != position) {
                float from = sLastShownRotation * 90f;
                float to = position * 90f;
                displayAngle = from;
                animationTargetAngle = to;
                sLastShownRotation = position;
                updateContentDescription(position);
                startAnimations(from, to);
            } else {
                displayAngle = position * 90f;
                animationTargetAngle = displayAngle;
                sLastShownRotation = position;
                updateContentDescription(position);
                invalidate();
            }
            return;
        }
        if (position == rotationPosition) {
            return;
        }
        rotationPosition = position;
        sLastShownRotation = position;
        float from = displayAngle;
        float to = position * 90f;
        animationTargetAngle = to;
        updateContentDescription(position);
        startAnimations(from, to);
    }

    private void startAnimations(float from, float to) {
        cancelAnimators();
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

    private void updateContentDescription(int position) {
        setContentDescription(getContext().getString(position == 1
                ? R.string.accessibility_orientation_landscape
                : R.string.accessibility_orientation_portrait));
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
        return false;
    }

    @Override
    protected void onDetachedFromWindow() {
        boolean wasRotating = rotateAnimator != null;
        cancelAnimators();
        if (wasRotating) {
            displayAngle = animationTargetAngle;
        }
        super.onDetachedFromWindow();
    }

    @Override
    protected void onMeasure(int widthMeasureSpec, int heightMeasureSpec) {
        int desiredWidth = (int) Math.ceil(dp(66f));
        int desiredHeight = (int) Math.ceil(dp(44f));
        setMeasuredDimension(
                resolveSize(desiredWidth, widthMeasureSpec),
                resolveSize(desiredHeight, heightMeasureSpec));
    }

    private void drawArrowHead(Canvas canvas, float cx, float cy, float radius,
                               float endDegrees, float headLength, float headHalf) {
        double endRadians = Math.toRadians(endDegrees);
        float cosEnd = (float) Math.cos(endRadians);
        float sinEnd = (float) Math.sin(endRadians);
        float endX = cx + radius * cosEnd;
        float endY = cy + radius * sinEnd;
        // Canvas y grows down: increasing angle moves clockwise.
        float tangentX = -sinEnd;
        float tangentY = cosEnd;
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
    }

    @Override
    protected void onDraw(Canvas canvas) {
        super.onDraw(canvas);
        int width = getWidth();
        int height = getHeight();
        if (width <= 0 || height <= 0) {
            return;
        }
        float cx = width / 2f;
        float cy = height / 2f;
        float minSide = Math.min(width, height);

        float headLength = dp(4.2f) + dp(0.6f) * pulse;
        float headHalf = dp(2.2f) + dp(0.25f) * pulse;

        // Curved rotation arrows (Material screen-rotation silhouette):
        // two symmetric clockwise arcs above and below the phone.
        float arcRadius = minSide / 2f - dp(4.6f) + pulse * dp(1.1f);
        int arrowAlpha = Math.min(255, 150 + Math.round(105f * pulse));
        arrowPaint.setAlpha(arrowAlpha);
        arrowHeadPaint.setAlpha(arrowAlpha);
        arrowPaint.setStrokeWidth(dp(1.8f) + dp(0.7f) * pulse);
        arcRect.set(cx - arcRadius, cy - arcRadius, cx + arcRadius, cy + arcRadius);
        float arcSweep = 92f;
        canvas.drawArc(arcRect, -152f, arcSweep, false, arrowPaint);
        drawArrowHead(canvas, cx, cy, arcRadius, -152f + arcSweep, headLength, headHalf);
        canvas.drawArc(arcRect, 28f, arcSweep, false, arrowPaint);
        drawArrowHead(canvas, cx, cy, arcRadius, 28f + arcSweep, headLength, headHalf);

        // Symmetric phone silhouette, rotated to the current orientation.
        canvas.save();
        canvas.translate(cx, cy);
        // Subtle breathing scale on the pulse, independent of rotation.
        float scale = 1f + 0.025f * pulse;
        canvas.scale(scale, scale);
        canvas.rotate(displayAngle);
        float phoneHeight = arcRadius * 1.32f;
        float phoneWidth = phoneHeight * 0.62f;
        float phoneCorner = phoneWidth * 0.27f;
        phoneRect.set(-phoneWidth / 2f, -phoneHeight / 2f,
                phoneWidth / 2f, phoneHeight / 2f);
        phonePath.reset();
        phonePath.addRoundRect(phoneRect, phoneCorner, phoneCorner, Path.Direction.CW);
        canvas.drawPath(phonePath, phoneFillPaint);
        canvas.drawPath(phonePath, phoneStrokePaint);

        // Inner screen inset equally on both ends (same bezel colour on
        // top and bottom — no highlighted end).
        float insetX = dp(1.9f);
        float insetY = dp(2.6f);
        screenRect.set(
                -phoneWidth / 2f + insetX,
                -phoneHeight / 2f + insetY,
                phoneWidth / 2f - insetX,
                phoneHeight / 2f - insetY);
        float screenCorner = Math.max(dp(1.5f), phoneCorner - insetX);
        canvas.drawRoundRect(screenRect, screenCorner, screenCorner, screenPaint);
        canvas.restore();
    }
}
