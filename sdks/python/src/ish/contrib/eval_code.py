"""Restricted expression tool backed by the shared Rust evaluator."""

import json

from ish import _ish_core
from ish.primitives.base import Tool


def _descriptor():
    envelope = json.loads(
        _ish_core.ish_invoke_json_py("sandbox.tools", json.dumps({"tool": "eval_code"}))
    )
    if not envelope.get("ok"):
        raise RuntimeError(envelope.get("error", "Could not load sandbox tools"))
    return envelope["data"]["tools"][0]


async def eval_code(code: str) -> str:
    """Evaluate deterministic arithmetic, JSON and collection expressions."""
    response = json.loads(
        _ish_core.ish_invoke_json_py(
            "sandbox.eval_expression", json.dumps({"code": code})
        )
    )
    if not response.get("ok"):
        raise RuntimeError(response.get("error", "Expression evaluation failed"))
    # The shared evaluator reports expression failures as its canonical output
    # string, so preserve that Rust-owned result unchanged.
    return response["data"]["output"]


_eval_descriptor = _descriptor()
eval_code = Tool(
    eval_code,
    name=_eval_descriptor["name"],
    description=_eval_descriptor["description"],
)
eval_code.parameters_schema = _eval_descriptor["parameters"]
