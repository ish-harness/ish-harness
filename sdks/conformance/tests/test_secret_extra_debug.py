"""A type whose `extra` is secret hides it in its debug text also when it has no other secret member."""

from __future__ import annotations

import copy
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path[:0] = [str(ROOT / "sdks/generator" / name) for name in ("", "emit", "describe")]
import csharp  # noqa: E402
import go  # noqa: E402
import rust  # noqa: E402

API = json.loads((ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))


def only_extra_is_secret() -> tuple[dict, dict]:
    api = copy.deepcopy(API)
    for kind in api["types"].values():
        for field in kind.get("fields", []):
            field.pop("secret", None)
    provider = api["types"]["ModelProvider"]
    assert provider["secret_extra"]
    return api, provider


def test_csharp_hides_extra_without_another_secret_member():
    api, provider = only_extra_is_secret()
    assert 'Redacted.Text(Extra, "DebugValues")' in csharp.Emitter(api).struct_cs(provider)


def test_go_hides_extra_without_another_secret_member():
    api, provider = only_extra_is_secret()
    emitter = go.Emitter(api, "")
    text = emitter.types_go(emitter.is_public("ModelProvider"))
    assert 'Extra: core.Redacted(v.Extra, "DebugValues")' in text and '\t"fmt"\n' in text


def test_rust_hides_extra_without_another_secret_member():
    api, provider = only_extra_is_secret()
    text = rust.Emitter(api).struct_rs(provider)
    assert "impl std::fmt::Debug for ModelProvider" in text and "crate::runtime::" in text and "#[derive(Debug" not in text
