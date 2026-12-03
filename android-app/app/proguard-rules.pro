# The JNI bridge is called by name through Android; keep every native entry
# point and the onEvent callback reachable.
-keepclasseswithmembernames class dev.thekvm.app.Native {
    native <methods>;
}
-keep class dev.thekvm.app.NativeBridge { *; }
-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}
