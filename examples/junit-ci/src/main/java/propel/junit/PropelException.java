// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import java.util.Map;

/**
 * An error from the Propel daemon: its stable {@code code} (e.g. {@code capacity_exhausted},
 * {@code expect_not_matched}, {@code not_found}), message and HTTP status, as in the API's
 * {@code {"error":{…}}} body. A daemon that can't be reached is {@code daemon_unreachable} with
 * status 0.
 */
public final class PropelException extends RuntimeException {
  private static final long serialVersionUID = 1L;

  private final int status;
  private final String code;
  private final boolean retryable;
  private final transient Map<String, Object> details;

  public PropelException(int status, String code, String message, boolean retryable, Map<String, Object> details) {
    super(code + ": " + message);
    this.status = status;
    this.code = code;
    this.retryable = retryable;
    this.details = details == null ? Map.of() : details;
  }

  PropelException(String code, String message, Throwable cause) {
    super(code + ": " + message, cause);
    this.status = 0;
    this.code = code;
    this.retryable = true;
    this.details = Map.of();
  }

  /** The HTTP status (0 when no response arrived). */
  public int status() {
    return status;
  }

  /** The stable error code (spec §5.1 exit-code table). */
  public String code() {
    return code;
  }

  /** Whether the same request can succeed later unchanged ({@code capacity_exhausted}, …). */
  public boolean retryable() {
    return retryable;
  }

  /** The error's {@code details} object (empty when it had none). */
  public Map<String, Object> details() {
    return details;
  }
}
