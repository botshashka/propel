package dev.propel.renew;

import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.Instrumentation;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.security.ProtectionDomain;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.List;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executor;

/**
 * The generators that a Paper or Purpur server brings along ({@code RandomSource}, which is no
 * {@link java.util.Random}): the one that all entities share and draw their UUIDs from, the server's
 * and each world's.
 *
 * <p>They belong to the server's thread. One of them throws when it notices another, so they are
 * renewed there, between two ticks.
 *
 * <p>Folia draws from each thread's {@code ThreadLocalRandom} instead. On Fabric an entity has its own
 * generator, seeded from the clock; its worlds' are out of reach here, as nothing leads to the server.
 */
final class MinecraftGenerators implements ClassFileTransformer {
    private static final String SERVER = "net.minecraft.server.MinecraftServer";
    private static final String REGIONIZED = "io.papermc.paper.threadedregions.RegionizedServer";

    private final Instrumentation inst;
    private volatile ClassLoader loader;
    /**
     * Null until the first renewal has looked. That one is before the snapshot, as looking for a class
     * that isn't there goes through every library of the server. The listener's thread only.
     */
    private Optional<Method> getServer;

    MinecraftGenerators(Instrumentation inst) {
        this.inst = inst;
    }

    /** Waits for the server's class, only to learn who loads it. */
    @Override
    public byte[] transform(
            Module module, ClassLoader loader, String name, Class<?> type, ProtectionDomain domain, byte[] bytes) {
        if (SERVER.replace('.', '/').equals(name)) {
            this.loader = loader;
            inst.removeTransformer(this);
        }
        return null;
    }

    /**
     * Has the server's thread do it, and returns at once. The result is for the reply: {@code none},
     * {@code renewed} or why not.
     */
    CompletableFuture<String> start() {
        CompletableFuture<String> renewal = new CompletableFuture<>();
        ClassLoader loader = this.loader;
        if (loader == null) return CompletableFuture.completedFuture("none");
        try {
            if (getServer == null) getServer = findServer(loader);
            Object server = getServer.isPresent() ? getServer.get().invoke(null) : null;
            // Not one of the Paper family, or it hasn't got that far.
            if (server == null) return CompletableFuture.completedFuture("none");
            ((Executor) server).execute(() -> renewal.complete(renewOnServerThread(server, loader)));
        } catch (ReflectiveOperationException | RuntimeException e) {
            renewal.complete(reason(e));
        }
        return renewal;
    }

    /** Paper's and Purpur's way to their server. */
    private static Optional<Method> findServer(ClassLoader loader) throws ClassNotFoundException {
        try {
            Class.forName(REGIONIZED, false, loader);
            return Optional.empty();
        } catch (ClassNotFoundException notFolia) {
            // Go on.
        }
        try {
            return Optional.of(Class.forName(SERVER, false, loader).getMethod("getServer"));
        } catch (NoSuchMethodException e) {
            return Optional.empty();
        }
    }

    private static String renewOnServerThread(Object server, ClassLoader loader) {
        try (Entropy entropy = new Entropy()) {
            Class<?> source = Class.forName("net.minecraft.util.RandomSource", false, loader);
            // By its shape, as it has another name on servers before 1.20.5.
            Method setSeed = Arrays.stream(source.getMethods())
                    .filter(m -> !Modifier.isStatic(m.getModifiers()) && m.getReturnType() == void.class)
                    .filter(m -> Arrays.equals(m.getParameterTypes(), new Class<?>[] {long.class}))
                    .findFirst()
                    .orElseThrow(() -> new NoSuchMethodException("RandomSource.setSeed"));

            Class<?> entity = Class.forName("net.minecraft.world.entity.Entity", false, loader);
            seedOnce(entity.getField("SHARED_RANDOM").get(null), setSeed, entropy);

            List<Object> owners = new ArrayList<>(List.of(server));
            Object worlds = Class.forName("org.bukkit.Bukkit", false, loader).getMethod("getWorlds").invoke(null);
            for (Object world : (Collection<?>) worlds) owners.add(world.getClass().getMethod("getHandle").invoke(world));
            for (Object owner : owners) seedFields(owner, source, setSeed, entropy);
            return "renewed";
        } catch (Throwable e) {
            return reason(e);
        }
    }

    /** Every field of {@code owner}'s that holds a {@code source}, its superclasses' included. */
    private static void seedFields(Object owner, Class<?> source, Method setSeed, Entropy entropy) throws Exception {
        for (Class<?> c = owner.getClass(); c != Object.class; c = c.getSuperclass()) {
            for (Field field : c.getDeclaredFields()) {
                if (Modifier.isStatic(field.getModifiers()) || !source.isAssignableFrom(field.getType())) continue;
                field.setAccessible(true);
                Object random = field.get(owner);
                if (random != null) setSeed.invoke(random, entropy.nextLong());
            }
        }
    }

    /**
     * The entities' generator takes a seed only once, and reports every later one as a plugin's
     * mistake. That one time stays a plugin's.
     */
    private static void seedOnce(Object random, Method setSeed, Entropy entropy) throws Exception {
        Field locked = null;
        for (Field field : random.getClass().getDeclaredFields()) {
            if (field.getName().equals("locked") && field.getType() == boolean.class) locked = field;
        }
        if (locked == null) {
            setSeed.invoke(random, entropy.nextLong());
            return;
        }
        locked.setAccessible(true);
        boolean before = locked.getBoolean(random);
        locked.setBoolean(random, false);
        try {
            setSeed.invoke(random, entropy.nextLong());
        } finally {
            locked.setBoolean(random, before);
        }
    }

    private static String reason(Throwable e) {
        Throwable cause = e.getCause() != null ? e.getCause() : e;
        return "failed: " + cause;
    }
}
