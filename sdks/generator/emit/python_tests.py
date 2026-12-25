"""The generated Python tests that read the class surface of the description: every public class constructs without calling Rust, every union
variant decodes to its own variant, and every enum value is a value of its enum type under pyright and mypy (strict).

The tests that do not depend on the class surface (the native library lookup, the envelope decoding) are the shared emitters' (`native_tests`,
`envelope_tests`); the SDK's behaviour tests are the hand-written `tests/test_sdk.py`.
"""

from __future__ import annotations

import json

from python_util import BANNER, constant_name, ident

HASH_BANNER = f"# {BANNER}\n"


def sample_expr(d: dict, member: dict, depth: int = 0) -> str:
    """A smallest Python expression for a required constructor argument of a class."""
    host = member.get("host")
    if host:
        return {"function": "lambda *arguments: None", "tools": "[]", "subagents": "[]"}[host["kind"]]
    handle = member.get("handle")
    if handle:
        inner = construct(d, d["classes"][handle["class"]], depth + 1)
        return f"[{inner}]" if handle["list"] else inner
    return type_expr(d, member["type"])


def type_expr(d: dict, ref: dict) -> str:
    k = ref["k"]
    if k == "string":
        return '"x"'
    if k == "integer":
        return "0"
    if k == "number":
        return "0.0"
    if k == "boolean":
        return "False"
    if k == "bytes":
        return 'b""'
    if k in ("list",):
        return "[]"
    if k in ("map", "json_object"):
        return "{}"
    if k == "json":
        return "None"
    t = d["types"][ref["name"]]
    if t["kind"] == "enum":
        return json.dumps(t["values"][0]["value"])
    return "{}"


def construct(d: dict, c: dict, depth: int = 0) -> str:
    if depth > 4:
        raise SystemExit(f"python tests: {c['name']}: construction nests too deep")
    base = d["classes"][c["extends"]] if c.get("extends") else c
    args = [sample_expr(d, m, depth) for m in base.get("members", []) if m.get("positional") and (m["required"] or c.get("extends") and m.get("host"))]
    return f"ish.{c['name']}({', '.join(args)})"


