import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.channels.Channels;
import java.nio.channels.SocketChannel;
import java.security.SecureRandom;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ThreadLocalRandom;
import java.util.random.RandomGenerator;
import net.minecraft.server.MinecraftServer;
import net.minecraft.util.RandomSource;
import net.minecraft.world.entity.Entity;

/**
 * Checks the agent in the JDK that it is made for. {@code cargo xtask renew-agent} runs it after
 * each build: {@code java -javaagent:propel-renew-agent.jar=SOCKET RenewCheck SOCKET}.
 *
 * <p>A clone can't be made here. But a generator with a known state can: what it would draw next is
 * computed first, then it must draw something else.
 */
final class RenewCheck {
    /** {@link Random}'s own constants, to compute what comes next. */
    private static final long MULTIPLIER = 0x5DEECE66DL;

    private static int checks;

    private RenewCheck() {}

    public static void main(String[] args) throws Exception {
        String socket = args[0];
        MinecraftServer server = MinecraftServer.getServer();
        unseededButNotSeeded(socket);
        subclasses(socket);
        secureRandoms(socket);
        threads(socket);
        minecraft(socket, server);
        garbage(socket);
        busyServer(socket, server); // Last: it leaves the server's thread behind.
        System.out.println("renew check OK: " + checks + " checks");
    }

    /** A generator that draws the same as {@code seed} would. */
    private static Random[] twins(Random random) {
        // A Random's state can't be read, but two of its ints give it away.
        long high = random.nextInt();
        long next = random.nextInt();
        for (long low = 0; low < 1 << 16; low++) {
            long state = (high << 16) + low;
            long after = (state * MULTIPLIER + 0xBL) & ((1L << 48) - 1);
            if ((int) (after >>> 16) == (int) next) return new Random[] {random, new Random(after ^ MULTIPLIER)};
        }
        throw new AssertionError("no state found");
    }

    private static void unseededButNotSeeded(String socket) throws Exception {
        Random[] unseeded = twins(new Random());
        check(unseeded[0].nextLong() == unseeded[1].nextLong(), "the twin draws the same");

        Random constructed = new Random(42);
        Random seededLater = new Random();
        seededLater.setSeed(42);
        Random expected = new Random(42);

        String reply = renew(socket);
        check(reply.matches("ok generators=\\d+ threads=\\d+ server=renewed"), reply);

        check(unseeded[0].nextLong() != unseeded[1].nextLong(), "an unseeded Random is renewed");
        long want = expected.nextLong();
        check(constructed.nextLong() == want, "a seed in the constructor is kept");
        check(seededLater.nextLong() == want, "a seed given later is kept");

        // Not only the first time.
        Random[] again = twins(unseeded[0]);
        renew(socket);
        check(again[0].nextLong() != again[1].nextLong(), "it is renewed after the next restore, too");
    }

    private static void subclasses(String socket) throws Exception {
        class Counting extends Random {
            private static final long serialVersionUID = 1;
            private int seeds;

            @Override
            public synchronized void setSeed(long seed) {
                super.setSeed(seed);
                seeds++;
            }
        }
        class Refusing extends Random {
            private static final long serialVersionUID = 1;
            private final boolean ready = Boolean.parseBoolean("true"); // Not yet while Random constructs.

            @Override
            public synchronized void setSeed(long seed) {
                if (ready) throw new UnsupportedOperationException();
            }
        }
        Counting counting = new Counting();
        int before = counting.seeds;
        Refusing refusing = new Refusing();
        String reply = renew(socket);
        check(counting.seeds == before + 1, "a subclass gets its seed through setSeed");
        check(reply.startsWith("ok "), "one that takes none stops nothing: " + reply + refusing.ready);
    }

    private static void secureRandoms(String socket) throws Exception {
        // Seeded alike, a SHA1PRNG repeats itself: the caller's wish, which is kept.
        SecureRandom[] seeded = {SecureRandom.getInstance("SHA1PRNG"), SecureRandom.getInstance("SHA1PRNG")};
        for (SecureRandom random : seeded) random.setSeed(7);
        seeded[0].nextLong();
        renew(socket);
        seeded[1].nextLong();
        check(seeded[0].nextLong() == seeded[1].nextLong(), "a seeded SHA1PRNG is kept");

        check(generators(socket, () -> SecureRandom.getInstance("DRBG")) == 1, "a DRBG is renewed");
        check(
                generators(socket, () -> {
                            SecureRandom drbg = SecureRandom.getInstance("DRBG");
                            drbg.setSeed(7);
                            return drbg;
                        })
                        == 1,
                "a DRBG that got more entropy is renewed");
        check(generators(socket, () -> SecureRandom.getInstance("SHA1PRNG")) == 1, "an unseeded SHA1PRNG is renewed");
        check(generators(socket, () -> SecureRandom.getInstance("NativePRNG")) == 0, "the kernel's needs none");
    }

    private interface Maker {
        Random make() throws Exception;
    }

    /** How many more generators are renewed for what {@code maker} makes. */
    private static int generators(String socket, Maker maker) throws Exception {
        int before = count(renew(socket), "generators");
        Random made = maker.make();
        int after = count(renew(socket), "generators");
        java.lang.ref.Reference.reachabilityFence(made);
        return after - before;
    }

