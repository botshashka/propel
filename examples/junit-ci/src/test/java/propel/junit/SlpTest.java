// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.concurrent.CompletableFuture;
import org.junit.jupiter.api.Test;

class SlpTest {
  @Test
  void varIntsRoundTrip() throws IOException {
    for (int v : new int[] {0, 1, 127, 128, 255, 25565, 2097151, Integer.MAX_VALUE, -1}) {
      ByteArrayOutputStream b = new ByteArrayOutputStream();
      Slp.writeVarInt(b, v);
      assertEquals(v, Slp.readVarInt(new ByteArrayInputStream(b.toByteArray())));
    }
    assertThrows(EOFException.class, () -> Slp.readVarInt(new ByteArrayInputStream(new byte[] {(byte) 0x80})));
    byte[] tooLong = {(byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80, 0x01};
    assertThrows(IOException.class, () -> Slp.readVarInt(new ByteArrayInputStream(tooLong)));
  }

  /** A stand-in server speaking the status protocol: what it reads, it checks; it answers JSON. */
  private static CompletableFuture<Void> serve(ServerSocket ss, String json, boolean echo) {
    return CompletableFuture.runAsync(() -> {
      try (Socket c = ss.accept()) {
        DataInputStream in = new DataInputStream(c.getInputStream());
        DataOutputStream out = new DataOutputStream(c.getOutputStream());
        in.readFully(new byte[Slp.readVarInt(in)]); // handshake
        assertEquals(1, Slp.readVarInt(in));
        assertEquals(0, Slp.readVarInt(in)); // status request
        byte[] js = json.getBytes(StandardCharsets.UTF_8);
        ByteArrayOutputStream body = new ByteArrayOutputStream();
        Slp.writeVarInt(body, 0);
        Slp.writeVarInt(body, js.length);
        body.write(js);
        Slp.writeVarInt(out, body.size());
        out.write(body.toByteArray());
        assertEquals(9, Slp.readVarInt(in));
        assertEquals(1, Slp.readVarInt(in));
        long t = in.readLong();
        Slp.writeVarInt(out, 9);
        out.write(1);
        out.writeLong(echo ? t : t + 1);
        out.flush();
      } catch (IOException e) {
        throw new java.io.UncheckedIOException(e);
      }
    });
  }

  @Test
  void pingsAServer() throws Exception {
    // What Paper 26.3 answered in a real run (src/test/resources/propel/junit/README.md).
    String json = Fixtures.read("slp-status.json").strip();
    try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
      CompletableFuture<Void> f = serve(ss, json, true);
      Slp.Status s = Slp.ping("127.0.0.1:" + ss.getLocalPort(), Duration.ofSeconds(5));
      f.get();
      assertEquals("Paper 26.3", s.version());
      assertEquals(777, s.protocol());
      assertEquals(0, s.online());
      assertEquals(20, s.max());
      assertEquals(json, s.json());
      assertTrue(s.latencyMs() >= 0);
    }
  }

  /** A stand-in server that answers the status request with {@code reply}, raw. */
  private static CompletableFuture<Void> serveRaw(ServerSocket ss, byte[] reply) {
    return CompletableFuture.runAsync(() -> {
      try (Socket c = ss.accept()) {
        DataInputStream in = new DataInputStream(c.getInputStream());
        in.readFully(new byte[Slp.readVarInt(in)]); // handshake
        in.readFully(new byte[Slp.readVarInt(in)]); // status request
        c.getOutputStream().write(reply);
        c.getOutputStream().flush();
      } catch (IOException e) {
        throw new java.io.UncheckedIOException(e);
      }
    });
  }

  @Test
  void badLengthsAreIoErrorsNotAllocations() throws Exception {
    byte[] minusOne = {(byte) 0xff, (byte) 0xff, (byte) 0xff, (byte) 0xff, 0x0f};
    // A packet length of -1, of 256 MiB, and a status string longer than its packet (-1, and 100).
    byte[] hugePacket = {(byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80, 0x01};
    ByteArrayOutputStream negString = new ByteArrayOutputStream();
    negString.write(1 + minusOne.length);
    negString.write(0);
    negString.write(minusOne);
    byte[] longString = {3, 0, 100, '{'};
    for (byte[] reply : new byte[][] {minusOne, hugePacket, negString.toByteArray(), longString}) {
      try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
        CompletableFuture<Void> f = serveRaw(ss, reply);
        IOException e = assertThrows(IOException.class,
            () -> Slp.ping("127.0.0.1:" + ss.getLocalPort(), Duration.ofSeconds(5)));
        f.get();
        assertTrue(e.getMessage().contains("length"), e.getMessage());
      }
    }
  }

  @Test
  void aWrongPongFails() throws Exception {
    try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
      CompletableFuture<Void> f = serve(ss, "{}", false);
      IOException e = assertThrows(IOException.class,
          () -> Slp.ping("127.0.0.1:" + ss.getLocalPort(), Duration.ofSeconds(5)));
      f.get();
      assertTrue(e.getMessage().contains("pong"));
    }
    assertThrows(IllegalArgumentException.class, () -> Slp.ping("no-port", Duration.ofSeconds(1)));
    Slp.Status partial = Slp.parse("{}", 1);
    assertEquals(-1, partial.protocol());
  }
}
