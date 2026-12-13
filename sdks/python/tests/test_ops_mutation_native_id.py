"""Generated ids are Rust's (kills ISH_ABI_MUTATE=id.generate)."""

import re

from ish import _ish_core


def test_generated_tool_call_id_comes_from_rust():
    assert re.fullmatch(r"call_[0-9a-f]{8}", _ish_core.generate_id_py("call_", 8))
