// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.math.BigDecimal;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

class JsonTest {
  @Test
  void parsesARealInstanceObject() {
    Map<String, Object> i = Json.object(Fixtures.read("instance.json"));
    assertEquals("ready", i.get("state"));
    assertNull(i.get("name"));
    assertTrue(i.containsKey("name"));
    Map<String, Object> clock = PropelClient.object(i.get("clock"));
    assertEquals(new BigDecimal("1796899006823800175"), clock.get("target_ns"), "integers keep every digit");
    assertEquals(new BigDecimal("-0.928775"), clock.get("first_delta_ms"));
  }

  @Test
  void roundTripsEveryShape() {
    Map<String, Object> m = new LinkedHashMap<>();
    m.put("s", "a\"b\\c\n\t\u0001é");
    m.put("n", new BigDecimal("-12.5e3"));
    m.put("i", 7L);
    m.put("t", true);
    m.put("z", null);
    m.put("l", Arrays.asList(1, "x", null, List.of(), Map.of()));
    String w = Json.write(m);
    assertEquals("{\"s\":\"a\\\"b\\\\c\\n\\t\\u0001é\",\"n\":-12500,\"i\":7,\"t\":true,\"z\":null,"
        + "\"l\":[1,\"x\",null,[],{}]}", w);
    Map<String, Object> back = Json.object(w);
    assertEquals(m.get("s"), back.get("s"));
    assertEquals(0, new BigDecimal("-12500").compareTo((BigDecimal) back.get("n")));
    assertEquals(Arrays.asList(new BigDecimal(1), "x", null, List.of(), Map.of()), back.get("l"));
  }

  @Test
  void decodesEscapes() {
    assertEquals("\"\\/\b\f\n\r\tA", Json.parse("\"\\\"\\\\\\/\\b\\f\\n\\r\\t\\u0041\""));
    assertEquals("😀é", Json.parse("\"\\uD83D\\ude00\\u00E9\""), "a surrogate pair, either case");
    assertEquals(List.of(), Json.parse(" [ ] "));
    assertEquals(Map.of(), Json.parse("{ }"));
    assertEquals(Boolean.FALSE, Json.parse("false"));
    assertNull(Json.parse("null"));
  }

  @Test
  void rejectsWhatIsNotJson() {
    for (String bad : List.of("", "{", "[1,]", "{\"a\" 1}", "{a:1}", "\"x", "\"\\x\"", "\"\\u12\"", "\"\\uzzzz\"",
        "01", "1.", "-", "tru", "nul", "{} x", "\"a\nb\"", "[1 2]", "@", "\"\\u+041\"", "\"\\u-041\"",
        "\"\\u\uff10041\"")) {
      assertThrows(IllegalArgumentException.class, () -> Json.parse(bad), bad);
    }
    assertThrows(IllegalArgumentException.class, () -> Json.object("[]"));
    assertThrows(IllegalArgumentException.class, () -> Json.write(Double.NaN));
    assertThrows(IllegalArgumentException.class, () -> Json.write(Float.POSITIVE_INFINITY));
    assertThrows(IllegalArgumentException.class, () -> Json.write(new Object()));
    assertTrue(Json.abbreviate("x".repeat(300)).endsWith("…"));
  }
}
