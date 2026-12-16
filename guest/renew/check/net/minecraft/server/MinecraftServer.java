package net.minecraft.server;

import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import net.minecraft.util.RandomSource;
import net.minecraft.world.entity.Entity.Source;

/** Stands in for Paper's, for {@code RenewCheck}. */
public class MinecraftServer implements Executor {
    private static final MinecraftServer SERVER = new MinecraftServer();

    public final ExecutorService thread = Executors.newSingleThreadExecutor(Thread.ofPlatform().daemon().name("Server thread").factory());
    private final RandomSource random = new Source();
    public final World world = new World();

    public static MinecraftServer getServer() {
        return SERVER;
    }

    @Override
    public void execute(Runnable task) {
        thread.execute(task);
    }

    public RandomSource random() {
        return random;
    }

    /** What CraftBukkit puts around a level. */
    public static class World {
        private final Level level = new Level();

        public Level getHandle() {
            return level;
        }
    }

    /** Its generator is declared by a superclass. */
    public static class Level extends BaseLevel {}

    public static class BaseLevel {
        public final RandomSource random = new Source();
        public final RandomSource none = null;
    }
}
