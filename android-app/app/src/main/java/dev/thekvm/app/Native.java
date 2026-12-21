package dev.thekvm.app;

/**
 * Entry points into the Rust engine (libkvm_android_jni.so). The engine owns
 * the QUIC link, pairing, and every gesture decision; this class is only the
 * thin JNI veneer. All methods are safe to call from the UI thread except the
 * connect/stop calls, which the engine itself moves off-thread.
 */
final class Native {

    static {
        System.loadLibrary("kvm_android_jni");
    }

    private Native() {}

    static native void nativeInit(String dataDir, NativeBridge bridge);

    static native void nativeConnect(String address, String fingerprint, String name, boolean known);

    static native void nativeStop(String fingerprint);

    static native void nativeSwitch(String fingerprint);

    static native void nativeForget(String fingerprint);

    /** kind: 0 = down, 1 = up, 2 = move, 3 = cancel. timeMs is the
     *  panel's own event timestamp (MotionEvent.getEventTime /
     *  getHistoricalEventTime) so batched samples get true velocity. */
    static native void nativeTrackpad(int kind, float x, float y, int finger, long timeMs);

    static native void nativeGestureStart(float x, float y);

    static native void nativeGestureUpdate(float x, float y, float scale, long timeMs);

    static native void nativeGestureEnd();

    /** button: 0 = left, 1 = right. */
    static native void nativeClick(int button);

    /** Panel density scan for auto-sensitivity normalization. */
    static native void nativeSetDensity(float density);

    /** Live pad size in dp: the other half of per-desktop auto-calibration. */
    static native void nativeSetPadSize(float widthDp, float heightDp);

    static native void nativeSetPointerSpeed(float value);

    static native void nativeSetScrollSpeed(float value);

    static native void nativeSetNaturalScroll(boolean value);

    static native void nativeCycleRotation();

    /** Set the single supported orientation: 0 = portrait, 1 = landscape (90°). */
    static native void nativeSetRotation(int rotation);

    static native void nativeSetPasteMode(boolean value);

    /** @return false when no computer is live (Java keeps the text). */
    static native boolean nativeSendText(String text);

    /** +1 = next connected computer, -1 = previous (crossing). */
    static native void nativeSwitchNext(int direction);
}
