package dev.propel.renew;

import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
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
    /** How many that are gone are forgotten for each new one: more than one, so that they can't pile up. */
    private static final int FORGOTTEN_PER_NEW = 4;

    private static final Set<Entry> ALL = ConcurrentHashMap.newKeySet();
    private static final ReferenceQueue<Random> GONE = new ReferenceQueue<>();

    private Unseeded() {}

    /** {@code random} has been made without a seed. */
    public static void made(Random random) {
        try {
            // Not all at once: after a collection there may be a hundred thousand, and this may be the
            // server's thread.
            for (int i = 0; i < FORGOTTEN_PER_NEW; i++) {
                Reference<?> gone = GONE.poll();
                if (gone == null) break;
                ALL.remove(gone);
            }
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
        Map<Class<?>, Boolean> takesSeeds = new HashMap<>();
        for (Entry entry : ALL) {
            Random random = entry.get();
            if (random != null && takesSeeds.computeIfAbsent(random.getClass(), Unseeded::hasOwnState)) {
                randoms.add(random);
            }
        }
        int renewed = 0;
        for (Random random : randoms) {
            try {
                if (random instanceof SecureRandom secure) secure.setSeed(entropy.bytes(32));
                else random.setSeed(entropy.nextLong());
                renewed++;
            } catch (Throwable ignored) {
                // A provider that takes no seed: it goes on as it is.
            }
            made(random);
        }
        return renewed;
    }

    /**
     * Whether a {@code type}'s numbers come from the state that {@link Random} or {@link SecureRandom}
     * keeps. A subclass with a {@code setSeed} of its own may draw them from somewhere else: CraftBukkit
     * wraps the generator of a chunk, which the world's seed decides, and {@code Random()} ran for that
     * wrapper without one. Whether it was given a seed can't be told, so it keeps what it has.
     */
    private static boolean hasOwnState(Class<?> type) {
        boolean secure = SecureRandom.class.isAssignableFrom(type);
        Class<?> base = secure ? SecureRandom.class : Random.class;
        try {
            return type.getMethod("setSeed", secure ? byte[].class : long.class).getDeclaringClass() == base;
        } catch (ReflectiveOperationException | LinkageError e) {
            return false;
        }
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
