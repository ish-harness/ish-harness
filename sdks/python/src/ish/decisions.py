"""Typed client for Rust-owned model decision requests."""
from __future__ import annotations

import json
from typing import Any

from ish import _ish_core


class DecisionsClient:
    def __init__(self, *, provider: str = "openai", model: str = "gpt-4o-mini",
                 base_url: str | None = None, api_key: str | None = None, **options: Any):
        # Omit core defaults so Rust remains their sole source of truth.
        self._defaults = dict(options)
        if provider != "openai":
            self._defaults["provider"] = provider
        if model != "gpt-4o-mini":
            self._defaults["model"] = model
        if base_url is not None:
            self._defaults["base_url"] = base_url
        if api_key is not None:
            self._defaults["api_key"] = api_key

    def decide(self, input: str, questions: list[dict[str, Any]], **overrides: Any) -> dict[str, Any]:
        payload = {**self._defaults, **overrides, "input": input, "questions": questions}
        envelope = json.loads(_ish_core.ish_invoke_json_py("model.decide", json.dumps(payload)))
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", "model.decide failed"))
        return envelope["data"]
