package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.ishharness.errors.IshError;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.Test;

/** A failed close of a connector store is told once: close() raises it and nothing is warned; a store nobody closed is one warning. */
class StoreCloseTest {
  private static final CountDownLatch CLOSED = new CountDownLatch(1);

  private static Persistence failing() {
    return new Persistence(new PersistenceOptions().withStorage(request -> null).withStorageClose(() -> {
      CLOSED.countDown();
      throw new IllegalStateException("disk close failed");
    }));
  }

  /** The child's part: {@code close} or {@code drop}. */
  public static void main(String[] args) throws InterruptedException {
    if (args[0].equals("close")) {
      assertEquals("disk close failed", assertThrows(IshError.class, failing()::close).getMessage());
      return;
    }
    failing();
    for (int turn = 0; turn < 500 && CLOSED.getCount() > 0; turn++) {
      System.gc();
      CLOSED.await(20, TimeUnit.MILLISECONDS);
    }
    assertTrue(CLOSED.getCount() == 0, "the store was never released");
    Thread.sleep(1000); // the warning follows the close function
  }

  private static String outputOf(String part) throws Exception {
    Process process = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-XX:TieredStopAtLevel=1", "-cp", System.getProperty("java.class.path"), StoreCloseTest.class.getName(), part).redirectErrorStream(true).start();
    String output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
    assertEquals(0, process.waitFor(), output);
    return output;
  }

  @Test
  void aFailedStoreCloseIsToldOnce() throws Exception {
    String raised = outputOf("close");
    assertEquals(1, raised.split("ish: warning:", -1).length, raised);
    String dropped = outputOf("drop");
    assertEquals(2, dropped.split("ish: warning:", -1).length, dropped);
    assertTrue(dropped.contains("disk close failed"), dropped);
  }
}