    /** Each draws from a thread of its own, as plugins' worker threads do. */
    private static void threads(String socket) throws Exception {
        int count = 4;
        CountDownLatch ready = new CountDownLatch(count);
        CountDownLatch renewed = new CountDownLatch(1);
        Map<Integer, Long> predicted = new ConcurrentHashMap<>();
        Map<Integer, Long> drawn = new ConcurrentHashMap<>();
        List<Thread> threads = new java.util.ArrayList<>();
        for (int i = 0; i < count; i++) {
            int id = i;
            Thread thread = new Thread(() -> {
                // Its state is its first draw's, unmixed: the next one is as many steps away.
                long first = unmix(ThreadLocalRandom.current().nextLong());
                long second = unmix(ThreadLocalRandom.current().nextLong());
                predicted.put(id, second + (second - first));
                ready.countDown();
                try {
                    renewed.await();
                } catch (InterruptedException e) {
                    return;
                }
                drawn.put(id, unmix(ThreadLocalRandom.current().nextLong()));
            });
            thread.setDaemon(true);
            thread.start();
            threads.add(thread);
        }
        ready.await();
        long first = unmix(ThreadLocalRandom.current().nextLong());
        long second = unmix(ThreadLocalRandom.current().nextLong());
        check(
                unmix(ThreadLocalRandom.current().nextLong()) == second + (second - first),
                "what a ThreadLocalRandom draws next is predicted");
        String reply = renew(socket);
        check(count(reply, "threads") > count, reply);
        renewed.countDown();
        for (Thread thread : threads) thread.join();
        for (int i = 0; i < count; i++) check(!predicted.get(i).equals(drawn.get(i)), "thread " + i + " is renewed");
        check(new HashMap<>(drawn).values().stream().distinct().count() == count, "each with a seed of its own");
        check(RandomGenerator.getDefault().nextLong() != 0, "new generators still work");
    }

    /** The inverse of ThreadLocalRandom's {@code mix64}. */
    private static long unmix(long z) {
        z = (z ^ (z >>> 33)) * inverse(0xc4ceb9fe1a85ec53L);
        z = (z ^ (z >>> 33)) * inverse(0xff51afd7ed558ccdL);
        return z ^ (z >>> 33);
    }

    private static long inverse(long odd) {
        long x = odd;
        for (int i = 0; i < 6; i++) x *= 2 - odd * x;
        return x;
    }

    private static void minecraft(String socket, MinecraftServer server) throws Exception {
        List<RandomSource> sources =
                List.of(Entity.SHARED_RANDOM, server.random(), server.world.getHandle().random);
        long[] first = new long[sources.size()];
        for (int i = 0; i < first.length; i++) first[i] = sources.get(i).nextLong();
        check(renew(socket).endsWith("server=renewed"), "the server's own are renewed");
        for (int i = 0; i < first.length; i++) {
            check(sources.get(i).nextLong() != first[i], "source " + i + " is renewed");
            Thread on = ((Entity.Source) sources.get(i)).seededOn;
            check(on != null && on.getName().equals("Server thread"), "source " + i + " on the server's thread: " + on);
        }
        check(Entity.refused == 0, "the entities' generator takes each of Propel's seeds");
        Entity.SHARED_RANDOM.setSeed(1);
        check(Entity.refused == 0, "and still the one that a plugin may give it");
        Entity.SHARED_RANDOM.setSeed(1);
        check(Entity.refused == 1, "but no other");
        renew(socket);
        Entity.SHARED_RANDOM.setSeed(1);
        check(Entity.refused == 2, "nor after a renewal");
    }

    /** A server makes a generator for one number again and again. */
    private static void garbage(String socket) throws Exception {
        long sum = 0;
        for (int i = 0; i < 2_000_000; i++) sum += new Random().nextInt();
        for (int i = 0; i < 20 && count(renew(socket), "generators") > 100_000; i++) {
            System.gc();
            Thread.sleep(100);
            sum += new Random().nextInt();
        }
        int left = count(renew(socket), "generators");
        check(left <= 100_000, "those that are gone are forgotten, " + left + " left of " + sum);
    }

    private static void busyServer(String socket, MinecraftServer server) throws Exception {
        CountDownLatch over = new CountDownLatch(1);
        server.execute(() -> {
            try {
                over.await();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        });
        RandomSource random = server.random();
        long start = System.nanoTime();
        String reply = renew(socket);
        long ms = (System.nanoTime() - start) / 1_000_000;
        check(reply.endsWith("server=busy"), reply);
        check(ms < 8_000, "it doesn't wait for long: " + ms + " ms");
        ((Entity.Source) random).seededOn = null;
        over.countDown();
        server.thread.submit(() -> {}).get();
        check(((Entity.Source) random).seededOn != null, "the server gets to it later");
        server.thread.shutdownNow();
        check(renew(socket).contains("server=failed: "), "a server that takes no tasks is reported");
    }

    private static String renew(String socket) throws Exception {
        try (SocketChannel channel = SocketChannel.open(StandardProtocolFamily.UNIX)) {
            channel.connect(UnixDomainSocketAddress.of(socket));
            return new String(Channels.newInputStream(channel).readAllBytes()).strip();
        }
    }

    private static int count(String reply, String field) {
        return Integer.parseInt(reply.replaceAll(".*\\b" + field + "=(\\d+).*", "$1"));
    }

    private static void check(boolean holds, String what) {
        if (!holds) throw new AssertionError(what);
        checks++;
    }
}
