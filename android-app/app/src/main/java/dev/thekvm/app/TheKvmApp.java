package dev.thekvm.app;

import android.app.Application;

public class TheKvmApp extends Application {

    @Override
    public void onCreate() {
        super.onCreate();
        // The engine lives for the whole process; the data directory holds the
        // device identity and the pairing/settings store.
        Native.nativeInit(getFilesDir().getAbsolutePath(), NativeBridge.get());
    }
}
