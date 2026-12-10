// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.time.Duration;
import java.util.List;
import java.util.UUID;
import org.junit.jupiter.api.Test;

/**
 * Four tests that run at once, each on its own server from the same snapshot, each creating a
 * LuckPerms group (stored in the server's H2 database): none sees another's group, because every
 * server starts from the snapshot's state and is thrown away after its test.
 */
@PropelTest(snapshot = "junit-ci")
class GroupIsolationTest {
  /** Creates this test's group; checks it's the only test group the server knows. */
  static void ownGroupOnly(PropelInstance server, String tag) {
    List<String> before = groups(server);
    assertTrue(before.stream().anyMatch(l -> l.contains("base")), "the snapshot's warmup group: " + before);
    assertTrue(before.stream().noneMatch(l -> l.contains("junit-")), "a test group leaked in: " + before);

    String group = "junit-" + tag + "-" + UUID.randomUUID().toString().substring(0, 8);
    server.exec("lp creategroup " + group, group + " was successfully created");

    List<String> after = groups(server);
    assertTrue(after.stream().anyMatch(l -> l.contains(group)), "own group missing: " + after);
    assertEquals(1, after.stream().filter(l -> l.contains("junit-")).count(), "other tests' groups: " + after);
  }

  /** {@code lp listgroups}: its lines until the server has been quiet for 2 s. */
  static List<String> groups(PropelInstance server) {
    return server.exec("lp listgroups", Duration.ofSeconds(2)).lines();
  }

  @Test
  void alpha(PropelInstance server) {
    ownGroupOnly(server, "alpha");
  }

  @Test
  void beta(PropelInstance server) {
    ownGroupOnly(server, "beta");
  }

  @Test
  void gamma(PropelInstance server) {
    ownGroupOnly(server, "gamma");
  }

  @Test
  void delta(PropelInstance server) {
    ownGroupOnly(server, "delta");
  }
}
