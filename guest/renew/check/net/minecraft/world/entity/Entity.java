package net.minecraft.world.entity;

import java.util.Random;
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

    /** Like Minecraft's, it is no {@link Random}, and belongs to one thread. */
    public static class Source implements RandomSource {
        private final Random random = new Random(1);
        public Thread seededOn;

        @Override
        public void setSeed(long seed) {
            seededOn = Thread.currentThread();
            random.setSeed(seed);
        }

        @Override
        public void consumeCount(int count) {}

        @Override
        public long nextLong() {
            return random.nextLong();
        }
    }
}
