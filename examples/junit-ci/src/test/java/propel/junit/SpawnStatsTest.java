// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.math.BigDecimal;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

class SpawnStatsTest {
  @Test
  void medianAndNearestRankP95() {
    assertArrayEquals(new double[] {2, 3}, SpawnStats.p50p95(List.of(3.0, 1.0, 2.0)));
    assertArrayEquals(new double[] {2.5, 4}, SpawnStats.p50p95(List.of(4.0, 1.0, 3.0, 2.0)));
    // 20 samples: p95 is the 19th smallest.
    List<Double> twenty = java.util.stream.IntStream.rangeClosed(1, 20).mapToObj(i -> (double) i).toList();
    assertArrayEquals(new double[] {10.5, 19}, SpawnStats.p50p95(twenty));
    double[] none = SpawnStats.p50p95(List.of());
    assertTrue(Double.isNaN(none[0]) && Double.isNaN(none[1]));
  }

  @Test
  void reportsAndWritesTheRun(@TempDir Path dir) throws Exception {
    SpawnStats s = new SpawnStats();
    s.close(); // nothing spawned: nothing written
    assertTrue(Files.notExists(dir.resolve("propel-spawn-stats.json")));
    Map<String, Object> json = Json.object(Fixtures.read("instance.json"));
    s.add("T.a", new PropelInstance(null, json, Duration.ofMillis(160)));
    s.add("T.b", new PropelInstance(null, json, Duration.ofMillis(170)));
    String report = s.report();
    assertTrue(report.contains("Propel spawns: 2"), report);
    assertTrue(report.contains("api_to_ready  p50   155.0 ms  p95   155.0 ms  (n=2)"), report);
    String old = System.getProperty("propel.stats.dir");
    System.setProperty("propel.stats.dir", dir.toString());
    try {
      s.close();
    } finally {
      if (old == null) {
        System.clearProperty("propel.stats.dir");
      } else {
        System.setProperty("propel.stats.dir", old);
      }
    }
    Map<String, Object> out = Json.object(Files.readString(dir.resolve("propel-spawn-stats.json")));
    assertEquals(new BigDecimal(2), out.get("spawns"));
    assertEquals(new BigDecimal(2), out.get("max_concurrent"), "neither was killed");
    assertEquals(new BigDecimal("155.0"), PropelClient.object(out.get("api_to_ready_ms")).get("p50"));
    assertEquals(new BigDecimal("165.0"), PropelClient.object(out.get("client_ms")).get("p50"));
    assertTrue(Files.readString(dir.resolve("propel-spawn-stats.txt")).startsWith("Propel spawns: 2"));
  }
}
