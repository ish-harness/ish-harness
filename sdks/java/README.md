# `ish-harness` (Java SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Java](https://img.shields.io/badge/Java-25%2B-orange.svg)](https://openjdk.org/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Official Java 25+ bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime using the Foreign Function & Memory API (Panama)—no JNI required.

---

## Documentation

- **[Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[Java SDK Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Coordinates and runtime configuration.
- **[Agent API](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, lifecycle hooks, and execution.
- **[Model Providers](https://ish-harness.github.io/docs/integrations/models)** — Provider configuration and `ModelCascade` fallback.
- **[Persistence](https://ish-harness.github.io/docs/persistence)** — SQLite WAL, state snapshots, and approval gates.
- **[Runnable Examples](https://github.com/ish-harness/ish-examples/tree/main/java)** — End-to-end Java examples.

---

## Installation

### Maven

```xml
<dependency>
  <groupId>io.github.ish-harness</groupId>
  <artifactId>ish-harness</artifactId>
  <version>0.1.2</version>
</dependency>
```

### Gradle

```groovy
implementation "io.github.ish-harness:ish-harness:0.1.2"
```

Requires **JDK 25+**. The published Maven artifact bundles prebuilt native libraries for **Linux x64**, **Linux ARM64**, **macOS ARM64**, and **Windows x64**—`IshClient.load()` extracts and loads the matching library automatically with no Rust toolchain required.

---

## Quickstart

Set `OPENAI_API_KEY` (and optionally `OPENAI_BASE_URL`), then run an agent:

```java
import io.github.ishharness.Agent;
import io.github.ishharness.IshClient;

try (IshClient ish = IshClient.load();
     IshClient.AgentRequest request = new IshClient.AgentRequest("Explain a Rust ownership rule in one sentence.")
         .model("gpt-4o-mini")
         .systemPrompt("Answer clearly and briefly.");
     Agent agent = new Agent(ish, request)) {
    System.out.println(agent.run().path("content").asText());
}
```

---

## Key Capabilities

- **Agents & Java Tools** — Synchronous and streaming `Agent` execution with Java tool callbacks, cancellation tokens, and policy hooks.
- **Model Providers & Cascades** — OpenAI-compatible, Anthropic, Gemini, and ordered `ModelCascade` fallback configuration.
- **Context, Skills & Memory** — `ContextStore` (progressive retrieval and optimistic concurrency), `SkillCatalog`, `MemoryStore`, and `ContextOffloader`.
- **Durable Workflows & Persistence** — SQLite WAL traces, state snapshots, approval gates, and resumable workflows.
- **MCP & Sandboxing** — MCP client/transport helpers and sandboxed execution tools.

---

## Building from Source

From a clone of [`ish-harness/ish-harness`](https://github.com/ish-harness/ish-harness):

```bash
cargo build -p ish-core --release --locked
mvn -f sdks/java/pom.xml -Dish.native.library="$PWD/target/release/libish_core.dylib" test
```

(Use `libish_core.so` on Linux or `ish_core.dll` on Windows, or pass a path to `new IshClient(Path)` / `ISH_NATIVE_LIBRARY`.)

---

## License

Licensed under the [Apache License 2.0](https://github.com/ish-harness/ish-harness/blob/main/LICENSE).
