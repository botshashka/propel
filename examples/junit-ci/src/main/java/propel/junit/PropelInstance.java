// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import java.io.IOException;
import java.math.BigDecimal;
import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;

/**
 * A running Paper server restored from a snapshot: the API's instance object plus the calls a
 * test makes on it. {@link #close()} kills it.
 */
public final class PropelInstance implements AutoCloseable {
  /** {@code exec}'s default timeout (the API's own default). */
  public static final Duration EXEC_TIMEOUT = Duration.ofSeconds(10);

  private final PropelClient client;
  private final Map<String, Object> json;
  private final Duration spawnWall;
  private final long spawnedAtNanos;
  private volatile long killedAtNanos;
  private volatile boolean killed;

  PropelInstance(PropelClient client, Map<String, Object> json, Duration spawnWall) {
    this(client, json, spawnWall, System.nanoTime() - spawnWall.toNanos());
  }

  PropelInstance(PropelClient client, Map<String, Object> json, Duration spawnWall, long spawnedAtNanos) {
    this.client = client;
    this.json = Map.copyOf(json.entrySet().stream()
        .filter(e -> e.getValue() != null)
        .collect(LinkedHashMap<String, Object>::new, (m, e) -> m.put(e.getKey(), e.getValue()), Map::putAll));
    this.spawnWall = spawnWall;
    this.spawnedAtNanos = spawnedAtNanos;
  }

  /** The instance object as the daemon returned it (null fields left out). */
  public Map<String, Object> json() {
    return json;
  }

  public String id() {
    return (String) json.get("id");
  }

  public String snapshot() {
    return (String) json.get("snapshot");
  }

  public String state() {
    return (String) json.get("state");
  }

  /** {@code hugetlb-2m}, {@code uffd-4k} or {@code file-4k}. */
  public String memoryBacking() {
    return (String) json.get("memory_backing");
  }

  /** The Minecraft port's host address, {@code 127.0.0.1:<port>}. */
  public String host() {
    return port(25565).orElseThrow(() -> new IllegalStateException(id() + " has no game port"));
  }

  /** The host address ({@code 127.0.0.1:<port>}) of guest port {@code guest}, if it is exposed. */
  public Optional<String> port(int guest) {
    for (Object o : (List<?>) json.getOrDefault("ports", List.of())) {
      Map<String, Object> p = PropelClient.object(o);
      if (p.get("guest") instanceof BigDecimal g && g.intValue() == guest && p.get("host") instanceof String h) {
        return Optional.of(h);
      }
    }
    return Optional.empty();
  }

  /** {@code timings_ms}: {@code api_to_ready}, {@code load_to_slp}, {@code load}, {@code step}, … */
  public Map<String, Double> timingsMs() {
    Map<String, Double> t = new LinkedHashMap<>();
    PropelClient.object(json.getOrDefault("timings_ms", Map.of()))
        .forEach((k, v) -> t.put(k, ((BigDecimal) v).doubleValue()));
    return t;
  }

  /** The daemon's time from the spawn request to a ready server (Server List Ping answered). */
  public double apiToReadyMs() {
    return timingsMs().getOrDefault("api_to_ready", Double.NaN);
  }

  /** Snapshot load to a good Server List Ping from a server that is ready: the warm-restore metric. */
  public double loadToSlpMs() {
    return timingsMs().getOrDefault("load_to_slp", Double.NaN);
  }

  /** What the spawn took as this client saw it (request sent → response read). */
  public Duration spawnWall() {
    return spawnWall;
  }

  /** {@link System#nanoTime()} when the spawn request was sent. */
  long spawnedAtNanos() {
    return spawnedAtNanos;
  }

  /** {@link System#nanoTime()} when its kill returned, 0 while it runs. */
  long killedAtNanos() {
    return killedAtNanos;
  }

  /** Runs a console line and waits until {@code expect} (a regex) matches a logged line. */
  public PropelClient.ExecResult exec(String line, String expect) {
    return client.exec(id(), line, expect, null, EXEC_TIMEOUT);
  }

  /** Runs a console line and returns what it logged until {@code idle} passed quietly (2 s, if
   * longer, for the first line). */
  public PropelClient.ExecResult exec(String line, Duration idle) {
    return client.exec(id(), line, null, idle, EXEC_TIMEOUT);
  }

  /** Runs a command in the guest (snapshots built with {@code debug_exec = true}, the default). */
  public PropelClient.ShellResult shell(String... argv) {
    return client.shell(id(), EXEC_TIMEOUT, argv);
  }

  /** A real Server List Ping of {@link #host()}. */
  public Slp.Status ping() throws IOException {
    return Slp.ping(host(), Duration.ofSeconds(5));
  }

  /** Stops the server and releases everything it held; idempotent. */
  public void kill() {
    if (!killed) {
      client.kill(id());
      killedAtNanos = System.nanoTime();
      killed = true;
    }
  }

  @Override
  public void close() {
    kill();
  }

  @Override
  public String toString() {
    return id() + " (" + snapshot() + ", " + port(25565).orElse("no game port") + ")";
  }
}
