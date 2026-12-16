package dev.propel.renew;

import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import java.util.List;
import java.util.Random;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.atomic.AtomicLong;

/**
 * The state that the JDK keeps outside of any {@link Random}: each thread's
 * {@link ThreadLocalRandom}, which is Kotlin's default {@code Random}, too, and the counters that new
 * generators take their seeds from. {@link Renewer} opens the packages for it.
 */
final class JavaGenerators {
    private static final String[] WITH_A_DEFAULT_SEED = {
        "java.util.SplittableRandom",
        "jdk.internal.random.L32X64MixRandom", // RandomGenerator.getDefault()
        "jdk.internal.random.L64X128MixRandom",
        "jdk.internal.random.L64X128StarStarRandom",
        "jdk.internal.random.L64X256MixRandom",
        "jdk.internal.random.L64X1024MixRandom",
        "jdk.internal.random.L128X128MixRandom",
        "jdk.internal.random.L128X256MixRandom",
        "jdk.internal.random.L128X1024MixRandom",
        "jdk.internal.random.Xoroshiro128PlusPlus",
        "jdk.internal.random.Xoshiro256PlusPlus",
    };

    private final VarHandle threadSeed;
    private final AtomicLong randomSeeds;
    private final List<AtomicLong> seeds = new ArrayList<>();

    JavaGenerators() throws ReflectiveOperationException {
        threadSeed = MethodHandles.privateLookupIn(Thread.class, MethodHandles.lookup())
                .findVarHandle(Thread.class, "threadLocalRandomSeed", long.class);
        randomSeeds = counter(Random.class);
        seeds.add(counter(ThreadLocalRandom.class));
        for (String name : WITH_A_DEFAULT_SEED) seeds.add(counter(Class.forName(name)));
    }

    /** The only static {@link AtomicLong} of {@code type}, whose name differs from class to class. */
    private static AtomicLong counter(Class<?> type) throws ReflectiveOperationException {
        for (Field field : type.getDeclaredFields()) {
            if (field.getType() != AtomicLong.class || !Modifier.isStatic(field.getModifiers())) continue;
            field.setAccessible(true);
            return (AtomicLong) field.get(null);
        }
        throw new NoSuchFieldException(type.getName() + " has no counter for its seeds");
    }

    /** How many threads got a seed. */
    int renew(Entropy entropy) throws Exception {
        for (AtomicLong seed : seeds) seed.set(entropy.nextLong());
        // Each is the last one times a constant, so that an even one would end at 0.
        randomSeeds.set(entropy.nextLong() | 1);
        Thread[] threads = threads();
        // A thread that draws at this moment writes back the successor of the seed that it had read.
        // It won't do so twice.
        for (int round = 0; round < 2; round++) {
            for (Thread thread : threads) threadSeed.setVolatile(thread, entropy.nextLong());
        }
        return threads.length;
    }

    /** Every live platform thread. Nothing lists the virtual ones. */
    private static Thread[] threads() {
        ThreadGroup root = Thread.currentThread().getThreadGroup();
        while (root.getParent() != null) root = root.getParent();
        Thread[] found = new Thread[root.activeCount() + 64];
        int count;
        while ((count = root.enumerate(found)) == found.length) found = new Thread[found.length * 2];
        Thread[] threads = new Thread[count];
        System.arraycopy(found, 0, threads, 0, count);
        return threads;
    }
}
