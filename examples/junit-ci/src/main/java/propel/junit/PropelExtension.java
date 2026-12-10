// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import java.lang.reflect.AnnotatedElement;
import java.time.Duration;
import java.util.Map;
import java.util.Optional;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.extension.BeforeEachCallback;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.extension.ParameterContext;
import org.junit.jupiter.api.extension.ParameterResolutionException;
import org.junit.jupiter.api.extension.ParameterResolver;
import org.junit.platform.commons.support.AnnotationSupport;

/**
 * The JUnit 5 side of {@link PropelTest}: resolves {@link PropelInstance} parameters to fresh
 * servers (one spawn each, killed when the test ends, pass or fail) and {@link PropelClient}
 * parameters to the shared client; records every spawn in the run's {@link SpawnStats}.
 *
 * <p>Without a reachable daemon, tests are skipped, unless the system property {@code
 * propel.required=true} or the environment variable {@code PROPEL_REQUIRED=1} is set (CI), which
 * makes that a failure.
 */
public final class PropelExtension implements BeforeEachCallback, ParameterResolver {
  private static final ExtensionContext.Namespace NS = ExtensionContext.Namespace.create(PropelExtension.class);

  /** The client and the daemon's health, checked once per run; the root store closes it last. */
  static final class Daemon implements AutoCloseable {
    final PropelClient client;
    final Map<String, Object> health;
    final RuntimeException unavailable;

    Daemon() {
      PropelClient c = null;
      Map<String, Object> h = null;
      RuntimeException err = null;
      try {
        c = PropelClient.fromEnvironment();
        h = c.health();
      } catch (RuntimeException e) {
        err = e;
      }
      this.client = c;
      this.health = h;
      this.unavailable = err;
    }

    @Override
    public void close() {
      if (client != null) {
        client.close();
      }
    }
  }

  static boolean required() {
    return Boolean.getBoolean("propel.required") || "1".equals(System.getenv("PROPEL_REQUIRED"))
        || "true".equalsIgnoreCase(System.getenv("PROPEL_REQUIRED"));
  }

  private static Daemon daemon(ExtensionContext context) {
    return context.getRoot().getStore(NS).getOrComputeIfAbsent(Daemon.class, k -> new Daemon(), Daemon.class);
  }

  private static SpawnStats stats(ExtensionContext context) {
    return context.getRoot().getStore(NS).getOrComputeIfAbsent(SpawnStats.class, k -> new SpawnStats(), SpawnStats.class);
  }

  @Override
  public void beforeEach(ExtensionContext context) {
    Daemon d = daemon(context);
    if (d.unavailable == null) {
      return;
    }
    String why = "no Propel daemon at " + (d.client == null ? PropelClient.DEFAULT_URL : d.client.url()) + ": "
        + d.unavailable.getMessage();
    if (required()) {
      throw new IllegalStateException(why + " (propel.required is set)", d.unavailable);
    }
    Assumptions.abort(why);
  }

  @Override
  public boolean supportsParameter(ParameterContext p, ExtensionContext context) {
    Class<?> t = p.getParameter().getType();
    return t == PropelInstance.class || t == PropelClient.class;
  }

  @Override
  public Object resolveParameter(ParameterContext p, ExtensionContext context) {
    Daemon d = daemon(context);
    if (d.client == null) {
      throw new ParameterResolutionException("no Propel daemon", d.unavailable);
    }
    if (p.getParameter().getType() == PropelClient.class) {
      return d.client;
    }
    PropelTest cfg = config(context)
        .orElseThrow(() -> new ParameterResolutionException("PropelInstance parameters need @PropelTest(snapshot = …)"));
    PropelInstance i = d.client.spawn(cfg.snapshot(), Duration.ofMillis(cfg.timeoutMs()),
        Duration.ofMillis(cfg.waitCapacityMs()));
    // The method's store closes its AutoCloseable values when the test ends, pass or fail: a kill.
    context.getStore(NS).put(i.id(), i);
    stats(context).add(testName(context), i);
    return i;
  }

  /** {@code Class.method}, or {@code Class} alone for a class-level parameter ({@code @BeforeAll}, a constructor). */
  static String testName(ExtensionContext context) {
    String c = context.getTestClass().map(Class::getSimpleName).orElse(context.getDisplayName());
    return context.getTestMethod().map(m -> c + "." + m.getName()).orElse(c);
  }

  private static Optional<PropelTest> config(ExtensionContext context) {
    Optional<PropelTest> m = context.getTestMethod().flatMap(x -> find(x));
    return m.isPresent() ? m : context.getTestClass().flatMap(x -> find(x));
  }

  private static Optional<PropelTest> find(AnnotatedElement e) {
    return AnnotationSupport.findAnnotation(e, PropelTest.class);
  }
}
