package dev.propel.renew;

import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.List;
import java.util.Random;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/**
 * The generators that chose their own seed, which are the ones to renew. One that was given a seed is
 * meant to repeat itself, so it is never touched.
 *
 * <p>The rewritten constructors and {@code setSeed} methods of {@link Random} and {@link SecureRandom}
 * call this ({@link Rewriter}), on any thread and in hot code: nothing here locks or throws.
 */
public final class Unseeded {
    private static final Set<Object> ALL = ConcurrentHashMap.newKeySet();
    private static final ReferenceQueue<Random> GONE = new ReferenceQueue<>();

    private Unseeded() {}

    /** {@code random} has been made without a seed. */
    public static void made(Random random) {
        try {
            for (Reference<?> gone; (gone = GONE.poll()) != null; ) ALL.remove(gone);
            // It reads the kernel's generator, which Propel reseeds.
            if (random instanceof SecureRandom s && s.getAlgorithm().startsWith("NativePRNG")) return;
            ALL.add(new Entry(random));
        } catch (Throwable ignored) {
            // A subclass that isn't constructed yet, or no memory: the caller gets its generator.
        }
    }

    /** {@code random} has been given a seed. */
    public static void seeded(Random random) {
        try {
            if (ALL.isEmpty()) return;
            // Only SHA1PRNG repeats itself for a seed; to any other it is one more source.
            if (random instanceof SecureRandom s && !s.getAlgorithm().equals("SHA1PRNG")) return;
            ALL.remove(new Key(random));
        } catch (Throwable ignored) {
            // As above.
        }
    }

    /** Gives each a fresh seed; how many took one. */
    static int renew(Entropy entropy) {
        // Seeding removes them, so they are collected first and put back.
        List<Random> randoms = new ArrayList<>();
        for (Object entry : ALL) {
            Random random = ((Entry) entry).get();
            if (random != null) randoms.add(random);
        }
        int renewed = 0;
        for (Random random : randoms) {
            try {
                if (random instanceof SecureRandom secure) secure.setSeed(entropy.bytes(32));
                else random.setSeed(entropy.nextLong());
                renewed++;
            } catch (Throwable ignored) {
                // ThreadLocalRandom's only instance, or a subclass that takes no seed.
            }
            made(random);
        }
        return renewed;
    }

    /** Found by the generator's identity, and gone with it. */
    private static final class Entry extends WeakReference<Random> {
        private final int hash;

        Entry(Random random) {
            super(random, GONE);
            hash = System.identityHashCode(random);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object other) {
            if (this == other) return true;
            Random random = get();
            return random != null && other instanceof Entry entry && entry.refersTo(random);
        }
    }

    /** Looks an {@link Entry} up without making a reference that the collector has to follow. */
    private record Key(Random random) {
        @Override
        public int hashCode() {
            return System.identityHashCode(random);
        }

        @Override
        public boolean equals(Object other) {
            return other instanceof Entry entry && entry.refersTo(random);
        }
    }
}
