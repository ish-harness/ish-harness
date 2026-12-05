import base64
import pytest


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


def test_wasi_wrapper_omits_unset_options_for_rust_defaults(monkeypatch):
    import json
    from ish.integrations import sandbox

    requests = []

    def invoke(operation, payload):
        requests.append((operation, json.loads(payload)))
        return json.dumps({
            "ok": True,
            "data": {
                "exit_code": 0,
                "timed_out": False,
                "output_truncated": False,
                "stdout_b64": "",
                "stderr_b64": "",
            },
        })

    monkeypatch.setattr(sandbox._ish_core, "ish_invoke_json_py", invoke)
    sandbox.run_wasi_module(EMPTY_WASI_COMMAND)

    operation, request = requests[0]
    assert operation == "sandbox.wasm.execute"
    assert request == {
        "module_b64": base64.b64encode(EMPTY_WASI_COMMAND).decode("ascii")
    }


def test_rust_wasi_runner_rejects_invalid_module_and_host_code():
    from ish import run_wasi_module

    with pytest.raises(ValueError, match="invalid WASI WebAssembly module"):
        run_wasi_module(b"not wasm")
    with pytest.raises(TypeError):
        run_wasi_module("(module)")


@pytest.mark.asyncio
async def test_fetch_page_uses_shared_rust_tool_catalog_and_operation():
    from ish import fetch_page

    result = await fetch_page("file:///tmp/blocked")
    assert result.startswith("Error fetching file:///tmp/blocked:")
    assert (
        fetch_page.parameters_schema["properties"]["max_chars"]["maximum"] == 1_000_000
    )
