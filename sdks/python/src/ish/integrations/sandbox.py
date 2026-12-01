import asyncio, base64, json, os


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


async def _c(_v=None):
    return _v


def _sandbox_operation(operation: str, payload: dict[str, object]) -> dict[str, object]:
    envelope = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload)))
    if not envelope.get("ok"):
        raise ValueError(envelope.get("error", f"{operation} failed"))
    return envelope["data"]


def _process_timeout_ms(timeout_seconds: float) -> int:
    return int(
        _sandbox_operation(
            "sandbox.process.options", {"timeout_seconds": timeout_seconds}
        )["timeout_ms"]
    )


from pathlib import Path
from typing import Any, Optional, Protocol, Union
from ish import _ish_core
from ish.primitives.base import Tool, tool
from ish.contrib.eval_code import eval_code


def assess_sandbox_profile(
    profile: dict[str, Any], capabilities: dict[str, Any]
) -> dict[str, Any]:
    try:
        payload = json.dumps(
            {"profile": profile, "capabilities": capabilities},
            sort_keys=True,
            separators=(",", ":"),
            allow_nan=False,
        )
    except (TypeError, ValueError) as exc:
        raise ValueError(
            f"Sandbox profile and capabilities must be finite JSON: {exc}"
        ) from exc
    response = json.loads(_ish_core.ish_invoke_json_py("sandbox.assess", payload))
    not response.get("ok") and (_ for _ in ()).throw(
        ValueError(response.get("error", "Rust sandbox profile assessment failed"))
    )
    return response["data"]


def run_wasi_module(
    module: Union[bytes, bytearray, memoryview],
    *,
    profile: Optional[dict[str, Any]] = None,
    args: Optional[list[str]] = None,
    env: Optional[dict[str, str]] = None,
    stdin: Union[bytes, bytearray, memoryview] = b"",
    fuel_limit: Optional[int] = None,
) -> dict[str, Any]:
    not isinstance(module, (bytes, bytearray, memoryview)) and (_ for _ in ()).throw(
        TypeError("module must be bytes-like WebAssembly or WAT data")
    )
    not isinstance(stdin, (bytes, bytearray, memoryview)) and (_ for _ in ()).throw(
        TypeError("stdin must be bytes-like")
    )
    req = {
        "module_b64": base64.b64encode(bytes(module)).decode("ascii"),
        "args": args or [],
        "env": env or {},
        "stdin_b64": base64.b64encode(bytes(stdin)).decode("ascii"),
        "fuel_limit": fuel_limit,
    }
    if profile is not None:
        req["profile"] = profile
    try:
        payload = json.dumps(
            req, sort_keys=True, separators=(",", ":"), allow_nan=False
        )
    except (TypeError, ValueError) as exc:
        raise ValueError(
            f"WASI request must contain finite JSON values: {exc}"
        ) from exc
    response = json.loads(_ish_core.ish_invoke_json_py("sandbox.wasm.execute", payload))
    not response.get("ok") and (_ for _ in ()).throw(
        ValueError(response.get("error", "Rust WASI execution failed"))
    )
    result = response["data"]
    try:
        result["stdout"], result["stderr"] = (
            base64.b64decode(result.pop("stdout_b64"), validate=True),
            base64.b64decode(result.pop("stderr_b64"), validate=True),
        )
    except (KeyError, ValueError) as exc:
        raise RuntimeError(
            f"Rust WASI response contained invalid output encoding: {exc}"
        ) from exc
    return result


class Sandbox(Protocol):
    async def read_file(self, path: str, offset: int = 1, limit: int = 2000) -> str: ...
    async def write_file(self, path: str, content: str) -> str: ...
    async def edit_file(self, path: str, target: str, replacement: str) -> str: ...
    async def delete(self, path: str, recursive: bool = False) -> str: ...
    async def ls(self, path: str = ".") -> str: ...
    async def glob(self, pattern: str = "*", path: str = ".") -> str: ...
    async def grep(
        self, query: str, path: str = ".", case_sensitive: bool = True
    ) -> str: ...
    async def execute(self, command: str, timeout: float = 30.0) -> str: ...


