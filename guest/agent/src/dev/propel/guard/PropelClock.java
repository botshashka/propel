package dev.propel.guard;

/**
 * Scheduling clock for java.util.Timer, loaded by the BOOTSTRAP loader (the rewritten java.base
 * classes call it). It is a monotonic timeline that reads like wall time at agent start:
 *   millis() = nanoTime()/1e6 + BASE.
 * A CLOCK_REALTIME step (snapshot restore + vsock wall-clock set, NTP step, gVisor restore) does not
 * move it, so fixed-rate tasks never "catch up" on a jump - and a backward step never stalls them.
 * Real elapsed time (GC pauses, CPU starvation) still advances it, so ordinary JDK fixed-rate
 * catch-up semantics for genuine lateness are preserved.
 */
public final class PropelClock {
    private static final long BASE = System.currentTimeMillis() - Math.floorDiv(System.nanoTime(), 1_000_000L);

    private PropelClock() {}

    /** Replaces System.currentTimeMillis() inside Timer / TimerThread. */
    public static long millis() { return Math.floorDiv(System.nanoTime(), 1_000_000L) + BASE; }

    /** wall - timeline: how far CLOCK_REALTIME has been stepped since agent start. */
    public static long skew() { return System.currentTimeMillis() - millis(); }

    /** Replaces Date.getTime() in Timer's Date-based schedule methods: wall date -> timeline. */
    public static long fromDate(java.util.Date d) {
        long t = d.getTime();                 // keeps the NPE contract for a null Date
        return t < 0 ? t : t - skew();        // keeps the IllegalArgumentException contract for t < 0
    }

    /** Wraps TimerTask.scheduledExecutionTime(): timeline -> wall, so tardiness checks keep working. */
    public static long toWall(long t) { return t + skew(); }
}
