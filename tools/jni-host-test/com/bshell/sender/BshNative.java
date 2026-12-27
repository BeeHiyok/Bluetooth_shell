package com.bshell.sender;

/**
 * Mirrors the Kotlin object of the same name in the Android app.
 *
 * The JNI symbol name depends only on the declaring class and the method name,
 * so loading the very same {@code libbshell_android} into a desktop JVM binds
 * the exact native functions the phone will call. That is how the hand written
 * function table gets verified without a device.
 */
public final class BshNative {
    private BshNative() {}

    public static native int nativeProtocolVersion();

    public static native long nativeNew();

    public static native void nativeFree(long handle);

    public static native int nativeHello(long handle, String token, int mode);

    public static native int nativeExec(long handle, String cmd, int timeoutMs);

    public static native void nativeCancel(long handle, int id);

    public static native int nativePing(long handle);

    public static native void nativeBye(long handle, String reason);

    public static native int nativeFeed(long handle, byte[] data);

    public static native byte[] nativeTakeOut(long handle);

    public static native byte[] nativePoll(long handle);

    public static native int nativeFatal(long handle);

    public static native String nativeFatalMessage(long handle);

    public static native int nativeMode(long handle);
}
