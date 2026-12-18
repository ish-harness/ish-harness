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
    args = [sample_expr(d, m, depth) for m in base.get("members", []) if m.get("positional") and m["required"]]
    return f"ish.{c['name']}({', '.join(args)})"


def facades_test(d: dict) -> str:
    rows = []
    for c in d["classes"].values():
        if c.get("internal") or not c.get("top_level", True):
            continue
        if c["kind"] == "stream" or not c.get("constructible", True):
            rows.append(f"    {c['name']!r}: None,\n")
        elif c["kind"] == "static":
            rows.append(f"    {c['name']!r}: None,\n")
        else:
            rows.append(f"    {c['name']!r}: lambda: {construct(d, c)},\n")
    return (HASH_BANNER + '"""Every public class of the SDK description is exported; every constructible one is a value that has not called Rust (rule 19)."""\n\n'
            "import inspect\n\nimport pytest\n\nimport ish\n\n"
            "CLASSES = {\n" + "".join(rows) + "}\n\n\n"
            '@pytest.mark.parametrize("name", list(CLASSES))\n'
            "def test_a_class_is_exported_and_constructs_without_rust(name):\n"
            "    cls = getattr(ish, name)\n"
            "    assert inspect.isclass(cls)\n"
            "    build = CLASSES[name]\n"
            "    if build is None:\n"
            "        return\n"
            "    value = build()\n"
            "    assert type(value) is cls\n"
            "    assert getattr(value, \"_cell\", None) is None, f\"{name} created its handle at construction\"\n")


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


def render(description: dict) -> dict[str, str]:
    cases, enums = enums_test(description)
    return {"../../tests/test_generated_facades.py": facades_test(description), "../../tests/test_generated_unions.py": unions_test(description),
            "../../tests/typing_cases.py": cases, "../../tests/test_generated_typing.py": enums}
