"""The eval_code tool's identity is Rust's sandbox catalog entry (kills ISH_ABI_MUTATE=sandbox.tools)."""

from ish import CodeEvaluator


def test_eval_code_tool_metadata_comes_from_the_rust_catalog():
    (tool,) = CodeEvaluator().agent_tools()
    assert tool.name == "eval_code"
    assert tool.parameters_schema["required"] == ["code"]


def test_eval_code_evaluates_through_rust():
    assert CodeEvaluator().eval_code("1 + 2") == "3"
