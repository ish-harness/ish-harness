import pytest
from ish.errors import IshError


EMPTY_WASI_COMMAND = bytes(
    [
        0,
        97,
        115,
        109,
        1,
        0,
        0,
        0,
        1,
        4,
        1,
        0x60,
        0,
        0,
        3,
        2,
        1,
        0,
        7,
        10,
        1,
        6,
        95,
        115,
        116,
        97,
        114,
        116,
        0,
        0,
        10,
        4,
        1,
        2,
        0,
        11,
    ]
)


def test_rust_wasi_runner_executes_wasm_and_returns_bytes():
    from ish import run_wasi_module

    result = run_wasi_module(
        EMPTY_WASI_COMMAND,
        profile={
            "required_isolation": "runtime",
            "limits": {
                "wall_time_ms": 1000,
                "memory_bytes": 131072,
                "output_bytes": 64,
            },
        },
        fuel_limit=100_000,
    )

    assert result == {
        "exit_code": 0,
        "timed_out": False,
        "output_truncated": False,
        "stdout": b"",
        "stderr": b"",
    }


def test_rust_wasi_runner_uses_runtime_isolation_when_profile_is_omitted():
    from ish import run_wasi_module

    result = run_wasi_module(EMPTY_WASI_COMMAND)
    assert result["exit_code"] == 0
    assert result["stdout"] == b""
    assert result["stderr"] == b""


def test_wasi_wrapper_forwards_inputs_to_rust_binding(monkeypatch):
    from ish.integrations import sandbox

    calls = []

    def invoke(module, **options):
        calls.append((module, options))
        return {"exit_code": 0, "stdout": b"", "stderr": b""}

    monkeypatch.setattr(sandbox._ish_core, "run_wasi_module_py", invoke)
    assert sandbox.run_wasi_module(EMPTY_WASI_COMMAND) == {
        "exit_code": 0,
        "stdout": b"",
        "stderr": b"",
    }

    assert calls == [(
        EMPTY_WASI_COMMAND,
        {
            "profile": None,
            "args": None,
            "env": None,
            "stdin": b"",
            "fuel_limit": None,
        },
    )]


def test_rust_wasi_runner_rejects_invalid_module_and_host_code():
    from ish import run_wasi_module

    with pytest.raises(IshError, match="invalid WASI WebAssembly module: expected `\\(`"):
        run_wasi_module(b"not wasm")
    with pytest.raises(TypeError):
        run_wasi_module("(module)")


@pytest.mark.asyncio
async def test_fetch_page_uses_shared_rust_tool_catalog_and_operation():
    from ish import WebTools

    web = WebTools()
    result = web.fetch_page("file:///tmp/blocked")
    assert result.startswith("Error fetching file:///tmp/blocked:")
    (fetch_page,) = web.agent_tools()
    assert fetch_page.name == "fetch_page"
    assert (
        fetch_page.parameters_schema["properties"]["max_chars"]["maximum"] == 1_000_000
    )
