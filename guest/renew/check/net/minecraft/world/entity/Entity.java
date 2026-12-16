package net.minecraft.world.entity;

import net.minecraft.util.RandomSource;

/** Stands in for Paper's, with its generator that takes one seed, for {@code RenewCheck}. */
public class Entity {
    public static RandomSource SHARED_RANDOM = new Shared();

    public static int refused;

    private static final class Shared extends Source {
        private boolean locked;

        @Override
        public void setSeed(long seed) {
            if (locked) {
                refused++;
            } else {
                super.setSeed(seed);
                locked = true;
            }
        }
    }

    /** Paper's {@code ThreadUnsafeRandom}: no {@link java.util.Random}, and it belongs to one thread. */
    public static class Source implements RandomSource {
        private long value = 1;
        public Thread seededOn;

        @Override
        public void setSeed(long seed) {
            seededOn = Thread.currentThread();
            value = (seed ^ 0x5DEECE66DL) & ((1L << 48) - 1);
        }

        @Override
        public void consumeCount(int count) {}

        @Override
        public long nextLong() {
            value = (value * 0x5DEECE66DL + 0xBL) & ((1L << 48) - 1);
            return value;
        }

        /** What {@link #nextLong} will answer, as long as nobody renews it. */
        public long peek() {
            long before = value;
            long next = nextLong();
            value = before;
            return next;
        }
    }

    /** Another server's: nothing tells which of the two numbers is which. */
    public static final class TwoNumbers extends Source {
        private long other = 2;

        @Override
        public long nextLong() {
            return super.nextLong() + other;
        }
    }
}
