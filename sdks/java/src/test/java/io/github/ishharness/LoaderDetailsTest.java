package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

import io.github.ishharness.errors.BudgetExceededDetails;
import io.github.ishharness.errors.BudgetExceededError;
import io.github.ishharness.errors.NativeLibraryError;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import org.junit.jupiter.api.Test;

/** The details of a loader failure are read with no library to ask. */
class LoaderDetailsTest {
  public static void main(String[] args) {
    var made = new BudgetExceededError("spent", new BudgetExceededDetails().withKind("x")); // built with no library, before anything asks for one
    System.out.print(made.getCode() + " " + made.getDetails().getKind() + " ");
    System.out.print(assertThrows(NativeLibraryError.class, () -> new Agent().validate()).getDetails().getPath());
  }

  @Test
  void theDetailsOfALoaderFailureAreReadWithoutALibrary() throws Exception {
    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-XX:TieredStopAtLevel=1", "-cp", System.getProperty("java.class.path"), LoaderDetailsTest.class.getName()).redirectError(ProcessBuilder.Redirect.INHERIT);
    builder.environment().put("ISH_NATIVE_LIBRARY", "/nonexistent/ish");
    Process process = builder.start();
    assertEquals("budget_exceeded x /nonexistent/ish", new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8));
    assertEquals(0, process.waitFor());
  }
}
