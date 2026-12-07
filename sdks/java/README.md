# `ish-harness` (Java SDK)

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/LICENSE)
[![Java](https://img.shields.io/badge/Java-25%2B-orange.svg)](https://openjdk.org/)
[![Docs](https://img.shields.io/badge/Docs-ish--harness.github.io-blue.svg)](https://ish-harness.github.io/)

Official Java 25+ bindings for the **Isolated State Harness (`ish-harness`)** Rust runtime using the Foreign Function & Memory API (Panama)—no JNI required.

---

## Official Documentation

- **[Getting Started & Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart)** — Installation, model setup, and your first agent.
- **[SDK Installation Guide](https://ish-harness.github.io/docs/getting-started/sdks)** — Coordinates and bundled native runtime libraries.
- **[Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)** — Agent options, tools, streaming, cancellation, and subagents.
- **[Model Providers & Cascades](https://ish-harness.github.io/docs/integrations/models)** — OpenAI-compatible, Anthropic, Gemini, and `ModelCascade` fallback.
- **[Context & State](https://ish-harness.github.io/docs/api-reference/context)** — `ContextStore`, progressive retrieval, and optimistic concurrency.
- **[Persistence & Approvals](https://ish-harness.github.io/docs/persistence)** — SQLite WAL traces, state snapshots, and approval gates.
- **[MCP & Protocols](https://ish-harness.github.io/docs/integrations/protocols/mcp)** — MCP, A2A, ACP, and AG-UI integrations.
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

## Tools & Streaming

Attach Java tool callbacks and stream events with `agent.stream(...)` (see the [Agent API Reference](https://ish-harness.github.io/docs/api-reference/agent)):

```java
import io.github.ishharness.Agent;
import io.github.ishharness.IshClient;
import java.util.Map;

try (IshClient ish = IshClient.load();
     IshClient.AgentRequest request = new IshClient.AgentRequest("What is the weather in Boston?")
         .model("gpt-4o-mini")
         .tool("get_weather", "Get the current weather for a city.",
             Map.of("type", "object",
                    "properties", Map.of("city", Map.of("type", "string")),
                    "required", new String[]{"city"}),
             args -> Map.of("city", args.path("city").asText(), "forecast", "Sunny, 20C"));
     Agent agent = new Agent(ish, request)) {
    agent.stream(event -> System.out.println(event));
}
```

---

## Context, Workflows, Persistence & Protocols

Visit [ish-harness.github.io](https://ish-harness.github.io/) for complete guides on all runtime capabilities:

- **Context, Skills & Memory** ([Context docs](https://ish-harness.github.io/docs/api-reference/context)): `ContextStore` (progressive retrieval and optimistic concurrency), `SkillCatalog`, `MemoryStore`, and `ContextOffloader`.
- **Model Cascades & Interceptors** ([Models](https://ish-harness.github.io/docs/integrations/models) · [Interceptors](https://ish-harness.github.io/docs/api-reference/interceptors)): `ModelCascade` fallback, lifecycle hooks, guardrails, and policy callbacks.
- **Durable Workflows & SQLite WAL** ([Persistence](https://ish-harness.github.io/docs/persistence)): `DurableWorkflow`, traces, state snapshots, and approval gates.
- **MCP & Sandboxing** ([MCP docs](https://ish-harness.github.io/docs/integrations/protocols/mcp)): MCP clients and sandboxed execution tools.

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
