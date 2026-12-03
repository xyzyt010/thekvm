# TheKVM — Android controller (Java + XML Views + Material 3)

A controller-only Android app: it drives Windows/Linux machines running
TheKVM and never controls another phone. Unlike the legacy Rust+Slint build,
the UI here is **Java with XML layouts and Material 3 components**, chosen for
a small, sharp footprint and native platform look. The networking, pairing and
gesture engine is the same Rust core every other TheKVM build uses, reached
over JNI.

## Why this shape

- **Java + XML Views + Material 3** keeps the JVM UI layer cheap: no Compose
  runtime, no Skia object graph. The measured PSS delta over the previous
  native/software-renderer build comes almost entirely from ART + AndroidX,
  not from a UI framework.
- **Rust core kept via JNI.** Re-implementing QUIC/TLS in Kotlin (Cronet/Netty)
  is the single biggest PSS cost on Android. The Rust `.so` is ~2.4 MB and its
  dirty pages stay small.

## Layout

```
android-app/                         Gradle project (AGP 9, compileSdk 36)
  build.gradle, settings.gradle, gradle.properties, local.properties
  app/build.gradle                   namespace dev.thekvm.app, Java 17, view binding
  app/src/main/AndroidManifest.xml
  app/src/main/res/                  Material 3 theme, colors, layouts, icons
  app/src/main/java/dev/thekvm/app/
    Native.java                      the 16 JNI entry points
    NativeBridge.java                JSON snapshot fan-out to the main thread
    AppState.java / Device.java      parsed engine state
    TheKvmApp.java                   calls nativeInit once per process
    MainActivity.java                bottom-bar host, follows the engine phase
    DevicesFragment/Adapter          discovered + remembered computers
    TrackpadFragment/TrackpadView    gesture surface + clicks + typing
    SettingsFragment                 pointer/scroll speed, natural scroll, paste, rotation

kvm-android-jni/                     Rust cdylib (the JNI engine)
  src/lib.rs                         UI-agnostic controller ported from kvm-android
```

## Build

```
# from the repo root; needs the Android SDK + NDK and a Gradle distribution
powershell -ExecutionPolicy Bypass -File dist\build-android-app.ps1            # debug
powershell -ExecutionPolicy Bypass -File dist\build-android-app.ps1 -Release   # signed release
```

The script builds the Rust core for `arm64-v8a` + `x86_64` with `cargo-ndk`
into `app/src/main/jniLibs`, then runs the Gradle assemble task. The release
build signs with `kvm-android/release.keystore`.

## Engine contract

`Native.nativeInit(dataDir, bridge)` starts the engine and binds the
`NativeBridge`. The engine then pushes one JSON snapshot per state change to
`NativeBridge.onEvent(String)`; the UI never polls. Gestures are forwarded raw
(`nativeTrackpad` / `nativeGesture*`) and interpreted in Rust, so the tap,
press-and-hold drag, two-finger scroll, pinch and two-finger tap behave exactly
like the desktop controller.
