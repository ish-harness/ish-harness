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

# Fields every SDK fills in itself from objects the caller already passes (the handler tables and the stream handle):
# the host-subagent table and registered tool names come from the agent's handlers, `delegation` is forwarded by Rust's own
# nested-run payload. Rust validates all four.
SDK_FILLED_FIELDS = {"host_subagents", "registered_tools", "delegation", "stream_handle"}


def test_every_rust_agent_run_field_is_exposed_by_each_sdk() -> None:
    schema = json.loads((ROOT / "crates/ish-core/schemas/operation-schemas.json").read_text())["operations"]["agent.run"]["request_schema"]["properties"]
    models = sm.load_models()
    missing: dict[str, list[str]] = {}
    for sdk, model in models.items():
        fields = {k[2] for k in model.types["agentrunrequest"].members if k[0] == "field"}
        gone = [name for name in schema if name not in SDK_FILLED_FIELDS and sm.key(name) not in fields]
        if gone:
            missing[sdk] = gone
    assert not missing, f"Rust agent.run fields missing from SDK APIs: {missing}"
