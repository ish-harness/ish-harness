"""The filesystem tool catalog is Rust's (kills ISH_ABI_MUTATE=sandbox.tools)."""

from ish.integrations.sandbox import filesystem_tools


def test_filesystem_tool_catalog_comes_from_rust(tmp_path):
    tools = filesystem_tools(tmp_path)
    assert [tool.name for tool in tools] == [
        "read_file", "write_file", "edit_file", "delete", "ls", "glob", "grep", "execute",
    ]
