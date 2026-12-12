# ish-models

LLM wire protocols, provider clients, streaming SSE framing, and gateway aggregation for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-models
```

## Features

- **Provider Adapters**: Native clients for OpenAI Chat & Responses, Anthropic Messages with ephemeral cache control, Google Gemini, and Ollama.
- **ModelCascade**: Automatic failover cascade with exponential backoff and Retry-After HTTP header respect.
- **Gateway Support**: OpenRouter, LiteLLM, and Portkey cost extraction (`x-litellm-response-cost`, `usage.cost`).

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-models)
