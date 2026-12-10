// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.file.Files;
import java.nio.file.Path;
import org.junit.jupiter.api.Test;

@PropelTest(snapshot = "junit-ci")
class ServerTest {
  @Test
  void answersServerListPing(PropelInstance server) throws Exception {
    assertEquals("ready", server.state());
    assertTrue(server.apiToReadyMs() > 0, "timings_ms.api_to_ready: " + server.timingsMs());
    Slp.Status s = server.ping();
    assertEquals("Paper 26.3", s.version());
    assertTrue(s.protocol() > 0);
    assertEquals(0, s.online());
    // Kept for the client's golden tests: what a real Paper answers.
    Files.createDirectories(Path.of("target"));
    Files.writeString(Path.of("target", "slp-status.json"), s.json() + "\n");
  }

  @Test
  void runsConsoleCommands(PropelInstance server, PropelClient client) {
    PropelClient.ExecResult r = server.exec("say hello from junit", "hello from junit");
    assertTrue(r.matched() && r.contains("hello from junit"), r.lines().toString());
    assertTrue(client.instances(false).stream().anyMatch(i -> server.id().equals(i.get("id"))));
  }
}
