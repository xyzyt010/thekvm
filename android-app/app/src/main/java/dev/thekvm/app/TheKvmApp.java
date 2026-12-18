package dev.thekvm.app;

import android.app.Application;
import android.util.Log;

public class TheKvmApp extends Application {

    private static final String TAG = "TheKvmApp";

    @Override
    public void onCreate() {
        super.onCreate();
        // The engine lives for the whole process; the data directory holds the
        // device identity and the pairing/settings store. Initialise it off
        // the main thread so a slow or failing native load can never hold the
        // splash screen or trigger a startup ANR.
        final String dataDir = getFilesDir().getAbsolutePath();
        final NativeBridge bridge = NativeBridge.get();
        Thread init = new Thread(() -> {
            try {
                Native.nativeInit(dataDir, bridge);
            } catch (Throwable error) {
                Log.e(TAG, "Native engine failed to start", error);
                bridge.setStatus("Engine unavailable: " + error.getClass().getSimpleName());
            }
        }, "kvm-engine-init");
        init.setDaemon(true);
        init.start();
    }
}
