// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import java.lang.annotation.ElementType;
import java.lang.annotation.Inherited;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.lang.annotation.Target;
import org.junit.jupiter.api.extension.ExtendWith;

/**
 * A test class (or method) whose {@link PropelInstance} parameters are fresh Paper servers
 * restored from {@link #snapshot()}, one per parameter per test, killed when the test ends.
 *
 * <pre>{@code
 * @PropelTest(snapshot = "junit-ci")
 * class MyPluginTest {
 *   @Test
 *   void createsAGroup(PropelInstance server) {
 *     server.exec("lp creategroup admins", "admins was successfully created");
 *   }
 * }
 * }</pre>
 */
@Target({ElementType.TYPE, ElementType.METHOD})
@Retention(RetentionPolicy.RUNTIME)
@Inherited
@ExtendWith(PropelExtension.class)
public @interface PropelTest {
  /** Snapshot id, id prefix or name (a name means its newest eligible snapshot). */
  String snapshot();

  /** How long a spawn may queue for capacity when every slot is busy (0: fail at once). */
  long waitCapacityMs() default 120_000;

  /** How long a spawn may take to become ready. */
  long timeoutMs() default 30_000;
}
