package io.github.ishharness.conformance;

import io.github.ishharness.*;
import io.github.ishharness.errors.*;
import io.github.ishharness.types.*;

import com.fasterxml.jackson.databind.JsonNode;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;

/** The Java conformance runner (main.rs fn main): runs the case from ISH_CONFORMANCE_CASE_FILE or
 * ISH_CONFORMANCE_CASE_JSON and prints its output as one line of UTF-8 JSON. */
public final class ConformanceRunner {
  private ConformanceRunner() {}

  public static void main(String[] args) {
    PrintStream stdout = new PrintStream(new FileOutputStream(FileDescriptor.out), true, StandardCharsets.UTF_8);
    PrintStream stderr = new PrintStream(new FileOutputStream(FileDescriptor.err), true, StandardCharsets.UTF_8);
    String output;
    try {
      if (System.getenv(SessionFunctions.ACP_CHILD) != null) {
        SessionFunctions.serveAcp(); // the child process of a session_functions case serves the case's agent and prints nothing itself
        System.exit(0);
      }
      output = Host.MAPPER.writeValueAsString(runCase());
    } catch (Host.InvokeError error) {
      fail(stderr, error.message);
      return;
    } catch (IshError error) {
      fail(stderr, error.getMessage());
      return;
    } catch (Exception error) {
      fail(stderr, String.valueOf(error.getMessage() == null ? error : error.getMessage()));
      return;
    }
    stdout.println(output);
    stdout.flush();
    System.exit(0);
  }

  /** run_case: the early-return kinds answer from CaseSetup.early; every other case runs the agent and the probes.
   * Whatever run_case owned is released when it returns, as the Rust locals are dropped. */
  static JsonNode runCase() {
    Ctx c = CaseSetup.start();
    try {
      JsonNode early = CaseSetup.early(c);
      if (early != null) {
        return early;
      }
      CaseSetup.run(c);
      return CaseProbes.finish(c);
    } finally {
      CaseProbes.cleanup(c);
    }
  }

  private static void fail(PrintStream stderr, String message) {
    stderr.println("Java conformance runner failed: " + message);
    stderr.flush();
    System.exit(1);
  }
}
