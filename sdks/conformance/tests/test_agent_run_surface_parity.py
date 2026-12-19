"""Keep every Rust agent.run option reachable from all six SDK surfaces.

Every SDK is generated from the Rust schema (sdks/generator/describe/api.json), so each SDK's public `AgentRunRequest` must
declare every property of the `agent.run` request schema, read from the SDK's own API lock (the real public declarations).
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdks/conformance"))
import sdk_signature_model as sm  # noqa: E402

DESCRIPTION = json.loads((ROOT / "sdks/generator/describe/api.json").read_text())["types"]["AgentRunRequest"]


def test_the_description_covers_every_rust_agent_run_property() -> None:
    """Every `agent.run` request property is one member of the described `AgentRunRequest` (by its public name, its wire key, or
    as a wire-only member): nothing Rust accepts is left out of what the SDKs are generated from."""
    schema = json.loads((ROOT / "crates/ish-core/schemas/operation-schemas.json").read_text())["operations"]["agent.run"]["request_schema"]["properties"]
    described = {f["name"] for f in DESCRIPTION["fields"]} | {f["key"] for f in DESCRIPTION["fields"] if f.get("key")} | {w["key"] for w in DESCRIPTION["wire_fields"]}
    assert not set(schema) - described, f"agent.run properties the description does not carry: {sorted(set(schema) - described)}"


def test_every_rust_agent_run_field_is_exposed_by_each_sdk() -> None:
    """Each SDK's public `AgentRunRequest` declares every member the description gives callers (`render: filled` members are the
    classes' own: the SDK sends them, the caller never names them), read from the SDK's own API lock (the real public declarations)."""
    expected = {f["name"] for f in DESCRIPTION["fields"] if f.get("render") != "filled"}
    models = sm.load_models()
    missing: dict[str, list[str]] = {}
    for sdk, model in models.items():
        fields = {k[2] for k in model.types["agentrunrequest"].members if k[0] in ("field", "method")}
        gone = [name for name in sorted(expected) if sm.key(name) not in fields]
        if gone:
            missing[sdk] = gone
    assert not missing, f"described agent.run members missing from SDK APIs: {missing}"