def facades_test(d: dict) -> str:
    """The class surface: every public class is exported; a value class constructs without Rust; a handle a caller constructs runs its creator in the
    constructor (seen through the operation trace of the kernel), runs no creator at its first call, closes twice and then fails with `handle_closed`."""
    values, handles, refusing = [], [], []
    for c in d["classes"].values():
        if c.get("internal") or not c.get("top_level", True):
            continue
        creator = c.get("creator") or {}
        if c["kind"] == "handle" and c.get("constructible", True) and creator.get("kind") == "operation" and creator.get("needs_input"):
            refusing.append(f"    {c['name']!r}: ({creator['op']!r}, lambda: {construct(d, c)}),\n")
            continue
        if c["kind"] == "stream" or c["kind"] == "static" or not c.get("constructible", True):
            values.append(f"    {c['name']!r}: None,\n")
        elif c["kind"] == "handle" and creator.get("kind") in ("operation", "entry"):
            trace = creator["op"] if creator["kind"] == "operation" else creator["completion_entry"]
            handles.append(f"    {c['name']!r}: ({trace!r}, lambda: {construct(d, c)}),\n")
        else:
            values.append(f"    {c['name']!r}: lambda: {construct(d, c)},\n")
    return (HASH_BANNER + '"""Every public class of the SDK description is exported; a value class constructs without Rust and a handle runs its creator in its constructor."""\n\n'
            "import inspect\n\nimport pytest\n\nimport ish\nfrom ish import _kernel\nfrom ish.errors import HandleClosedError, InvalidArgumentError, IshError\n\n"
            "VALUES = {\n" + "".join(values) + "}\n\nHANDLES = {\n" + "".join(handles) + "}\n\n"
            "NEEDS_INPUT = {\n" + "".join(refusing) + "}\n\n\n"
            "@pytest.mark.parametrize(\"name\", [*VALUES, *HANDLES, *NEEDS_INPUT])\n"
            "def test_a_class_is_exported(name):\n"
            "    assert inspect.isclass(getattr(ish, name))\n\n\n"
            "@pytest.mark.parametrize(\"name\", [name for name, build in VALUES.items() if build is not None])\n"
            "def test_a_value_class_constructs_without_rust(name):\n"
            "    value = VALUES[name]()\n"
            "    assert type(value) is getattr(ish, name)\n"
            "    assert getattr(value, \"_cell\", None) is None, f\"{name} made a handle\"\n\n\n"
            "@pytest.fixture\n"
            "def trace(monkeypatch):\n"
            "    seen: list[str] = []\n"
            "    for function in (\"native_call\", \"open_call\", \"open_retained\"):\n"
            "        real = getattr(_kernel, function)\n"
            "        monkeypatch.setattr(_kernel, function, lambda operation, *rest, _real=real, **named: (seen.append(operation), _real(operation, *rest, **named))[1])\n"
            "    return seen\n\n\n"
            "@pytest.mark.parametrize(\"name\", list(HANDLES))\n"
            "def test_a_handle_runs_its_creator_in_its_constructor(name, trace):\n"
            "    creator, build = HANDLES[name]\n"
            "    try:\n"
            "        value = build()\n"
            "    except IshError:\n"
            "        # The sample members are the smallest the signature accepts: a creator that needs more (a snapshot, a command, a handler) refuses them at\n"
            "        # construction, after it ran.\n"
            "        assert creator in trace, f\"{name} failed before it ran {creator}\"\n"
            "        return\n"
            "    try:\n"
            "        assert type(value) is getattr(ish, name)\n"
            "        assert creator in trace, f\"{name} did not run {creator} while it was constructed\"\n"
            "        assert value._cell is not None\n"
            "        trace.clear()\n"
            "        value._handle()\n"
            "        assert creator not in trace, f\"{name} ran {creator} at its first use\"\n"
            "    finally:\n"
            "        value.close()\n"
            "    value.close()\n"
            "    for _ in range(2):\n"
            "        with pytest.raises(HandleClosedError):\n"
            "            value._handle()\n\n\n"
            "@pytest.mark.parametrize(\"name\", list(NEEDS_INPUT))\n"
            "def test_a_handle_that_needs_input_refuses_construction_without_arguments(name):\n"
            "    creator, build = NEEDS_INPUT[name]\n"
            "    with pytest.raises(InvalidArgumentError) as refused:\n"
            "        build()\n"
            "    assert f\"{creator} requires\" in str(refused.value)\n")


def unions_test(d: dict) -> str:
    import facade_tests

    rows = "".join(f"    ({n!r}, {v!r}, {text!r}),\n" for n, v, text in facade_tests.union_cases(d))
    return (HASH_BANNER + '"""Every variant of every union decodes to its own variant, whatever order the variants are tried in."""\n\n'
            "import dataclasses\nimport json\n\nimport pytest\n\nfrom ish import types\nfrom ish._kernel import decode\n\n"
            "CASES = [\n" + rows + "]\n\n\n"
            '@pytest.mark.parametrize(("union", "variant", "text"), CASES)\n'
            "def test_a_variant_decodes_to_itself(union, variant, text):\n"
            "    value = decode(getattr(types, union), json.loads(text))\n"
            "    expected = getattr(types, variant)\n"
            "    if dataclasses.is_dataclass(expected):\n"
            "        assert type(value) is expected\n"
            "    else:\n"
            "        assert value == json.loads(text)\n")


