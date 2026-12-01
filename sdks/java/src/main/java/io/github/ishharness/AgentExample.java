package io.github.ishharness;

import java.nio.file.Path;

/** Minimal example that loads the Rust library and runs one chat completion. */
public final class AgentExample {
  /** Creates the example entry point. */
  public AgentExample() {}

  /**
   * Runs the example, optionally loading the native library from the first argument.
   * @param args optional native-library path
   */
  public static void main(String[] args) {
    try (IshClient ish =
        args.length > 0 && args[0] != null && !args[0].isBlank()
            ? new IshClient(Path.of(args[0]))
            : IshClient.load()) {
      var request =
          new IshClient.AgentRequest(
                  "gpt-4o-mini",
                  "You are a helpful assistant.",
                  "Give me one short fact about Rust.")
              .provider("openai_chat");
      System.out.println(ish.runAgent(request).toPrettyString());
    }
  }
}
