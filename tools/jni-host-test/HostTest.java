import com.bshell.sender.BshNative;

import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;

/**
 * Runs the Rust JNI bridge inside a real JVM.
 *
 * Every native method is called, so every entry of the hand written
 * {@code JNINativeInterface} table that the bridge uses is exercised for real.
 * A wrong index does not fail politely — it calls an unrelated JNI function and
 * crashes — so this is the only meaningful check short of a phone.
 *
 * Usage: {@code java HostTest <path to libbshell_android.dll>}
 */
public final class HostTest {

    // ---- protocol constants, mirroring bshell-proto -----------------------
    private static final int KIND_HELLO = 0x01;
    private static final int KIND_HELLO_OK = 0x02;
    private static final int KIND_EXEC = 0x10;
    private static final int KIND_EXIT = 0x32;
    private static final int KIND_STDOUT = 0x30;
    private static final int PROTOCOL_VERSION = 1;

    /** bshell_proto::TIMEOUT_NONE: "never time this command out". */
    private static final int TIMEOUT_NONE = -1; // 0xFFFFFFFF as a signed int

    private static final int EVENT_HELLO_OK = 0;
    private static final int EVENT_STDOUT = 1;
    private static final int EVENT_EXIT = 3;
    private static final int EVENT_PROTOCOL_ERROR = 6;

    private static int checks = 0;

    private static void check(boolean condition, String what) {
        checks++;
        if (!condition) {
            throw new AssertionError("FAILED: " + what);
        }
        System.out.println("  ok  " + what);
    }

    // ---- wire helpers -----------------------------------------------------

    private static void putString(ByteArrayOutputStream out, String s) {
        byte[] bytes = s.getBytes(StandardCharsets.UTF_8);
        putInt(out, bytes.length);
        out.writeBytes(bytes);
    }

    private static void putInt(ByteArrayOutputStream out, int v) {
        out.writeBytes(ByteBuffer.allocate(4).order(ByteOrder.BIG_ENDIAN).putInt(v).array());
    }

    /** One [u32 len][u8 kind][u32 id][body] frame. */
    private static byte[] frame(int id, int kind, byte[] body) {
        ByteBuffer b = ByteBuffer.allocate(4 + 5 + body.length).order(ByteOrder.BIG_ENDIAN);
        b.putInt(5 + body.length);
        b.put((byte) kind);
        b.putInt(id);
        b.put(body);
        return b.array();
    }

    private static byte[] helloOkBody() {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        out.writeBytes(ByteBuffer.allocate(2).order(ByteOrder.BIG_ENDIAN)
                .putShort((short) PROTOCOL_VERSION).array());
        putString(out, "bsh-server 0.1.0");
        putString(out, "windows/x86_64");
        out.write(1); // shell mode
        putString(out, "C:\\");
        putString(out, "cmd.exe");
        return out.toByteArray();
    }