class LocalSandbox:
    __init__ = lambda self, root_dir=".": (
        setattr(self, "_native", _ish_core.NativeSandbox(str(root_dir))),
        setattr(self, "root_dir", Path(self._native.root_dir())),
        None,
    )[-1]
    _resolve = lambda self, rel: Path(self._native.resolve(rel))
    read_file = lambda self, path, offset=1, limit=2000: _c(
        self._native.read_file(path, offset, limit)
    )
    write_file = lambda self, path, content: _c(self._native.write_file(path, content))
    edit_file = lambda self, path, target, replacement: _c(
        self._native.edit_file(path, target, replacement)
    )
    delete = lambda self, path, recursive=False: _c(
        self._native.delete(path, recursive)
    )
    ls = lambda self, path=".": _c(self._native.ls(path))
    glob = lambda self, pattern="*", path=".": _c(self._native.glob(pattern, path))
    grep = lambda self, query, path=".", case_sensitive=True: _c(
        self._native.grep(query, path, case_sensitive)
    )

    async def execute(self, command: str, timeout: float = 30.0) -> str:
        try:
            out, err, code, timed_out = await self._native.execute_process(
                command, _process_timeout_ms(timeout)
            )
            return _sandbox_operation("sandbox.process.format", {
                "style": "local", "stdout": out, "stderr": err,
                "exit_code": code, "timed_out": timed_out,
                "timeout_seconds": timeout,
            })["text"]
        except asyncio.CancelledError:
            raise
        except Exception as err:
            return _sandbox_operation("sandbox.process.format", {
                "style": "local", "error_message": str(err),
            })["text"]


def filesystem_tools(sandbox_or_path=None, *, root_dir=None):
    """Create the portable Rust-defined filesystem tool set for an agent.

    The Python callback wrappers remain for compatibility. Their names,
    descriptions, schemas, and capability metadata come from the Rust catalog
    shared with the TypeScript, C#, and Java sandbox wrappers.
    """
    target = root_dir if root_dir is not None else sandbox_or_path or "."
    sandbox = (
        LocalSandbox(root_dir=target) if isinstance(target, (str, Path)) else target
    )
    response = json.loads(_ish_core.ish_invoke_json_py("sandbox.tools", "{}"))
    if not response.get("ok"):
        raise RuntimeError(response.get("error", "Rust sandbox tool catalog failed"))
    tools = []
    for descriptor in response["data"]["tools"]:
        target_tool = eval_code if descriptor["name"] == "eval_code" else getattr(sandbox, descriptor["name"])
        base_payload = descriptor.get("base_payload", {})

        async def invoke_tool(_target=target_tool, _base=base_payload, **arguments):
            return await _target(**{**_base, **arguments})

        item = Tool(
            invoke_tool,
            name=descriptor["name"],
            description=descriptor["description"],
            read_only=descriptor["read_only"],
            mutates=descriptor["mutates"],
        )
        item.parameters_schema = descriptor["parameters"]
        item.parallel_safe = descriptor["parallel_safe"]
        tools.append(item)
    return tools


@tool(name="fetch_page", description="Fetch a web page URL and extract clean text.")
async def fetch_page(
    url: str,
    max_chars: int = 10000,
    *,
    timeout_seconds: Optional[float] = None,
    max_redirects: Optional[int] = None,
    user_agent: Optional[str] = None,
    max_response_bytes: Optional[int] = None,
) -> str:
    try:
        request_payload: dict[str, Any] = {"url": url, "max_chars": max_chars}
        if timeout_seconds is not None:
            request_payload["timeout_seconds"] = timeout_seconds
        if max_redirects is not None:
            request_payload["max_redirects"] = max_redirects
        if user_agent is not None:
            request_payload["user_agent"] = user_agent
        if max_response_bytes is not None:
            request_payload["max_response_bytes"] = max_response_bytes
        payload = json.dumps(
            request_payload, separators=(",", ":"), allow_nan=False
        )
        envelope = json.loads(
            await asyncio.to_thread(
                _ish_core.ish_invoke_json_py, "web.fetch_page", payload
            )
        )
        if not envelope.get("ok"):
            return f"Error fetching {url}: {envelope.get('error', 'Rust page fetch failed')}"
        return envelope["data"]["output"]
    except asyncio.CancelledError:
        raise
    except Exception as err:
        return f"Error fetching {url}: {type(err).__name__}: {err}"


