// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.sun.net.httpserver.HttpExchange;
import com.sun.net.httpserver.HttpServer;
import java.io.IOException;
import java.math.BigDecimal;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentLinkedQueue;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/** The client against a stand-in daemon that answers with responses captured from a real one. */
class PropelClientTest {
  private HttpServer server;
  private PropelClient client;
  private final ConcurrentLinkedQueue<String> seen = new ConcurrentLinkedQueue<>();
  private volatile int spawnStatus = 201;
  private volatile String spawnBody = Fixtures.read("instance.json");

  @BeforeEach
  void start() throws IOException {
    server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    server.createContext("/", this::handle);
    server.start();
    client = new PropelClient(URI.create("http://127.0.0.1:" + server.getAddress().getPort() + "/"), "t0ken");
  }

  @AfterEach
  void stop() {
    server.stop(0);
  }

  private void handle(HttpExchange x) throws IOException {
    String body = new String(x.getRequestBody().readAllBytes(), StandardCharsets.UTF_8);
    String auth = x.getRequestHeaders().getFirst("Authorization");
    String what = x.getRequestMethod() + " " + x.getRequestURI();
    seen.add(what + (body.isEmpty() ? "" : " " + body));
    if (!"Bearer t0ken".equals(auth)) {
      reply(x, 401, "{\"error\":{\"code\":\"unauthorized\",\"message\":\"wrong API token\",\"retryable\":false}}");
      return;
    }
    switch (what) {
      case "GET /v1/health" -> reply(x, 200, Fixtures.read("health.json"));
      case "POST /v1/instances" -> {
        if (spawnStatus == 503) {
          x.getResponseHeaders().add("Retry-After", "1");
        }
        reply(x, spawnStatus, spawnBody);
      }
      case "GET /v1/instances?all=true" -> reply(x, 200, "[" + Fixtures.read("instance.json") + "]");
      case "POST /v1/instances/ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG/exec" -> reply(x, 200, body.contains("\"shell\"")
          ? "{\"status\":0,\"stdout\":\"1\\n\",\"stderr\":\"\"}"
          : Fixtures.read("exec-console.json"));
      case "DELETE /v1/instances/ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG?ignore_missing=true" ->
          reply(x, 200, "{\"id\":\"ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG\",\"state\":\"gone\"}");
      case "DELETE /v1/snapshots/it" -> reply(x, 409, Fixtures.read("in-use.json"));
      case "GET /v1/teapot" -> reply(x, 418, "<html>no</html>");
      default -> reply(x, 404, "{\"error\":{\"code\":\"not_found\",\"message\":\"" + what + "\",\"retryable\":false}}");
    }
  }

  private static void reply(HttpExchange x, int status, String body) throws IOException {
    byte[] b = body.getBytes(StandardCharsets.UTF_8);
    x.getResponseHeaders().add("Content-Type", "application/json");
    x.sendResponseHeaders(status, b.length);
    x.getResponseBody().write(b);
    x.close();
  }

  @Test
  void readsTheRealHealthObject() {
    Map<String, Object> h = client.health();
    assertEquals("ok", h.get("status"));
    assertEquals(new BigDecimal(1), h.get("api"));
    assertEquals("hugetlb-2m", PropelClient.object(h.get("memory_backing")).get("mode"));
  }

