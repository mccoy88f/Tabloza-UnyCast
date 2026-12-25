package live.tabloza.unycast.airplaytest;

/** Blocking calls into UnyCast; each returns `{"ok": …}` or `{"code": …, "message": …}`. */
final class Native {
    static { System.loadLibrary("airplaytest"); }

    private Native() {}

    static native String init(String log);
    static native String discover();
    static native String pairStart(String endpoint);
    static native String pairFinish(String code);
    static native String start(String endpoint, String credentials, boolean mirror, int delayMs,
                               byte[] video, byte[] audio);
    static native String status();
    static native String stop();
}