def _apply_shared_fetch_page_metadata() -> None:
    envelope = json.loads(_ish_core.ish_invoke_json_py("web.tools", "{}"))
    if not envelope.get("ok"):
        raise RuntimeError(envelope.get("error", "Rust web tool catalog failed"))
    descriptor = next(
        (item for item in envelope["data"]["tools"] if item["name"] == "fetch_page"),
        None,
    )
    if descriptor is None:
        raise RuntimeError("Rust web tool catalog omitted fetch_page")
    fetch_page.description = descriptor["description"]
    fetch_page.parameters_schema = descriptor["parameters"]


_apply_shared_fetch_page_metadata()


class ProcessSandbox(LocalSandbox):
    def __init__(
        self,
        root_dir: Union[str, Path] = ".",
        max_memory_bytes: Optional[int] = None,
        max_cpu_seconds: Optional[int] = None,
        default_timeout: float = 30.0,
    ):
        super().__init__(root_dir)
        options = _sandbox_operation("sandbox.process.options", {
            "max_memory_bytes": max_memory_bytes,
            "max_cpu_seconds": max_cpu_seconds,
            "default_timeout": default_timeout,
        })
        self._apply_memory_limit = options["apply_memory_limit"]
        self._apply_cpu_limit = options["apply_cpu_limit"]
        self._disable_memory_limit = options["disable_memory_limit"]
        self._disable_cpu_limit = options["disable_cpu_limit"]
        self.max_memory_bytes = options["max_memory_bytes"]
        self.max_cpu_seconds = options["max_cpu_seconds"]
        self.default_timeout = options["default_timeout"]

    async def execute(self, command: str, timeout: Optional[float] = None) -> str:
        eff = timeout if timeout is not None else self.default_timeout
        try:
            out, err, code, timed_out = await self._native.execute_process(
                command,
                _process_timeout_ms(eff),
                self.max_cpu_seconds if self._apply_cpu_limit else None,
                self.max_memory_bytes if self._apply_memory_limit else None,
                self._apply_cpu_limit,
                self._apply_memory_limit,
                True,
                self._disable_cpu_limit,
                self._disable_memory_limit,
            )
            return _sandbox_operation("sandbox.process.format", {
                "style": "process", "stdout": out, "stderr": err,
                "exit_code": code, "timed_out": timed_out,
                "timeout_seconds": eff,
            })["text"]
        except asyncio.CancelledError:
            raise
        except Exception as err:
            return _sandbox_operation("sandbox.process.format", {
                "style": "process", "error_type": type(err).__name__,
                "error_message": str(err),
            })["text"]


class KernelSandbox(ProcessSandbox):
    def __init__(
        self,
        root_dir: Union[str, Path] = ".",
        network: bool = True,
        max_memory_bytes: Optional[int] = None,
        max_cpu_seconds: Optional[int] = None,
        default_timeout: float = 30.0,
    ):
        super().__init__(
            root_dir=root_dir,
            max_memory_bytes=max_memory_bytes,
            max_cpu_seconds=max_cpu_seconds,
            default_timeout=default_timeout,
        )
        self.network = network

    @property
    def isolation_backend(self) -> Optional[str]:
        return self._native.kernel_isolation_backend()

    async def execute(self, command: str, timeout: Optional[float] = None) -> str:
        if self.isolation_backend is None:
            return _sandbox_operation("sandbox.process.format", {
                "style": "kernel_unavailable",
            })["text"]
        eff = timeout if timeout is not None else self.default_timeout
        try:
            (
                out,
                err,
                code,
                timed_out,
                _backend,
            ) = await self._native.execute_kernel_process(
                command,
                _process_timeout_ms(eff),
                self.max_cpu_seconds if self._apply_cpu_limit else None,
                self.max_memory_bytes if self._apply_memory_limit else None,
                self.network,
            )
            return _sandbox_operation("sandbox.process.format", {
                "style": "process", "stdout": out, "stderr": err,
                "exit_code": code, "timed_out": timed_out,
                "timeout_seconds": eff,
            })["text"]
        except asyncio.CancelledError:
            raise
        except Exception as err:
            return _sandbox_operation("sandbox.process.format", {
                "style": "process", "error_type": type(err).__name__,
                "error_message": str(err),
            })["text"]
