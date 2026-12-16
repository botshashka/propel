package net.minecraft.util;

/** Stands in for Minecraft's, for {@code RenewCheck}. */
public interface RandomSource {
    void setSeed(long seed);

    void consumeCount(int count);

    long nextLong();

    static void create(long seed) {}
}
