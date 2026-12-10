// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.function.ToDoubleFunction;

/**
 * Every spawn of the run, summarised when the run ends: per-test {@code api_to_ready} (the
 * daemon's clock), {@code load_to_slp}, and the client's own request → response time, with p50
 * and p95. Printed to stdout and written to {@code target/propel-spawn-stats.{txt,json}}
 * (system property {@code propel.stats.dir} moves them).
 */
public final class SpawnStats implements AutoCloseable {
  /** One spawn. */
  public record Sample(String test, String instance, String backing, double apiToReadyMs, double loadToSlpMs,
      double clientMs) {}

  private final List<Sample> samples = Collections.synchronizedList(new ArrayList<>());
  private final List<PropelInstance> instances = Collections.synchronizedList(new ArrayList<>());
  private final long started = System.nanoTime();

  void add(String test, PropelInstance i) {
    samples.add(new Sample(test, i.id(), i.memoryBacking(), i.apiToReadyMs(), i.loadToSlpMs(),
        i.spawnWall().toNanos() / 1e6));
    instances.add(i);
  }

  /**
   * The most instances that existed at once: each from its spawn request to the end of its kill
   * (still running counts as now). With 4-way parallel tests, 4.
   */
  public int maxConcurrent() {
    List<long[]> events = new ArrayList<>();
    long now = System.nanoTime();
    synchronized (instances) {
      for (PropelInstance i : instances) {
        long end = i.killedAtNanos() == 0 ? now : i.killedAtNanos();
        events.add(new long[] {i.spawnedAtNanos(), 1});
        events.add(new long[] {end, -1});
      }
    }
    // Ends sort before starts at the same instant: touching intervals don't overlap.
    events.sort((a, b) -> a[0] != b[0] ? Long.compare(a[0], b[0]) : Long.compare(a[1], b[1]));
    int live = 0;
    int max = 0;
    for (long[] e : events) {
      live += (int) e[1];
      max = Math.max(max, live);
    }
    return max;
  }

  public List<Sample> samples() {
    synchronized (samples) {
      return List.copyOf(samples);
    }
  }

  /** Median (the mean of the middle two for an even count) and nearest-rank p95. */
  static double[] p50p95(List<Double> xs) {
    List<Double> s = new ArrayList<>(xs);
    Collections.sort(s);
    int n = s.size();
    if (n == 0) {
      return new double[] {Double.NaN, Double.NaN};
    }
    double median = n % 2 == 1 ? s.get(n / 2) : (s.get(n / 2 - 1) + s.get(n / 2)) / 2;
    double p95 = s.get(Math.min(n - 1, (int) Math.ceil(n * 0.95) - 1));
    return new double[] {median, p95};
  }

  String report() {
    List<Sample> all = samples();
    StringBuilder b = new StringBuilder();
    b.append(String.format(Locale.ROOT, "Propel spawns: %d in %.1f s%n", all.size(), (System.nanoTime() - started) / 1e9));
    for (Sample s : all) {
      b.append(String.format(Locale.ROOT, "  %-60s %s %-10s api_to_ready %7.1f ms  load_to_slp %7.1f ms  client %7.1f ms%n",
          s.test(), s.instance(), s.backing(), s.apiToReadyMs(), s.loadToSlpMs(), s.clientMs()));
    }
    line(b, "api_to_ready", all, Sample::apiToReadyMs);
    line(b, "load_to_slp", all, Sample::loadToSlpMs);
    line(b, "client", all, Sample::clientMs);
    b.append("max concurrent instances: ").append(maxConcurrent()).append(System.lineSeparator());
    return b.toString();
  }

  private static void line(StringBuilder b, String what, List<Sample> all, ToDoubleFunction<Sample> f) {
    double[] p = p50p95(all.stream().map(s -> f.applyAsDouble(s)).toList());
    b.append(String.format(Locale.ROOT, "%-13s p50 %7.1f ms  p95 %7.1f ms  (n=%d)%n", what, p[0], p[1], all.size()));
  }

  String json() {
    List<Sample> all = samples();
    List<Object> rows = new ArrayList<>();
    for (Sample s : all) {
      Map<String, Object> r = new LinkedHashMap<>();
      r.put("test", s.test());
      r.put("instance", s.instance());
      r.put("memory_backing", s.backing());
      r.put("api_to_ready_ms", round(s.apiToReadyMs()));
      r.put("load_to_slp_ms", round(s.loadToSlpMs()));
      r.put("client_ms", round(s.clientMs()));
      rows.add(r);
    }
    Map<String, Object> out = new LinkedHashMap<>();
    out.put("spawns", all.size());
    out.put("max_concurrent", maxConcurrent());
    for (var e : Map.<String, ToDoubleFunction<Sample>>of("api_to_ready_ms", Sample::apiToReadyMs,
        "load_to_slp_ms", Sample::loadToSlpMs, "client_ms", Sample::clientMs).entrySet()) {
      double[] p = p50p95(all.stream().map(s -> e.getValue().applyAsDouble(s)).toList());
      Map<String, Object> pp = new LinkedHashMap<>();
      pp.put("p50", round(p[0]));
      pp.put("p95", round(p[1]));
      out.put(e.getKey(), pp);
    }
    out.put("samples", rows);
    return Json.write(out);
  }

  /** One decimal; NaN (no sample had the timing) is null. */
  private static Double round(double v) {
    return Double.isNaN(v) ? null : Math.round(v * 10) / 10.0;
  }

  @Override
  public void close() throws IOException {
    if (samples.isEmpty()) {
      return;
    }
    String report = report();
    System.out.print(report);
    Path dir = Path.of(System.getProperty("propel.stats.dir", "target"));
    Files.createDirectories(dir);
    Files.writeString(dir.resolve("propel-spawn-stats.txt"), report);
    Files.writeString(dir.resolve("propel-spawn-stats.json"), json() + "\n");
  }
}