    private static byte[] stdoutBody(String text) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        putString(out, text);
        return out.toByteArray();
    }

    private static byte[] exitBody(int code, long durationMs, int flags) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        putInt(out, code);
        out.writeBytes(ByteBuffer.allocate(8).order(ByteOrder.BIG_ENDIAN).putLong(durationMs).array());
        out.write(flags);
        return out.toByteArray();
    }

    /** [u32 count] then per event: u8 kind, u32 id, i32 code, u8 flags, u32 len, payload. */
    private static List<long[]> parseEvents(byte[] blob) {
        List<long[]> events = new ArrayList<>();
        if (blob.length == 0) {
            return events;
        }
        ByteBuffer b = ByteBuffer.wrap(blob).order(ByteOrder.BIG_ENDIAN);
        int count = b.getInt();
        for (int i = 0; i < count; i++) {
            int kind = b.get() & 0xFF;
            int id = b.getInt();
            int code = b.getInt();
            int flags = b.get() & 0xFF;
            int len = b.getInt();
            byte[] payload = new byte[len];
            b.get(payload);
            long[] record = new long[5 + len];
            record[0] = kind;
            record[1] = id;
            record[2] = code;
            record[3] = flags;
            record[4] = payload.length;
            for (int j = 0; j < len; j++) {
                record[5 + j] = payload[j] & 0xFFL;
            }
            events.add(record);
        }
        if (b.hasRemaining()) {
            throw new AssertionError("event batch had trailing bytes");
        }
        return events;
    }

    private static String payloadText(long[] event) {
        byte[] bytes = new byte[(int) event[4]];
        for (int i = 0; i < bytes.length; i++) {
            bytes[i] = (byte) event[5 + i];
        }
        return new String(bytes, StandardCharsets.UTF_8);
    }

    /** Frames the engine queued, decoded with the shared format. */
    private static List<int[]> frameKinds(byte[] bytes) {
        List<int[]> frames = new ArrayList<>();
        int p = 0;
        while (p < bytes.length) {
            ByteBuffer head = ByteBuffer.wrap(bytes, p, 4).order(ByteOrder.BIG_ENDIAN);
            int len = head.getInt();
            int kind = bytes[p + 4] & 0xFF;
            ByteBuffer idBuf = ByteBuffer.wrap(bytes, p + 5, 4).order(ByteOrder.BIG_ENDIAN);
            frames.add(new int[] {kind, idBuf.getInt(), len});
            p += 4 + len;
        }
        if (p != bytes.length) {
            throw new AssertionError("engine produced a partial frame");
        }
        return frames;
    }

    /**
     * Pull `timeout_ms` out of the first EXEC frame: body is
     * `string cmd`, `u8 has_cwd`, optional `string cwd`, `u32 timeout_ms`.
     */
    private static int execTimeoutMs(byte[] bytes) {
        ByteBuffer b = ByteBuffer.wrap(bytes).order(ByteOrder.BIG_ENDIAN);
        int len = b.getInt();
        int kind = b.get() & 0xFF;
        b.getInt(); // id
        if (kind != KIND_EXEC) {
            throw new AssertionError("expected an EXEC frame, got kind " + kind);
        }
        int cmdLen = b.getInt();
        b.position(b.position() + cmdLen);
        int hasCwd = b.get() & 0xFF;
        if (hasCwd == 1) {
            int cwdLen = b.getInt();
            b.position(b.position() + cwdLen);
        }
        return b.getInt();
    }

    // ---- the actual test --------------------------------------------------

    public static void main(String[] args) {
        if (args.length < 1) {
            System.err.println("usage: HostTest <path to libbshell_android.dll>");
            System.exit(2);
        }
        System.load(args[0]);
        System.out.println("loaded " + args[0]);

        // The zero-argument call proves the symbol bound at all.
        check(BshNative.nativeProtocolVersion() == PROTOCOL_VERSION,
                "nativeProtocolVersion() == " + PROTOCOL_VERSION);

        long handle = BshNative.nativeNew();
        check(handle != 0, "nativeNew() returned a handle");

        // --- handshake -----------------------------------------------------
        check(BshNative.nativeHello(handle, "tok-1234", 0) == 0, "nativeHello queued the handshake");
        byte[] out = BshNative.nativeTakeOut(handle);
        check(out.length > 0, "nativeTakeOut returned the HELLO frame (" + out.length + " bytes)");
        List<int[]> frames = frameKinds(out);
        check(frames.size() == 1, "exactly one frame was queued");
        check(frames.get(0)[0] == KIND_HELLO, "the frame is a HELLO");
        check(frames.get(0)[1] == 0, "HELLO uses correlation id 0");

        // --- HELLO_OK ------------------------------------------------------
        byte[] helloOk = frame(0, KIND_HELLO_OK, helloOkBody());
        check(BshNative.nativeFeed(handle, helloOk) == 1, "nativeFeed decoded one frame");
        check(BshNative.nativeMode(handle) == 1, "nativeMode reported the granted shell mode");

        List<long[]> events = parseEvents(BshNative.nativePoll(handle));
        check(events.size() == 1, "one event was produced");
        check(events.get(0)[0] == EVENT_HELLO_OK, "the event is HELLO_OK");
        // The payload is a key=value contract the Android UI parses to render
        // its own localised labels, so no English prose should leak into it.
        String summary = payloadText(events.get(0));
        check(summary.contains("shell=cmd.exe"), "the summary carries shell=cmd.exe");
        check(summary.contains("mode=shell"), "the summary carries mode=shell");
        for (String line : summary.split("\n")) {
            check(line.contains("="), "summary line is a key=value pair: " + line);
        }
        check(BshNative.nativePoll(handle).length == 0, "polling again returns an empty batch");

        // --- run a command -------------------------------------------------
        int id = BshNative.nativeExec(handle, "echo hi", 1500);
        check(id == 1, "nativeExec returned id 1");
        out = BshNative.nativeTakeOut(handle);
        frames = frameKinds(out);
        check(frames.size() == 1 && frames.get(0)[0] == 0x10, "an EXEC frame was queued");
        check(frames.get(0)[1] == id, "the EXEC frame carries the command id");
        check(execTimeoutMs(out) == 1500, "the EXEC frame carries a 1500 ms timeout");

        // A negative timeout must become the TIMEOUT_NONE sentinel, so a client
        // can explicitly switch the timeout off instead of being forced to
        // accept the server default.
        int id2 = BshNative.nativeExec(handle, "ping -n 30 127.0.0.1", TIMEOUT_NONE);
        check(id2 == 2, "nativeExec accepted a negative timeout");
        out = BshNative.nativeTakeOut(handle);
        check(execTimeoutMs(out) == -1, "a negative timeout became TIMEOUT_NONE on the wire");

        // --- stream the result back ----------------------------------------
        byte[] stdout = frame(id, KIND_STDOUT, stdoutBody("hi\r\n"));
        byte[] exit = frame(id, KIND_EXIT, exitBody(0, 12L, 0));
        byte[] both = new byte[stdout.length + exit.length];
        System.arraycopy(stdout, 0, both, 0, stdout.length);
        System.arraycopy(exit, 0, both, stdout.length, exit.length);
        check(BshNative.nativeFeed(handle, both) == 2, "two frames were decoded from one buffer");

        events = parseEvents(BshNative.nativePoll(handle));
        check(events.size() == 2, "stdout and exit became two events");
        check(events.get(0)[0] == EVENT_STDOUT, "the first event is STDOUT");
        check(payloadText(events.get(0)).equals("hi\r\n"), "the STDOUT payload survived");
        check(events.get(1)[0] == EVENT_EXIT, "the second event is EXIT");
        check(events.get(1)[2] == 0, "the exit code is 0");

        // --- a broken stream reports itself --------------------------------
        check(BshNative.nativeFatal(handle) == 0, "the stream is healthy so far");
        byte[] oversized = ByteBuffer.allocate(4).order(ByteOrder.BIG_ENDIAN)
                .putInt(4 * 1024 * 1024).array();
        BshNative.nativeFeed(handle, oversized);
        check(BshNative.nativeFatal(handle) == 1, "an oversized frame marks the stream fatal");
        String fatal = BshNative.nativeFatalMessage(handle);
        check(fatal != null && fatal.contains("exceeds"),
                "nativeFatalMessage explains why: " + fatal);
        events = parseEvents(BshNative.nativePoll(handle));
        check(events.size() == 1 && events.get(0)[0] == EVENT_PROTOCOL_ERROR,
                "the failure surfaced as a PROTOCOL_ERROR event");

        BshNative.nativeFree(handle);

        // --- error path: FindClass + ThrowNew ------------------------------
        boolean threw = false;
        try {
            BshNative.nativeMode(0);
        } catch (IllegalStateException expected) {
            threw = expected.getMessage() != null && expected.getMessage().contains("engine handle");
        }
        check(threw, "an invalid handle raises IllegalStateException from Rust");

        System.out.println("\nJNI host test passed: " + checks + " checks");
    }
}