  @Test
  void spawnsAndReadsTheRealInstanceObject() {
    PropelInstance i = client.spawn("junit-ci", Duration.ofSeconds(30), Duration.ofSeconds(120));
    assertEquals("POST /v1/instances {\"snapshot\":\"junit-ci\",\"timeout_ms\":30000,\"wait_capacity_ms\":120000}",
        seen.peek());
    assertEquals("ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG", i.id());
    assertEquals("snp_01M9FRCN4W4823QYAN6T0J7J6E", i.snapshot());
    assertEquals("ready", i.state());
    assertEquals("hugetlb-2m", i.memoryBacking());
    assertEquals("127.0.0.1:25600", i.host());
    assertTrue(i.port(8123).isEmpty());
    assertEquals(154.960803, i.apiToReadyMs());
    assertEquals(61.706, i.loadToSlpMs());
    assertEquals(82.712, i.timingsMs().get("admit"));
    assertFalse(i.json().containsKey("name"), "null fields are left out");
    assertTrue(i.spawnWall().toNanos() > 0);
    assertTrue(i.toString().contains("127.0.0.1:25600"));

    PropelClient.ExecResult r = i.exec("list", Duration.ofMillis(500));
    assertFalse(r.matched(), "no expect: nothing to match");
    assertTrue(r.contains("There are 0 of a max of 20 players online") && !r.contains("nope"));
    assertEquals(List.of(15070L, 15144L), List.of(r.offsetFrom(), r.offsetTo()));
    i.exec("say hi", "hi");
    assertEquals(new PropelClient.ShellResult(0, "1\n", ""), i.shell("sh", "-c", "echo 1"));
    assertEquals(List.of(
            "POST /v1/instances/ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG/exec {\"line\":\"list\",\"idle_ms\":500,\"timeout_ms\":10000}",
            "POST /v1/instances/ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG/exec {\"line\":\"say hi\",\"expect\":\"hi\",\"timeout_ms\":10000}",
            "POST /v1/instances/ins_01M9FRDT7Y3FJ3MH3JDZP0XMJG/exec {\"shell\":true,\"argv\":[\"sh\",\"-c\",\"echo 1\"],\"timeout_ms\":10000}"),
        seen.stream().skip(1).toList());

    i.close();
    i.kill(); // idempotent: one DELETE
    assertEquals(1, seen.stream().filter(s -> s.startsWith("DELETE")).count());
    assertEquals(1, client.instances(true).size());
  }

  @Test
  void onlyLiveInstancesCountAsConcurrent() {
    SpawnStats st = new SpawnStats();
    PropelInstance a = client.spawn("junit-ci", Duration.ofSeconds(30), Duration.ZERO);
    st.add("T.a", a);
    a.kill();
    PropelInstance b = client.spawn("junit-ci", Duration.ofSeconds(30), Duration.ZERO);
    st.add("T.b", b);
    assertEquals(1, st.maxConcurrent(), "a was killed before b was spawned");
    PropelInstance c = client.spawn("junit-ci", Duration.ofSeconds(30), Duration.ZERO);
    st.add("T.c", c);
    assertEquals(2, st.maxConcurrent(), "b and c both run");
    b.kill();
    c.kill();
    assertEquals(2, st.maxConcurrent());
    assertTrue(st.report().contains("max concurrent instances: 2"));
  }

  @Test
  void aRealCapacityErrorIsRetryable() {
    spawnStatus = 503;
    spawnBody = Fixtures.read("capacity-exhausted.json");
    PropelException e = assertThrows(PropelException.class,
        () -> client.spawn("junit-ci", Duration.ofSeconds(1), Duration.ZERO));
    assertEquals(503, e.status());
    assertEquals("capacity_exhausted", e.code());
    assertTrue(e.retryable());
    assertEquals(0, ((BigDecimal) e.details().get("available")).intValue());
  }

  @Test
  void errorsKeepTheDaemonsCode() {
    PropelException inUse = assertThrows(PropelException.class,
        () -> client.send("DELETE", "/v1/snapshots/it", null, Duration.ofSeconds(5)));
    assertEquals(409, inUse.status());
    assertEquals("in_use", inUse.code());
    assertFalse(inUse.retryable());
    PropelException missing = assertThrows(PropelException.class, () -> client.instance("ins_x"));
    assertEquals("not_found", missing.code());
    assertTrue(missing.details().isEmpty());
    PropelException notJson = assertThrows(PropelException.class,
        () -> client.send("GET", "/v1/teapot", null, Duration.ofSeconds(5)));
    assertEquals(418, notJson.status());
    assertEquals("internal", notJson.code());
    PropelException auth = assertThrows(PropelException.class,
        () -> new PropelClient(client.url(), "wrong").health());
    assertEquals(401, auth.status());
    assertEquals("unauthorized", auth.code());
  }

  @Test
  void aClosedClientSendsNothing() {
    PropelClient c = new PropelClient(client.url(), "t0ken");
    assertEquals("ok", c.health().get("status"));
    c.close();
    assertEquals("daemon_unreachable", assertThrows(PropelException.class, c::health).code());
    assertEquals(1, seen.size());
  }

  @Test
  void anUnreachableDaemonIsDaemonUnreachable() throws IOException {
    int port;
    try (ServerSocket s = new ServerSocket(0)) {
      port = s.getLocalPort();
    }
    PropelException e = assertThrows(PropelException.class,
        () -> new PropelClient(URI.create("http://127.0.0.1:" + port), "x").health());
    assertEquals("daemon_unreachable", e.code());
    assertEquals(0, e.status());
    assertTrue(e.retryable());
  }
}
