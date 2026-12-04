package dev.thekvm.app;

import android.content.Context;
import android.util.AttributeSet;
import android.view.MotionEvent;
import android.view.View;

/**
 * The trackpad surface. It does no gesture interpretation of its own: raw
 * pointers are forwarded to the engine, which owns the tap / drag / scroll /
 * pinch state machine (the same one proven in the Slint build). One finger
 * feeds the pointer; two fingers switch to the centre/scale gesture feed.
 */
public class TrackpadView extends View {

    public interface Listener {
        void onFirstTouch();
    }

    private Listener listener;
    private boolean twoFinger;
    private float startSpan = 1f;
    private boolean touched;

    public TrackpadView(Context context) {
        super(context);
    }

    public TrackpadView(Context context, AttributeSet attrs) {
        super(context, attrs);
    }

    public void setListener(Listener listener) {
        this.listener = listener;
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
                Native.nativeTrackpad(0, event.getX(0), event.getY(0), event.getPointerId(0));
                break;
            }
            case MotionEvent.ACTION_POINTER_DOWN: {
                int index = event.getActionIndex();
                Native.nativeTrackpad(0, event.getX(index), event.getY(index),
                        event.getPointerId(index));
                if (event.getPointerCount() == 2) {
                    twoFinger = true;
                    // A tiny initial span turns normal finger jitter into a
                    // huge scale change; floor it so pinch starts smooth.
                    startSpan = Math.max(40f, span(event));
                    Native.nativeGestureStart(centerX(event), centerY(event));
                }
                break;
            }
            case MotionEvent.ACTION_MOVE: {
                if (twoFinger && event.getPointerCount() >= 2) {
                    Native.nativeGestureUpdate(centerX(event), centerY(event),
                            span(event) / startSpan);
                } else if (event.getPointerCount() == 1) {
                    // Deliver every batched sample, not just the last one:
                    // a 120Hz touch panel packs several moves into one
                    // MotionEvent, and dropping the history loses both
                    // distance and shape (the "input doesn't go properly"
                    // feel on fast drags).
                    for (int h = 0; h < event.getHistorySize(); h++) {
                        Native.nativeTrackpad(2, event.getHistoricalX(0, h),
                                event.getHistoricalY(0, h), event.getPointerId(0));
                    }
                    Native.nativeTrackpad(2, event.getX(0), event.getY(0), event.getPointerId(0));
                }
                break;
            }
            case MotionEvent.ACTION_POINTER_UP: {
                // Dropping from two fingers to one ends the scroll/pinch and
                // clears the engine's finger set so the survivor can move the
                // pointer again without a phantom tap.
                if (twoFinger && event.getPointerCount() <= 2) {
                    Native.nativeGestureEnd();
                    Native.nativeTrackpad(3, 0f, 0f, 0);
                    twoFinger = false;
                }
                break;
            }
            case MotionEvent.ACTION_UP: {
                if (twoFinger) {
                    Native.nativeGestureEnd();
                    Native.nativeTrackpad(3, 0f, 0f, 0);
                    twoFinger = false;
                } else {
                    Native.nativeTrackpad(1, event.getX(0), event.getY(0),
                            event.getPointerId(0));
                }
                break;
            }
            case MotionEvent.ACTION_CANCEL: {
                Native.nativeGestureEnd();
                Native.nativeTrackpad(3, 0f, 0f, 0);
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

    private static float centerX(MotionEvent event) {
        return (event.getX(0) + event.getX(1)) / 2f;
    }

    private static float centerY(MotionEvent event) {
        return (event.getY(0) + event.getY(1)) / 2f;
    }
}
