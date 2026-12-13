package dev.thekvm.app;

import android.content.Context;
import android.util.AttributeSet;
import android.view.MotionEvent;
import android.view.View;

/**
 * The trackpad surface. Coordinates are converted to DP before they
 * reach the engine: a finger centimetre is ~63dp on every device, so
 * the pointer mapping (and the user's speed slider) means the same
 * thing on a 200dpi tablet and a 440dpi phone. The engine owns the
 * tap / drag / scroll / pinch / crossing state machine.
 */
public class TrackpadView extends View {

    public interface Listener {
        void onFirstTouch();
    }

    public interface PadSizeListener {
        void onPadSize(float widthDp, float heightDp);
    }

    private Listener listener;
    private PadSizeListener padSizeListener;
    private boolean twoFinger;
    private float startSpan = 1f;
    private boolean touched;
    private final float density;

    public TrackpadView(Context context) {
        super(context);
        density = Math.max(0.1f, context.getResources().getDisplayMetrics().density);
    }

    public TrackpadView(Context context, AttributeSet attrs) {
        super(context, attrs);
        density = Math.max(0.1f, context.getResources().getDisplayMetrics().density);
    }

    public void setListener(Listener listener) {
        this.listener = listener;
    }

    public void setPadSizeListener(PadSizeListener listener) {
        this.padSizeListener = listener;
        // Width is zero until first layout; onSizeChanged covers that,
        // but report immediately when a size already exists.
        if (listener != null && getWidth() > 0) {
            listener.onPadSize(getWidth() / density, getHeight() / density);
        }
    }

    @Override
    protected void onSizeChanged(int w, int h, int oldw, int oldh) {
        super.onSizeChanged(w, h, oldw, oldh);
        if (padSizeListener != null && w > 0 && h > 0) {
            padSizeListener.onPadSize(w / density, h / density);
        }
    }

    private float dpX(MotionEvent event, int index) {
        return event.getX(index) / density;
    }

    private float dpY(MotionEvent event, int index) {
        return event.getY(index) / density;
    }

    @Override
    public boolean onTouchEvent(MotionEvent event) {
        if (!touched) {
            touched = true;
            if (listener != null) {
                listener.onFirstTouch();
            }
        }
        switch (event.getActionMasked()) {
            case MotionEvent.ACTION_DOWN: {
                Native.nativeTrackpad(0, dpX(event, 0), dpY(event, 0), event.getPointerId(0),
                        event.getEventTime());
                break;
            }
            case MotionEvent.ACTION_POINTER_DOWN: {
                int index = event.getActionIndex();
                Native.nativeTrackpad(0, dpX(event, index), dpY(event, index),
                        event.getPointerId(index), event.getEventTime());
                if (event.getPointerCount() == 2) {
                    twoFinger = true;
                    // A tiny initial span turns normal finger jitter into a
                    // huge scale change; floor it so pinch starts smooth.
                    startSpan = Math.max(40f * density, span(event));
                    Native.nativeGestureStart(centerX(event), centerY(event));
                }
                break;
            }
            case MotionEvent.ACTION_MOVE: {
                if (twoFinger && event.getPointerCount() >= 2) {
                    // Replay batched history with real panel timestamps,
                    // same as one-finger: frame-only updates made scroll
                    // chunkier on 120Hz panels.
                    for (int h = 0; h < event.getHistorySize(); h++) {
                        Native.nativeGestureUpdate(histCenterX(event, h), histCenterY(event, h),
                                histSpan(event, h) / startSpan, event.getHistoricalEventTime(h));
                    }
                    Native.nativeGestureUpdate(centerX(event), centerY(event),
                            span(event) / startSpan, event.getEventTime());
                } else if (event.getPointerCount() == 1) {
                    // Deliver every batched sample, not just the last one:
                    // a 120Hz touch panel packs several moves into one
                    // MotionEvent, and dropping the history loses both
                    // distance and shape (the "input doesn't go properly"
                    // feel on fast drags).
                    for (int h = 0; h < event.getHistorySize(); h++) {
                        Native.nativeTrackpad(2, event.getHistoricalX(0, h) / density,
                                event.getHistoricalY(0, h) / density, event.getPointerId(0),
                                event.getHistoricalEventTime(h));
                    }
                    Native.nativeTrackpad(2, dpX(event, 0), dpY(event, 0), event.getPointerId(0),
                            event.getEventTime());
                }
                break;
            }
            case MotionEvent.ACTION_POINTER_UP: {
                // Dropping from two fingers to one ends the scroll/pinch and
                // clears the engine's finger set so the survivor can move the
                // pointer again without a phantom tap.
                if (twoFinger && event.getPointerCount() <= 2) {
                    Native.nativeGestureEnd();
                    Native.nativeTrackpad(3, 0f, 0f, 0, event.getEventTime());
                    twoFinger = false;
                }
                break;
            }
            case MotionEvent.ACTION_UP: {
                if (twoFinger) {
                    Native.nativeGestureEnd();
                    Native.nativeTrackpad(3, 0f, 0f, 0, event.getEventTime());
                    twoFinger = false;
                } else {
                    Native.nativeTrackpad(1, dpX(event, 0), dpY(event, 0),
                            event.getPointerId(0), event.getEventTime());
                }
                break;
            }
            case MotionEvent.ACTION_CANCEL: {
                Native.nativeGestureEnd();
                Native.nativeTrackpad(3, 0f, 0f, 0, event.getEventTime());
                twoFinger = false;
                break;
            }
            default:
                break;
        }
        return true;
    }

    private static float span(MotionEvent event) {
        return (float) Math.hypot(
                event.getX(0) - event.getX(1),
                event.getY(0) - event.getY(1));
    }

    private float centerX(MotionEvent event) {
        return (event.getX(0) + event.getX(1)) / 2f / density;
    }

    private float centerY(MotionEvent event) {
        return (event.getY(0) + event.getY(1)) / 2f / density;
    }

    private float histCenterX(MotionEvent event, int h) {
        return (event.getHistoricalX(0, h) + event.getHistoricalX(1, h)) / 2f / density;
    }

    private float histCenterY(MotionEvent event, int h) {
        return (event.getHistoricalY(0, h) + event.getHistoricalY(1, h)) / 2f / density;
    }

    private float histSpan(MotionEvent event, int h) {
        return (float) Math.hypot(
                event.getHistoricalX(0, h) - event.getHistoricalX(1, h),
                event.getHistoricalY(0, h) - event.getHistoricalY(1, h));
    }
}
