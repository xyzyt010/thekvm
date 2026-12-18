package dev.thekvm.app;

import android.os.Handler;
import android.os.Looper;

import java.util.concurrent.CopyOnWriteArrayList;

/**
 * Receives JSON state snapshots from the Rust engine and fans them out to the
 * UI on the main thread. The engine calls {@link #onEvent(String)} from a
 * background thread, so listeners are always invoked on the main thread.
 */
public final class NativeBridge {

    public interface Listener {
        void onState(AppState state);
    }

    private static final NativeBridge INSTANCE = new NativeBridge();

    public static NativeBridge get() {
        return INSTANCE;
    }

    private final CopyOnWriteArrayList<Listener> listeners = new CopyOnWriteArrayList<>();
    private final Handler main = new Handler(Looper.getMainLooper());
    private volatile AppState state = AppState.empty();

    private NativeBridge() {}

    public void addListener(Listener listener) {
        listeners.add(listener);
        listener.onState(state);
    }

    public void removeListener(Listener listener) {
        listeners.remove(listener);
    }

    public AppState state() {
        return state;
    }

    /** Surface a native startup failure instead of leaving the UI on "Starting…". */
    public void setStatus(String status) {
        final AppState next = AppState.withStatus(status);
        state = next;
        main.post(() -> {
            for (Listener listener : listeners) {
                listener.onState(next);
            }
        });
    }

    /** Called from native code. Must stay public for the JNI lookup. */
    public void onEvent(String json) {
        final AppState parsed = AppState.fromJson(json);
        state = parsed;
        main.post(() -> {
            for (Listener listener : listeners) {
                listener.onState(parsed);
            }
        });
    }
}
