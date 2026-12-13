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
    import base64
    from ish.functions import run_wasi_module

    result = run_wasi_module(
        module_b64=base64.b64encode(EMPTY_WASI_COMMAND).decode(),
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
        "stdout_b64": "",
        "stderr_b64": "",
    }


def test_rust_wasi_runner_uses_runtime_isolation_when_profile_is_omitted():
    import base64
    from ish.functions import run_wasi_module

    result = run_wasi_module(module_b64=base64.b64encode(EMPTY_WASI_COMMAND).decode())
    assert result["exit_code"] == 0
    assert result["stdout_b64"] == ""
    assert result["stderr_b64"] == ""


def test_rust_wasi_runner_rejects_invalid_module_and_host_code():
    import base64
    from ish.functions import run_wasi_module

    with pytest.raises(IshError, match="invalid WASI WebAssembly module: expected `\\(`"):
        run_wasi_module(module_b64=base64.b64encode(b"not wasm").decode())
    with pytest.raises(TypeError):
        run_wasi_module(module_b64=b"(module)")


@pytest.mark.asyncio
async def test_fetch_page_uses_shared_rust_tool_catalog_and_operation():
    from ish import WebTools

    web = WebTools()
    result = web.fetch_page("file:///tmp/blocked")
    assert result.startswith("Error fetching file:///tmp/blocked:")
    (fetch_page,) = web.agent_tools()
    assert fetch_page.name == "fetch_page"
    assert (
        fetch_page.parameters["properties"]["max_chars"]["maximum"] == 1_000_000
    )
