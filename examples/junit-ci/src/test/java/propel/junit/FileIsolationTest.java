// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertEquals;

import org.junit.jupiter.api.Test;

/** Files a test writes in the server directory live in its guest's RAM and die with it. */
@PropelTest(snapshot = "junit-ci")
class FileIsolationTest {
  static void ownMarkerOnly(PropelInstance server, String tag) {
    PropelClient.ShellResult before = server.shell("sh", "-c", "ls /srv/server/junit-markers 2>/dev/null | wc -l");
    assertEquals(0, before.status(), before.stderr());
    assertEquals("0", before.stdout().trim(), "markers from another test");
    server.shell("sh", "-c", "mkdir -p /srv/server/junit-markers && echo " + tag + " > /srv/server/junit-markers/" + tag);
    PropelClient.ShellResult after = server.shell("sh", "-c", "cat /srv/server/junit-markers/*");
    assertEquals(tag, after.stdout().trim());
  }

  @Test
  void first(PropelInstance server) {
    ownMarkerOnly(server, "first");
  }

  @Test
  void second(PropelInstance server) {
    ownMarkerOnly(server, "second");
  }
}
