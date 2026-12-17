// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.math.BigDecimal;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.Map;

/**
 * Minecraft's Server List Ping (handshake → status → ping/pong), the same readiness check {@code
 * propel-engine spawn} and {@code propel-engine ping} use.
 */
public final class Slp {
  /** The protocol number sent in the handshake; a status request works with any. */
  static final int HANDSHAKE_PROTOCOL = 772;
  /** The largest packet Minecraft's protocol allows (a 3-byte VarInt length). */
  static final int MAX_PACKET = (1 << 21) - 1;

  private Slp() {}

  /** What a server answered: version name and protocol, players, the raw status JSON, latency. */
  public record Status(String version, int protocol, int online, int max, String json, double latencyMs) {}

  /** Pings {@code hostPort} ({@code host:port}). */
  public static Status ping(String hostPort, Duration timeout) throws IOException {
    int colon = hostPort.lastIndexOf(':');
    if (colon < 0) {
      throw new IllegalArgumentException("expected host:port, got " + hostPort);
    }
    String host = hostPort.substring(0, colon);
    int port = Integer.parseInt(hostPort.substring(colon + 1));
    try (Socket s = new Socket()) {
      s.connect(new InetSocketAddress(host, port), (int) timeout.toMillis());
      s.setSoTimeout((int) timeout.toMillis());
      s.setTcpNoDelay(true);
      DataOutputStream out = new DataOutputStream(s.getOutputStream());
      DataInputStream in = new DataInputStream(s.getInputStream());

      ByteArrayOutputStream hs = new ByteArrayOutputStream();
      writeVarInt(hs, 0x00);
      writeVarInt(hs, HANDSHAKE_PROTOCOL);
      writeString(hs, host);
      hs.write(port >> 8);
      hs.write(port & 0xff);
      writeVarInt(hs, 1);
      packet(out, hs.toByteArray());
      packet(out, new byte[] {0x00});
      out.flush();

      DataInputStream status = readPacket(in);
      int id = readVarInt(status);
      if (id != 0x00) {
        throw new IOException("status: unexpected packet 0x" + Integer.toHexString(id));
      }
      int len = readVarInt(status);
      if (len < 0 || len > status.available()) {
        throw new IOException("status: string length " + len + " overruns its packet");
      }
      byte[] js = new byte[len];
      status.readFully(js);
      String json = new String(js, StandardCharsets.UTF_8);

      long sent = System.nanoTime();
      ByteArrayOutputStream ping = new ByteArrayOutputStream();
      writeVarInt(ping, 0x01);
      new DataOutputStream(ping).writeLong(sent);
      packet(out, ping.toByteArray());
      out.flush();
      DataInputStream pong = readPacket(in);
      if (readVarInt(pong) != 0x01 || pong.readLong() != sent) {
        throw new IOException("pong doesn't echo the ping");
      }
      double latency = (System.nanoTime() - sent) / 1e6;
      return parse(json, latency);
    }
  }

  static Status parse(String json, double latencyMs) {
    Map<String, Object> o = Json.object(json);
    Map<String, Object> v = PropelClient.object(o.getOrDefault("version", Map.of()));
    Map<String, Object> p = PropelClient.object(o.getOrDefault("players", Map.of()));
    return new Status(String.valueOf(v.get("name")), intOf(v.get("protocol")), intOf(p.get("online")),
        intOf(p.get("max")), json, latencyMs);
  }

  private static int intOf(Object o) {
    return o instanceof BigDecimal d ? d.intValue() : -1;
  }

  private static void packet(OutputStream out, byte[] body) throws IOException {
    writeVarInt(out, body.length);
    out.write(body);
  }

  /**
   * Reads one length-prefixed packet whole. A length outside {@code 1..MAX_PACKET} is an error
   * before anything is allocated, so a broken or hostile server can't make us allocate gigabytes or
   * throw a {@link NegativeArraySizeException}.
   */
  static DataInputStream readPacket(InputStream in) throws IOException {
    int n = readVarInt(in);
    if (n < 1 || n > MAX_PACKET) {
      throw new IOException("packet length " + n + " out of range 1.." + MAX_PACKET);
    }
    byte[] b = new byte[n];
    new DataInputStream(in).readFully(b);
    return new DataInputStream(new ByteArrayInputStream(b));
  }

  static void writeVarInt(OutputStream out, int v) throws IOException {
    while ((v & ~0x7f) != 0) {
      out.write((v & 0x7f) | 0x80);
      v >>>= 7;
    }
    out.write(v);
  }

  static int readVarInt(InputStream in) throws IOException {
    int v = 0;
    for (int shift = 0; shift < 35; shift += 7) {
      int b = in.read();
      if (b < 0) {
        throw new EOFException("VarInt");
      }
      v |= (b & 0x7f) << shift;
      if ((b & 0x80) == 0) {
        return v;
      }
    }
    throw new IOException("VarInt longer than 5 bytes");
  }

  private static void writeString(OutputStream out, String s) throws IOException {
    byte[] b = s.getBytes(StandardCharsets.UTF_8);
    writeVarInt(out, b.length);
    out.write(b);
  }
}
