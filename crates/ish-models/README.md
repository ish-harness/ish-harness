# ish-models

LLM wire protocols, provider clients, streaming SSE framing, and gateway aggregation for `ish-harness`.

## Features
- **Provider Adapters**: Native clients for OpenAI Chat & Responses, Anthropic Messages with ephemeral cache control, Google Gemini, and Ollama.
- **ModelCascade**: Automatic failover cascade with exponential backoff and Retry-After HTTP header respect.
- **Gateway Support**: OpenRouter, LiteLLM, and Portkey cost extraction (`x-litellm-response-cost`, `usage.cost`).
