// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import static org.junit.jupiter.api.Assertions.assertEquals;

import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.time.Duration;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.extension.ExtensionContext;

class PropelExtensionTest {
  /** An {@link ExtensionContext} that knows only its test class and, maybe, its method. */
  private static ExtensionContext context(Class<?> c, Method m) {
    return (ExtensionContext) Proxy.newProxyInstance(ExtensionContext.class.getClassLoader(),
        new Class<?>[] {ExtensionContext.class}, (p, method, args) -> switch (method.getName()) {
          case "getTestClass" -> Optional.of(c);
          case "getTestMethod" -> Optional.ofNullable(m);
          case "getDisplayName" -> c.getSimpleName();
          default -> throw new UnsupportedOperationException(method.getName());
        });
  }

  @Test
  void namesMethodAndClassLevelSpawns() throws Exception {
    Method m = PropelExtensionTest.class.getDeclaredMethod("namesMethodAndClassLevelSpawns");
    assertEquals("PropelExtensionTest.namesMethodAndClassLevelSpawns",
        PropelExtension.testName(context(PropelExtensionTest.class, m)));
    // A @BeforeAll or constructor parameter: a class-level context has no test method.
    assertEquals("PropelExtensionTest", PropelExtension.testName(context(PropelExtensionTest.class, null)));
  }

  @Test
  void anInstanceWithoutPortsStillPrints() {
    PropelInstance i = new PropelInstance(null, Map.of("id", "ins_x", "snapshot", "snp_y", "ports", List.of()), Duration.ZERO);
    assertEquals("ins_x (snp_y, no game port)", i.toString());
  }
}
