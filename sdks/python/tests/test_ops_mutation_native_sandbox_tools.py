"""The filesystem tool catalog is Rust's (kills ISH_ABI_MUTATE=sandbox.tools)."""

from ish.integrations.sandbox import filesystem_tools


def test_filesystem_tool_catalog_comes_from_rust(tmp_path):
    tools = filesystem_tools(tmp_path).tools
    assert [tool.name for tool in tools] == [
        "read_file", "write_file", "edit_file", "delete", "ls", "glob", "grep", "execute",
    ]


def test_filesystem_tools_are_rust_operation_tools_bound_to_the_sandbox(tmp_path):
    from ish.integrations.sandbox import LocalSandbox

    with LocalSandbox(tmp_path) as sandbox:
        tool_set = filesystem_tools(sandbox)
        handle = sandbox._native._handle
        assert all(tool.operation and tool.base_payload["handle"] == handle for tool in tool_set.tools)
        tool_set.close()  # a sandbox the caller passed stays open
        from ish import _ish_core

        _ish_core._call("sandbox.ls", {"handle": handle})


def test_a_tool_set_owns_the_sandbox_it_opened_for_a_path(tmp_path):
    import pytest
    from ish.errors import IshError
    from ish import _ish_core

    with filesystem_tools(tmp_path) as tool_set:
        handle = tool_set._owned._native._handle
        _ish_core._call("sandbox.ls", {"handle": handle})
    with pytest.raises(IshError):
        _ish_core._call("sandbox.ls", {"handle": handle})
    tool_set.close()  # closing again does nothing