def enums_test(d: dict) -> tuple[str, str]:
    """(typing_cases.py, test_generated_typing.py): an enum value is a value of its type for the type checkers, and at run time."""
    cases = ["from __future__ import annotations\n\nfrom ish import types\n\n"]
    rows = []
    for t in sorted(d["types"].values(), key=lambda t: t["name"]):
        if t["kind"] != "enum":
            continue
        values = [v["value"] for v in t["values"]]
        name = t["name"]
        top = name in d["namespaces"]["top"]
        seen: set[str] = set()
        for i, v in enumerate(t["values"]):
            value = f"types.{name}.{constant_name(v['name'], seen)}" if top else json.dumps(v["value"])
            cases.append(f"{ident(name.lower())}_{i}: types.{name} = {value}\n")
        rows.append(f"    ({name!r}, {values!r}),\n")
    cases_text = HASH_BANNER + "".join(cases)
    test = (HASH_BANNER + '"""Every enum value is a value of its enum type: the type checkers accept the cases and the type lists exactly the values."""\n\n'
            "import os\nimport subprocess\nimport sys\nimport typing\nfrom pathlib import Path\n\nimport pytest\n\nfrom ish import types\n\n"
            "CASES_FILE = Path(__file__).with_name(\"typing_cases.py\")\nENUMS = [\n" + "".join(rows) + "]\n\n\n"
            "def _check(tool, arguments, tmp_path):\n"
            "    try:\n        __import__(tool)\n    except ImportError:\n        pytest.fail(f\"{tool} is a test dependency of the Python SDK (the dev extra): install it\")\n"
            "    environment = dict(os.environ, MYPY_CACHE_DIR=str(tmp_path / \"mypy-cache\"))\n"
            "    done = subprocess.run([sys.executable, \"-m\", tool, *arguments, str(CASES_FILE)], capture_output=True, text=True, env=environment, cwd=tmp_path)\n"
            "    assert done.returncode == 0, f\"{tool} rejects the generated typing cases:\\n{done.stdout}{done.stderr}\"\n\n\n"
            "def test_pyright_accepts_every_enum_value(tmp_path):\n    _check(\"pyright\", [\"--pythonpath\", sys.executable], tmp_path)\n\n\n"
            "def test_mypy_accepts_every_enum_value(tmp_path):\n    _check(\"mypy\", [\"--strict\", \"--follow-imports=silent\", \"--python-executable\", sys.executable], tmp_path)\n\n\n"
            "@pytest.mark.parametrize((\"name\", \"values\"), ENUMS, ids=[row[0] for row in ENUMS])\n"
            "def test_an_enum_lists_its_values(name, values):\n"
            "    enum = getattr(types, name)\n"
            "    listed = typing.get_args(enum) or tuple(getattr(enum, attr) for attr in vars(enum) if attr.isupper())\n"
            "    assert len(listed) == len(values) and set(listed) == set(values)\n")
    return cases_text, test


def sample_json(d: dict, ref: dict, depth: int = 0) -> object:
    """A smallest JSON value of a type: the required members of a struct, the first value of an enum."""
    k = ref["k"]
    if k in ("string", "integer", "number", "boolean", "bytes", "list", "map", "json_object", "json"):
        return {"string": "x", "integer": 0, "number": 0.0, "boolean": False, "bytes": "", "list": [], "map": {}, "json_object": {}, "json": None}[k]
    t = d["types"][ref["name"]]
    if t["kind"] == "enum":
        return t["values"][0]["value"]
    if t["kind"] != "struct" or depth > 3:
        return {}
    return {f["key"]: sample_json(d, f["type"], depth + 1) for f in t["fields"] if f["required"]}


def errors_test(d: dict) -> str:
    """The typed error details: a member that is a list of a struct (`ApprovalRequired.details.history`) decodes to a list and encodes back unchanged."""
    rows = []
    for name, error in d["errors"]["classes"].items():
        for member, spec in (error["details"] or {}).items():
            if spec.get("x-ish-list") and spec.get("x-ish-type"):
                sample = sample_json(d, {"k": "type", "name": spec["x-ish-type"]})
                rows.append(f"    ({name!r}, {member!r}, {[sample]!r}),\n")
    return (HASH_BANNER + '"""A detail member that is a list of a struct is a list of it: decoded from Rust\'s details, encoded back unchanged."""\n\n'
            "import pytest\n\nfrom ish import errors\n\n"
            "CASES = [\n" + "".join(rows) + "]\n\n\n"
            '@pytest.mark.parametrize(("error", "member", "sample"), CASES)\n'
            "def test_a_list_detail_decodes_to_a_list_and_encodes_back(error, member, sample):\n"
            "    from ish._kernel import decode, encode, parse\n\n"
            "    error_class = getattr(errors, f\"{error}Error\")\n"
            "    details = decode(getattr(errors, f\"{error}Details\"), {member: sample})\n"
            "    value = getattr(details, member)\n"
            "    assert isinstance(value, list) and parse(encode(value)) == sample\n"
            "    assert error_class(\"x\", details)._raw_details == {member: sample}\n")


def render(description: dict) -> dict[str, str]:
    cases, enums = enums_test(description)
    return {"../../tests/test_generated_facades.py": facades_test(description), "../../tests/test_generated_unions.py": unions_test(description),
            "../../tests/test_generated_errors.py": errors_test(description),
            "../../tests/typing_cases.py": cases, "../../tests/test_generated_typing.py": enums}
