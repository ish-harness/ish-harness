#!/usr/bin/env python3
"""Fail CI when a non-Rust SDK owns portable decisions or state.

The declaration/call-path half reuses the source-ownership checker, which
parses Python with ``ast`` and TypeScript with the TypeScript compiler API and
verifies the recorded Go/C#/Java source bodies. This pass adds a strict
allowlist, a branch budget, and local-logic tripwires. The tripwires are
deliberately conservative: they are a regression barrier, not a theorem prover
for arbitrary dynamic callback behavior.
"""

from __future__ import annotations

import ast
import argparse
import hashlib
import importlib.util
import json
import re
import sys
from collections import Counter
from functools import lru_cache
from pathlib import Path
import textwrap

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent

try:
    from tree_sitter_language_pack import get_parser
except ImportError as exc:  # pragma: no cover - environment bootstrap path
    if __name__ == "__main__":
        import subprocess
        project = ROOT / "sdks/python"
        raise SystemExit(subprocess.call([
            "uv", "run", "--directory", str(project), "--extra", "dev",
            "python", str(Path(__file__).resolve()), *sys.argv[1:],
        ]))
    raise RuntimeError("tree-sitter-language-pack is required; run with sdks/python extra 'dev'") from exc

INVENTORY = HERE / "public-api-surface.json"
OWNERSHIP = HERE / "source-ownership-map.json"
ALLOWLIST = HERE / "wrapper_allowlist.json"
# Go, C# and Java are generated (sdks/generator): every file is generated except the budgeted kernel, so wrapper-only
# holds by construction and is asserted through generated_sdks.verify() in main(). The hand-written SDKs stay here.
SDK_NAMES = {"python", "typescript", "go", "csharp", "java"}
# The declaration/call-path pass predates generated-SDK source provenance and
# is complemented by generated_sdks.verify().  The source-level policy,
# branching, mutable-state, forbidden-primitive, and constructed-error passes
# below cover all five SDKs, including generated Go/C#/Java output.
DECLARATION_SDK_NAMES = {"python", "typescript"}
CALLABLE_KINDS = {
    # function-export rows are aliases in the root Python package and are
    # public callable entry points too.  They must resolve to their actual
    # target, rather than disappearing because their defining declaration is
    # also inventoried under the source module.
    "python": {"function", "method", "function-export", "property"},
    "typescript": {"FunctionDeclaration", "MethodDeclaration", "MethodSignature", "GetAccessor", "SetAccessor"},
    "go": {"function", "method"},
    "csharp": {"method", "property"},
    "java": {"method"},
}
IGNORED_PARTS = {"tests", "test", "node_modules", "target", "bin", "obj", "dist", ".venv", "build"}
# The kernel and the generated native layer (library lookup and FFI prototypes, from sdks/generator/targets/
# native_library.py) are governed in every SDK by sdks/generator/check_generated.py (one kernel cap, no operation
# names) and check_glue.py, exactly like the Go, C# and Java kernels, so the local-logic scan skips them in every SDK.
KERNEL_SOURCES = {
    "sdks/python/src/ish/_kernel.py", "sdks/python/src/ish/_native.py",
    "sdks/typescript/src/kernel.ts", "sdks/typescript/src/generated/library.ts", "sdks/typescript/src/generated/ffi.ts",
}

SOURCE_SUFFIXES = {
    "python": {".py"},
    "typescript": {".ts", ".tsx"},
    "go": {".go"},
    "csharp": {".cs"},
    "java": {".java"},
}

FINDING_GROUPS = {
    "agent-runner",
    "tools-mcp-protocols",
    "workflows-persistence-storage",
    "streams-http-events",
    "context-skills-models-misc",
}

# Branching beyond these nodes is difficult to distinguish from a local policy
# implementation. DTOs, constructors, resource disposal, and exact allowlisted
# host adapters are exempt; everything else gets this same small budget.
BRANCH_PATTERNS = re.compile(
    r"\b(?:if|else\s+if|for|foreach|while|switch|case|catch)\b|\?|&&|\|\|"
)
FORBIDDEN_PATTERNS = (
    ("timer/sleep", re.compile(r"\b(?:time\.sleep|asyncio\.sleep|Thread\.sleep|Task\.Delay|setTimeout|setInterval|time\.Sleep|time\.After|time\.NewTimer|new\s+Timer|Timer\s*\()")),
    ("regex implementation", re.compile(r"\b(?:re\.(?:compile|search|match|findall)|regexp\.(?:Compile|MustCompile|Match)|Pattern\.compile|Regex\.(?:IsMatch|Match|Replace))\s*\(")),
    ("path-security/traversal implementation", re.compile(r"\b(?:canonicalize|realpath|resolve_path|is_path_within|ensure_within_root|startsWithPathTraversal|path_traversal|commonpath|commonPath|os\.walk|rglob)\b|(?:Path|path|candidate)\.resolve\s*\(|\.\.\s*(?:/|\\)")),
    ("SDK retry/backoff loop", re.compile(r"\b(?:for|while)\s*(?:\([^)]*(?:retry|retries|attempt|backoff)[^)]*\)|[^\n{]*(?:retry|retries|attempt|backoff)[^\n{]*)")),
    ("generator-throw checker evasion", re.compile(r"\(_\s*for\s+_\s+in\s+\(\)\s*\)\s*\.\s*throw\s*\(")),
    ("try-wrapper checker evasion", re.compile(r"\b(?:_tc|_w)\s*\(")),
    ("side-effect comprehension checker evasion", re.compile(r"\[\s*(?:setattr\s*\(|[A-Za-z_]\w*\.(?:append|extend|update|pop|remove)\s*\()[^\]]*\bfor\b")),
    ("boolean side-effect assignment checker evasion", re.compile(r"\b(?:and|or)\s+setattr\s*\(")),
    ("nested setattr side-effect checker evasion", re.compile(r"\b[A-Za-z_]\w*\s*\([^\n)]*\bsetattr\s*\(")),
    ("lambda-assigned side-effect helper checker evasion", re.compile(r"(?m)^\s*[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*\s*=\s*lambda[^\n]*(?:setattr\s*\(|\.append\s*\(|\.update\s*\()")),
)


def assigned_lambda_bindings(source: str) -> list[str]:
    """Return actual assignment statements whose value is a lambda.

    A line-oriented pattern incorrectly treats callback keyword arguments such
    as ``func=lambda: ...`` and dataclass factories such as
    ``field(default_factory=lambda: ...)`` as mutable helper assignments. AST
    inspection keeps the ban focused on lambda aliases that hide a named
    implementation body.
    """
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return []
    found: list[str] = []
    for node in ast.walk(tree):
        value = None
        targets: list[ast.expr] = []
        if isinstance(node, ast.Assign):
            value, targets = node.value, node.targets
        elif isinstance(node, ast.AnnAssign):
            value, targets = node.value, [node.target]
        elif isinstance(node, ast.NamedExpr):
            value, targets = node.value, [node.target]
        if isinstance(value, ast.Lambda):
            names = [target.id for target in targets if isinstance(target, ast.Name)]
            if names:
                found.extend(f"{name} (line {node.lineno})" for name in names)
    return found


def python_private_callable_branches(source: str) -> list[tuple[str, int, int]]:
    """Return every non-public Python function and its own branch count.

    Public API inventories do not include private helpers or nested callback
    adapters. Inspect those definitions independently so local policy cannot
    be hidden behind an underscore-prefixed helper or a nested closure.
    """
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return []
    rows: list[tuple[str, int, int]] = []

    def visit(
        node: ast.AST,
        owner: tuple[str, ...] = (),
        inside_function: bool = False,
    ) -> None:
        for child in ast.iter_child_nodes(node):
            if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                qualified = ".".join((*owner, child.name))
                branch_tree = ast.Module(body=child.body, type_ignores=[])
                count = python_ast_branch_count(branch_tree)
                if inside_function or child.name.startswith("_") or child.name in {"__init__", "__new__"}:
                    rows.append((qualified, child.lineno, count))
                visit(child, (*owner, child.name), True)
            elif isinstance(child, ast.ClassDef):
                visit(child, (*owner, child.name), inside_function)
            else:
                visit(child, owner, inside_function)

    visit(tree)
    return rows


def tree_sitter_private_callable_branches(sdk: str, source: Path) -> list[tuple[str, int, int]]:
    """Inspect non-public named functions and every constructor in host SDK files."""
    tree = parsed_source(sdk, str(source))
    if tree is None or tree.root_node.has_error:
        return []
    rows: list[tuple[str, int, int]] = []
    callable_types = {
        "typescript": {"function_declaration", "method_definition", "arrow_function", "function_expression"},
        "go": {"function_declaration", "method_declaration", "func_literal"},
        "csharp": {"method_declaration", "constructor_declaration", "lambda_expression"},
        "java": {"method_declaration", "constructor_declaration", "lambda_expression"},
    }[sdk]
    for node in walk_tree(tree.root_node):
        if node.type not in callable_types:
            continue
        name_node = node.child_by_field_name("name")
        if name_node is None and sdk == "typescript":
            parent = node.parent
            if parent is not None and parent.type in {"variable_declarator", "pair"}:
                name_node = parent.child_by_field_name("name") or parent.child_by_field_name("key")
        body_node = node.child_by_field_name("body")
        if body_node is None:
            continue
        name = (
            name_node.text.decode("utf-8", "replace")
            if name_node is not None
            else f"anonymous_function_at_{node.start_point.row + 1}"
        )
        is_constructor = node.type == "constructor_declaration" or name == "constructor"
        modifiers = " ".join(
            child.text.decode("utf-8", "replace")
            for child in node.named_children
            if child.type in {"accessibility_modifier", "modifiers", "modifier"}
        )
        if sdk == "go":
            private = not name[:1].isupper()
        elif sdk == "typescript":
            private = (
                is_constructor
                or node.type in {"arrow_function", "function_expression"}
                or "private" in modifiers
                or "protected" in modifiers
                or name.startswith("_")
            )
            if node.type == "function_declaration":
                private = not any(child.type == "export_statement" for child in node.parent.named_children)
        elif sdk == "csharp":
            private = is_constructor or not any(value in modifiers for value in ("public", "protected internal"))
        elif sdk == "go" and node.type == "func_literal":
            private = True
        elif node.type == "lambda_expression":
            private = True
        else:
            private = is_constructor or "private" in modifiers or "protected" in modifiers or "public" not in modifiers
        if not private:
            continue
        body = body_node.text.decode("utf-8", "replace")
        try:
            branches = tree_sitter_branch_count(sdk, body)
        except ValueError:
            continue
        rows.append((name, node.start_point.row + 1, branches))
    return rows


def load_source_checker():
    path = HERE / "check_source_ownership.py"
    spec = importlib.util.spec_from_file_location("_ish_source_ownership", path)
    if spec is None or spec.loader is None:
        raise RuntimeError("cannot load check_source_ownership.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    # The ownership parser is deliberately shared, but some of its helpers
    # reparse whole files for every public declaration.  Cache those parses so
    # the gate stays cheap enough to run in CI.
    module.source_files = lru_cache(maxsize=None)(module.source_files)
    module.python_callable_body = lru_cache(maxsize=4096)(module.python_callable_body)
    module.typescript_callable_bodies = lru_cache(maxsize=None)(module.typescript_callable_bodies)
    module.go_callable_bodies = lru_cache(maxsize=None)(module.go_callable_bodies)
    module.method_declarations = lru_cache(maxsize=None)(module.method_declarations)
    return module


def allowed_contracts(document: dict) -> dict[str, dict]:
    categories = document.get("categories", {})
    if set(categories) != {"ffi_lifecycle", "async_callback", "http_server", "storage_connector"}:
        raise ValueError("wrapper_allowlist.json must use only the four approved adapter categories")
    result = {}
    for row in document.get("contracts", []):
        contract = row.get("id")
        category = row.get("category")
        reason = row.get("reason", "").strip()
        if not contract or category not in categories or not reason:
            raise ValueError(f"invalid host-adapter allowlist entry: {row!r}")
        if contract in result:
            raise ValueError(f"duplicate allowlist contract: {contract}")
        if not isinstance(row.get("members"), list):
            raise ValueError(f"allowlist contract {contract} must enumerate exact members")
        result[contract] = row
    for row in document.get("symbols", []):
        budget = row.get("branch_budget", 3)
        if not isinstance(budget, int) or isinstance(budget, bool) or not 0 <= budget <= 6:
            raise ValueError(
                f"wrapper allowlist branch_budget must be an integer <= 6: {row.get('sdk')}:{row.get('public_path')}"
            )
    return result


def is_disposal(item: dict) -> bool:
    name = item.get("name", "")
    return name in {"close", "dispose", "Dispose", "Close", "aclose", "__exit__", "__aexit__"}


def is_python_protocol_stub(body: tuple[str, str] | None) -> bool:
    """Recognize an abstract Python Protocol signature, not arbitrary empty code."""
    if body is None:
        return False
    source = body[1].strip()
    return bool(re.match(r"(?:async\s+)?def\s+\w+\s*\(", source) and source.endswith(": ..."))


@lru_cache(maxsize=None)
def parsed_source(sdk: str, path: str):
    """Parse an SDK source file once; inventories can reference it many times."""
    source = Path(path)
    if sdk == "python":
        try:
            return ast.parse(source.read_text(errors="ignore"))
        except SyntaxError:
            return None
    return get_parser(sdk).parse(source.read_bytes())


def _facade_factories() -> dict[str, set[str]]:
    """The alternate constructors every generated facade (sdks/c/abi/facades.json) has: wrapping a handle the host
    already holds and borrowing the owner facade's handle (`uses_handle`)."""
    spec = json.loads((ROOT / "sdks" / "c" / "abi" / "facades.json").read_text())
    kinds = spec["handle_kinds"]
    owners = {f["handle_kind"]: name for name, f in spec["facades"].items() if f.get("handle_kind")}
    out = {}
    for name, facade in spec["facades"].items():
        names = {"from_handle", "fromHandle"} if facade.get("handle_kind") or facade.get("uses_handle") else set()
        uses = facade.get("uses_handle")
        if uses and uses["kind"] in owners and uses["kind"] in kinds:
            owner = owners[uses["kind"]]
            names |= {"with_" + re.sub(r"(?<!^)(?=[A-Z])", "_", owner).lower(), "with" + owner}
        out[name] = names
    return out


_FACADE_FACTORIES = _facade_factories()


def is_constructor(item: dict) -> bool:
    name = item.get("name", "")
    kind = item.get("kind", "").lower()
    facade = (item.get("type") or "").split(".")[-1]
    return kind == "constructor" or name in {"__init__", "__new__"} or name == "create_strict" or (
        item.get("sdk") == "go" and kind == "function" and name.startswith("New")
    ) or name in _FACADE_FACTORIES.get(facade, set())


def is_dto(item: dict, dto_member_ids: set[str]) -> bool:
    generated = item.get("name") in {
        "Equals", "GetHashCode", "ToString", "Deconstruct", "op_Equality",
        "op_Inequality", "<Clone>$",
    }
    explicit = item.get("sdk", ""), item.get("type", "")
    # Do not treat a broad mapping label as proof that every method on a type
    # is DTO code. Runtime owners such as DurableWorkflow and EventBus have
    # historically inherited those labels. DTO exemptions must be explicit
    # type-level decisions in wrapper_allowlist.json.
    return generated or item.get("id") in dto_member_ids


_GENERATED_VALUE_CACHE: dict[tuple[str, str, str, str], bool] = {}


def is_generated_value_member(item: dict, checker) -> bool:
    """Recognize only compiler-generated record/enum value accessors.

    Reflection inventories include members the source language synthesizes
    without a method body. Resolve them from their defining declaration rather
    than granting an exemption to every method on a type.
    """
    sdk, kind, name = item.get("sdk"), item.get("kind"), item.get("name", "")
    if sdk not in {"csharp", "java"}:
        return False
    if sdk == "csharp" and kind != "property":
        return False
    if sdk == "java" and name in {"equals", "hashCode", "toString", "values", "valueOf"}:
        pass
    key = (sdk, kind, item.get("type", ""), name)
    if key in _GENERATED_VALUE_CACHE:
        return _GENERATED_VALUE_CACHE[key]
    sources = checker.sdk_sources(item, {sdk: checker.source_files(ROOT / "sdks" / sdk)})
    expected_type = item.get("type", "").split(".")[-1]
    for source in sources:
        tree = parsed_source(sdk, str(source))
        if tree is None:
            continue
        if tree.root_node.has_error:
            continue
        for node in walk_tree(tree.root_node):
            type_name_node = node.child_by_field_name("name")
            if not type_name_node or type_name_node.text.decode("utf-8", "replace") != expected_type:
                continue
            if sdk == "csharp" and kind == "property" and node.type in {"record_declaration", "record_struct_declaration"}:
                parameters = next((child for child in node.named_children if child.type == "parameter_list"), None)
                if parameters and any(
                    child.type == "parameter" and child.child_by_field_name("name") is not None
                    and child.child_by_field_name("name").text.decode("utf-8", "replace") == name
                    for child in walk_tree(parameters)
                ):
                    _GENERATED_VALUE_CACHE[key] = True
                    return True
            if sdk == "java" and node.type == "record_declaration":
                if name in {"equals", "hashCode", "toString"}:
                    _GENERATED_VALUE_CACHE[key] = True
                    return True
                parameters = next((child for child in node.named_children if child.type == "formal_parameters"), None)
                if parameters and any(
                    child.type == "formal_parameter" and child.child_by_field_name("name") is not None
                    and child.child_by_field_name("name").text.decode("utf-8", "replace") == name
                    for child in walk_tree(parameters)
                ):
                    _GENERATED_VALUE_CACHE[key] = True
                    return True
            if sdk == "java" and node.type == "enum_declaration" and name in {"values", "valueOf"}:
                _GENERATED_VALUE_CACHE[key] = True
                return True
    _GENERATED_VALUE_CACHE[key] = False
    return False


_PYTHON_VALUE_CACHE: dict[tuple[str, str], bool] = {}


def is_python_value_member(item: dict, checker) -> bool:
    """Treat exact serialization/accessor methods on plain value DTOs as DTOs."""
    if item.get("sdk") != "python":
        return False
    name = item.get("name", "")
    if name not in {"dict", "get", "model_copy", "model_dump", "model_dump_json"}:
        return False
    owner = item.get("type", "").split(".")[-1]
    key = (owner, name)
    if key in _PYTHON_VALUE_CACHE:
        return _PYTHON_VALUE_CACHE[key]
    sources = checker.sdk_sources(item, {"python": checker.source_files(ROOT / "sdks/python")})
    for source in sources:
        tree = parsed_source("python", str(source))
        if tree is None:
            continue
        cls = next((node for node in ast.walk(tree)
                    if isinstance(node, ast.ClassDef) and node.name == owner), None)
        if cls is None:
            continue
        bases = {base.id for base in cls.bases if isinstance(base, ast.Name)}
        is_value_object = any(isinstance(decorator, ast.Name) and decorator.id == "dataclass"
                              or isinstance(decorator, ast.Call) and isinstance(decorator.func, ast.Name)
                              and decorator.func.id == "dataclass" for decorator in cls.decorator_list)
        is_value_object = is_value_object or bool(bases & {"_BaseTypeMixin", "BaseModel"})
        if is_value_object:
            _PYTHON_VALUE_CACHE[key] = True
            return True
    _PYTHON_VALUE_CACHE[key] = False
    return False


_DTO_TYPES: set[tuple[str, str]] = set()


_DECLARATION_BODY_CACHE: dict[tuple[str, str], tuple[str, str] | None] = {}


def declaration_body(sdk: str, item: dict, checker) -> tuple[str, str] | None:
    key = (sdk, item.get("id", ""))
    if key not in _DECLARATION_BODY_CACHE:
        _DECLARATION_BODY_CACHE[key] = _resolve_declaration_body(sdk, item, checker)
    return _DECLARATION_BODY_CACHE[key]


def _resolve_declaration_body(sdk: str, item: dict, checker) -> tuple[str, str] | None:
    """Return source path and exact body for an SDK declaration."""
    name = item.get("name", "")
    sources = checker.sdk_sources(item, {sdk: checker.source_files(ROOT / "sdks" / sdk)})
    if sdk == "python" and item.get("kind") == "function-export":
        target = item.get("target", "")
        target_module = target.rsplit(".", 1)[0] if "." in target else "ish"
        target_file = ROOT / "sdks/python/src" / Path(*target_module.split("."))
        candidates = [target_file.with_suffix(".py"), target_file / "__init__.py"]
        sources = [path for path in candidates if path.is_file()]
    # Go methods can be declared in any file in the same package, while the
    # source inventory associates a type with the file containing its type
    # declaration. Include every package source so methods in sibling files
    # cannot silently become unchecked.
    if sdk == "go":
        expected_owner = (item.get("type") or "").split(".")[-1]
        indexed = checker.go_ts_callable_index("go").get(name, [])
        preferred = [row for row in indexed if row[1] == expected_owner]
        candidates = preferred or indexed
        for body, owner, path in candidates:
            if owner and expected_owner and owner != expected_owner:
                continue
            return path, body
        return None
    # Use the inventory's source association first. Only fall back to a full
    # package scan if that association is missing; Go already adds sibling
    # package files above because its method declarations are commonly split.
    if not sources:
        sources = checker.source_files(ROOT / "sdks" / sdk)
    for source in sources:
        relative = source.relative_to(ROOT).as_posix()
        if sdk == "python":
            owner = item.get("type")
            if item.get("kind") == "function-export":
                # Export aliases keep their public name even when their target
                # is an anonymous lambda in the defining module.
                target_name = item.get("target", "").rsplit(".", 1)[-1]
                qualified = item.get("name", "") if target_name == "<lambda>" else target_name
            else:
                qualified = f"{owner}.{name}" if owner and owner not in {"function", "module"} else name
            source_text = source.read_text(errors="ignore")
            body = checker.python_callable_body(source_text, qualified)
            if body is None:
                body = python_assigned_lambda_body(source_text, name, owner)
            if body is None:
                body = python_property_lambda_body(source_text, name, owner)
            if body is None and name == "<lambda>":
                body = python_module_lambda_body(source_text, item)
            if body is None and owner:
                body = python_inherited_callable_body(source_text, owner, name)
            if body is None and owner:
                body = python_cross_file_inherited_callable_body(owner, name, checker, item)
            if body:
                return relative, body
        elif sdk == "typescript":
            for header, body, owner in checker.typescript_callable_bodies(str(source)).get(name, []):
                expected_owner = item.get("type")
                if expected_owner and owner and owner.split(".")[-1] != expected_owner.split(".")[-1]:
                    continue
                return relative, body
        elif sdk == "go":
            for candidate, body, owner in checker.go_callable_bodies(source):
                expected_owner = item.get("type")
                if candidate == name and (not expected_owner or not owner or owner.split(".")[-1] == expected_owner.split(".")[-1]):
                    return relative, body
        else:
            if sdk == "csharp" and item.get("kind") == "property":
                body = csharp_property_body(source, name, item.get("type"))
                if body is not None:
                    return relative, body
            for row in checker.method_declarations(source, name):
                expected_owner = item.get("type")
                if expected_owner and row.get("owner") and row["owner"].split(".")[-1] != expected_owner.split(".")[-1]:
                    continue
                expected_parameters = [
                    parameter.get("name") for parameter in item.get("parameters", [])
                    if parameter.get("name") not in {"self", "cls"}
                ]
                actual_parameters = [parameter.get("name") for parameter in row.get("parameters", [])]
                if expected_parameters and actual_parameters != expected_parameters:
                    continue
                return relative, row["body"]
    return None


FFI_MARKERS = {
    "python": re.compile(r"(?:_ish_core\.|\b_kernel\.lib\(\)\.ish_ffi_\w+\s*\(|ish_invoke_json_py|\b(?:abi_invoke|_agui_operation|_invoke|_invoke_core|_context_operation|_sandbox_operation|_rust_operation)\s*\(|\.(?:invoke|run|stream)\s*\(|\._(?:native|logger|metrics|otel|core|rust)[A-Za-z0-9_]*\.[A-Za-z_]\w*\s*\(|\._(?:native_otel|rust_otel)\s*\()"),
    "typescript": re.compile(r"(?:invokeRustOperation|\bcallHostOperation\s*\(|\.callWithHandlers(?:\s*<[^>]+>)?\s*\(|\.(?:invoke|call)(?:\s*<[^>]+>)?\s*\(|\.runAgent\w*\s*\(|loadNativeAgentAddon\(\)\.[A-Za-z_$][\w$]*\s*\()"),
    "go": re.compile(r"(?:\.Invoke\s*\(|\.InvokeRaw\s*\(|ish_ffi_call|\binvoke\s*\(|\.RunAgent\s*\(|\.bridge\.\w+\s*\(|\.Run\s*\()"),
    "csharp": re.compile(r"(?:\.Call\s*\(|\.Invoke\s*\(|ish_ffi_call|NativeMethods\.|\.Run\s*\(|\.StreamAsync\s*\(|\.RunAgent\s*\(|\.RunTransactionalSideEffectAsync\s*\(|\._protocol\.ServerDispatch\w*\s*\()"),
    "java": re.compile(r"(?:\.invoke\s*\(|\binvoke\s*\(|\.call\s*\(|ish_ffi_call|downcall\s*\(|invokeExact\s*\(|\.(?:runAgent|streamAgent)\w*\s*\(|\.cancel\s*\(|\.onLifecycle\s*\(|\.snapshot\s*\()"),
}


def reaches_native(sdk: str, item: dict, checker, body: str) -> bool:
    if FFI_MARKERS[sdk].search(body):
        return True
    if sdk == "python" and is_native_c_abi_export(item):
        return True
    # A deliberately thin Python facade can specialize a Rust-backed base
    # method via ``super()`` (for example, ProgressiveContext fixes the
    # Blackboard-only option while Context.get_tools obtains descriptors
    # from context.agent_tools). Follow that concrete inherited implementation
    # rather than treating the override as a local helper or a Rust path by
    # name alone.
    if sdk == "python" and re.search(r"\bsuper\s*\(\s*\)\s*\.\w+\s*\(", body):
        owner = (item.get("type") or "").split(".")[-1]
        for source in checker.source_files(ROOT / "sdks/python"):
            try:
                tree = ast.parse(source.read_text(errors="ignore"))
            except SyntaxError:
                continue
            child = next((node for node in ast.walk(tree)
                          if isinstance(node, ast.ClassDef) and node.name == owner), None)
            if child is None:
                continue
            method_name = item.get("name", "")
            base_names = [base.id for base in child.bases if isinstance(base, ast.Name)]
            class_index = python_class_index()
            for base_name in base_names:
                for base in class_index.get(base_name, []):
                    for member in base.body:
                        if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)) and member.name == method_name:
                            inherited = ast.unparse(member)
                            if FFI_MARKERS["python"].search(inherited):
                                return True
                            refs = set(re.findall(r"\b([A-Za-z_]\w*)\s*\(", inherited))
                            for helper in refs:
                                candidate = checker.python_callable_body(
                                    source.read_text(errors="ignore"), f"{base_name}.{helper}"
                                )
                                if candidate and FFI_MARKERS["python"].search(candidate):
                                    return True
    # Follow one same-file helper edge. Only count a helper if its body itself
    # reaches a native bridge; arbitrary local processing is not a bridge.
    name_pattern = re.compile(r"\b([A-Za-z_$][\w$]*)\s*\(")
    referenced = set(name_pattern.findall(body))
    if sdk == "python":
        resolved = declaration_body(sdk, item, checker)
        sources = [ROOT / resolved[0]] if resolved else checker.sdk_sources(
            item, {sdk: checker.source_files(ROOT / "sdks" / sdk)}
        )
    else:
        sources = checker.sdk_sources(item, {sdk: checker.source_files(ROOT / "sdks" / sdk)})
    for source in sources:
        if sdk == "python":
            text = source.read_text(errors="ignore")
            owner = item.get("type")
            for helper in referenced:
                candidate = checker.python_callable_body(
                    text, f"{owner}.{helper}" if owner and owner not in {"function", "module"} else helper
                )
                if candidate is None:
                    candidate = python_property_lambda_body(text, helper, owner)
                if candidate and FFI_MARKERS[sdk].search(candidate):
                    return True
        elif sdk == "typescript":
            owner = (item.get("type") or "").split(".")[-1]
            source_text = source.read_text(errors="ignore")
            field_types = {
                field_name: field_type
                for field_name, field_type in re.findall(
                    r"(?:private|protected|public)\s+(?:readonly\s+)?([A-Za-z_$][\w$]*)\s*:\s*([A-Za-z_$][\w$]*)",
                    source_text,
                )
            }
            for helper in referenced:
                if any(
                    FFI_MARKERS[sdk].search(candidate_body)
                    for _, candidate_body, candidate_owner in checker.typescript_callable_bodies(str(source)).get(helper, [])
                    if candidate_owner == owner
                    or any(
                        field_type == candidate_owner
                        and re.search(rf"\bthis\.{re.escape(field_name)}\.{re.escape(helper)}\s*\(", body)
                        for field_name, field_type in field_types.items()
                    )
                ):
                    return True
        elif sdk == "go":
            index = checker.go_ts_callable_index("go")
            if any(FFI_MARKERS[sdk].search(candidate_body)
                   for helper in referenced
                   for candidate_body, _, _ in index.get(helper, [])):
                return True
        else:
            for helper in referenced:
                if any(FFI_MARKERS[sdk].search(candidate["body"]) for candidate in checker.method_declarations(source, helper)):
                    return True
    return False


@lru_cache(maxsize=None)
def _abi_operations() -> frozenset[str]:
    return frozenset(json.loads((ROOT / "sdks/c/abi/operations.json").read_text())["operations"])


def generated_method_reaches_c_abi(checker, symbol: str) -> bool:
    """A generated `_ish_core` definition reaches the C ABI, directly or via one generated helper it invokes.

    It must name a manifest operation through `Op.<Pascal>` (and no unknown
    constant), or run a completion entry point that ish.h declares and Rust
    exports through `_kernel.run`/`arun`/`retain`.
    """
    operations = _abi_operations()

    def reaches(reach: dict, entries: set[str]) -> bool:
        if reach["unknown_ops"]:
            return False
        if reach["operations"] and reach["operations"] <= operations:
            return True
        return bool(reach["completion"] and entries and all(checker.rust_entry_point_exported(entry) for entry in entries))

    reach = checker.generated_python_c_abi_reach(symbol)
    if reaches(reach, reach["entry_points"]):
        return True
    for helper in sorted(reach["calls"]):
        if checker.generated_python_def(helper) is None:
            continue
        hop = checker.generated_python_c_abi_reach(helper)
        if reaches(hop, reach["entry_points"] | hop["entry_points"]):
            return True
    return False


def has_direct_c_abi_binding(item: dict, checker) -> bool:
    """Verify a Python ``Native*`` export is implemented by its generated C ABI binding.

    These classes are defined only in the GENERATED ``_ish_core.py`` (Python has
    no native extension: it reaches Rust through the C ABI). Require the package
    initializer to re-export ``_ish_core.<Native*>``, the module to carry its
    generator banner (so hand-written code cannot satisfy this), and the exact
    method to be defined on that generated class and reach the C ABI: it names a
    manifest operation through ``Op.<Pascal>`` or runs a Rust-exported
    completion entry point through ``_kernel``, directly or through one
    generated helper it invokes. A method that only returns state its generated
    constructor stored from that constructor's operation response (Rust-computed
    state, e.g. a sandbox's resolved root) counts through the constructor.
    A generated ``@property`` is checked like a method: it counts only when its
    body reaches the C ABI (e.g. a masker property reading security.masker.info).
    """
    if item.get("sdk") != "python" or not str(item.get("type", "")).startswith("Native"):
        return False
    exported = item.get("type")
    init_source = ROOT / "sdks/python/src/ish/__init__.py"
    init_text = init_source.read_text(errors="ignore")
    if not re.search(rf"\b{re.escape(exported)}\b[\s\S]{{0,180}}_ish_core\.{re.escape(exported)}\b", init_text):
        # Tuple destructuring is common, so also accept the exact assignment
        # anywhere in the package initializer.
        if not re.search(rf"_ish_core\.{re.escape(exported)}\b", init_text):
            return False
    core = checker.generated_python_core()
    if not core["banner"]:
        return False
    methods = core["classes"].get(exported)
    if methods is None:
        return False
    method = item.get("name", "")
    names = ("__init__",) if method in {"__init__", "new"} else (method,)
    node = next((methods[name] for name in names if name in methods), None)
    if node is None:
        return False
    symbol = f"{exported}.{node.name}"
    if generated_method_reaches_c_abi(checker, symbol):
        return True
    state = checker.generated_state_getter(symbol)
    return bool(state and generated_method_reaches_c_abi(checker, state[1]))


def is_abstract_host_callback(item: dict, allow_row: dict | None, contracts: dict) -> bool:
    """Allow a body-less declaration only when it is an explicit host callback interface."""
    mapping = item.get("mapping") or {}
    # Abstract interface signatures have no executable SDK behavior. Verify
    # the declaration structurally; do not rely on the often-broad mapping
    # category to identify a host callback contract.
    candidates = [ROOT / allow_row["path"]] if allow_row else []
    candidates.extend(ROOT / path for path in (mapping.get("sdk_sources") or []))
    candidates.extend(checker_sources_for_item(item))
    owner = (item.get("type") or "").split(".")[-1]
    name = item.get("name", "")
    # A TypeScript optional method (`name?(...)`) is an interface member too.
    signature = re.escape(name) + r"\??\s*\([^;{}]*\)[^;{}]*;"
    python_signature = re.escape(name) + r"\s*\([^\n]*\)[^\n]*\.\.\."
    for source in candidates:
        if not source.is_file():
            continue
        text = source.read_text(errors="ignore")
        if item.get("sdk") == "python":
            try:
                tree = ast.parse(text)
            except SyntaxError:
                continue
            for node in ast.walk(tree):
                if not isinstance(node, ast.ClassDef) or node.name != owner:
                    continue
                is_protocol = any(
                    (isinstance(base, ast.Name) and base.id == "Protocol")
                    or (isinstance(base, ast.Attribute) and base.attr == "Protocol")
                    for base in node.bases
                )
                if is_protocol and any(
                    isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef))
                    and member.name == name
                    and len(member.body) == 1
                    and isinstance(member.body[0], ast.Expr)
                    and isinstance(member.body[0].value, ast.Constant)
                    and member.body[0].value.value is Ellipsis
                    for member in node.body
                ):
                    return True
        # Bound the search to the declaration instead of running a collection
        # of nested ``[\s\S]*?`` expressions over generated multi-megabyte
        # sources.  The old expressions became catastrophically slow once the
        # generated SDKs entered this gate.
        if item.get("sdk") == "go":
            header = re.search(rf"\btype\s+{re.escape(owner)}\s+interface\s*\{{", text)
        else:
            header = re.search(rf"\binterface\s+{re.escape(owner)}\b[^{{]*\{{", text)
        if header and re.search(signature, text[header.start():header.start() + 20_000]):
            return True
        if re.search(rf"\bdelegate\b[^;]*\b{re.escape(owner)}\s*\(", text):
            return True
    return False


def checker_sources_for_item(item: dict) -> list[Path]:
    sdk = item.get("sdk")
    if sdk not in SDK_NAMES:
        return []
    try:
        source_checker = load_source_checker()
        return source_checker.sdk_sources(item, {sdk: source_checker.source_files(ROOT / "sdks" / sdk)})
    except (KeyError, OSError):
        return []


def validate_adapter_body(sdk: str, item: dict, body: tuple[str, str], allow_row: dict | None, contract_rows: dict, checker) -> str | None:
    """Reject allowlisted methods whose body implements policy instead of bridging."""
    mapping = item.get("mapping") or {}
    category = allow_row.get("category") if allow_row else None
    if category is None:
        category = next((contract_rows[key]["category"] for key in mapping.get("host_contract_ids", []) if key in contract_rows), None)
    source = strip_comments_and_literals(body[1], sdk)
    name = item.get("name", "")
    if allow_row:
        expected_hash = allow_row["body_hashes"].get(item.get("id"))
        actual_hash = hashlib.sha256(body[1].encode("utf-8")).hexdigest()
        if expected_hash != actual_hash:
            return "source body is not pinned to its exact reviewed entry in wrapper_allowlist.json"
    mode = allow_row.get("mode") if allow_row else None
    if mode == "native_accessor":
        if (
            is_pure_getter(item, body)
            or reaches_native(sdk, item, checker, body[1])
            or python_accessor_projects_rust_value(item, body)
        ):
            return None
        # A Python property may project one field from a Rust-backed snapshot.
        if sdk == "python" and re.fullmatch(r"self\.metrics\[['\"][A-Za-z_]+['\"]\]", body[1].strip()):
            text = (ROOT / body[0]).read_text(errors="ignore")
            if re.search(r"metrics\s*=\s*property\(lambda\s+self:\s*json\.loads\(self\._native\.snapshot_json\(\)\)\)", text):
                return None
        if sdk == "typescript" and item.get("name") == "abiVersion" and re.search(r"this\.versionNative\(\)", body[1]):
            return None
        return "is not a native-backed accessor"
    if mode == "host_callback_registration":
        if (name.lower().startswith(("register", "add", "attach", "bind", "set", "evaluate"))
                or re.search(r"(?:register|add|attach|bind|set)\w*\s*\(|(?:handler|callback|endpoint|tool|primitives|_endpoints|policy)\s*(?:\[|=|\.put|\()", source, re.I)):
            return None
        return "does not only register or attach a host callback"
    if mode == "callback_context":
        if re.search(r"_current_[A-Za-z0-9_]+|ContextVar|contextvars|ambientDelegation|enterDelegation", body[1]):
            return None
        return "does not only bridge host callback context"
    if mode == "host_cancellation":
        if re.search(r"(?:cancelled|isCancelled|CancellationToken|cancelToken|\.cancel\s*\(|cancel\.compareAndSet)", source, re.I):
            return None
        return "does not only bridge host cancellation state"
    if mode == "host_config":
        if re.search(r"(?:webhook|listener|publicBaseUrl|public_base_url)", source, re.I) and re.search(r"(?:this\.|self\.)\w+\s*=", source):
            return None
        return "does not only configure the host HTTP adapter"
    if mode == "listener_lifecycle":
        if re.search(r"server|listener|socket|serve|shutdown|close|stop", source, re.I):
            return None
        return "does not only control the host HTTP listener lifecycle"
    if mode == "stdio_transport":
        if re.search(r"ServerDispatchRaw|server_dispatch_raw|RunStdioAsync\s*\(", source):
            return None
        return "does not delegate stdio protocol dispatch to Rust"
    if mode == "delegating_alias":
        if re.fullmatch(r"\{?\s*return\s+[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)+\s*\([^;]*\)\s*;?\s*\}?", source.strip()):
            return None
        return "contains behavior beyond a single host-wrapper delegation"
    if mode == "host_async_bridge":
        # Java CompletionStage overloads may bridge callback completion onto a
        # host executor, but the policy/agent operation must remain the Rust
        # call made by the delegated synchronous method. Keep this exact and
        # body-hash pinned by the allowlist.
        if re.fullmatch(r"\s*\{?\s*return\s+[A-Za-z_$][\w$]*\s*\([^;]*\)\s*;?\s*\}?", source.strip()):
            return None
        if (re.search(r"CompletableFuture\.supplyAsync\s*\(", body[1])
                and re.search(r"runAgentWithPolicy(?:Decision)?\s*\(|streamAgentWithPolicy(?:Decision)?\s*\(", body[1])
                and not re.search(r"\b(?:for|while|switch)\s*\(", source)):
            return None
        return "does not only bridge the Rust-backed call onto a host async executor"
    if mode == "transactional_callback_bridge":
        # These adapters package DTO fields and register/invoke user callbacks;
        # Rust owns the transaction state machine and idempotency decisions.
        rust_call = re.search(r"(?:runTransactionalSideEffect|execute_transactional_side_effect)", body[1])
        callback = re.search(r"(?:execute_fn|status_fn|statusLookup|execute)", body[1])
        if rust_call and callback:
            return None
        return "does not bridge the transactional host callback through Rust"
    if mode == "builder_chain":
        if re.search(r"\.requiresSkill\s*\([^)]*\)\s*\.skillCatalogHandle\s*\(", body[1]):
            return None
        return "does not only chain host DTO builder methods"
    if mode == "policy_callback_bridge":
        if (re.search(r"RunWithPolicyDecision\s*\(", body[1])
                and re.search(r"(?:EvaluateHostCallback|authorize\s*\()", body[1])):
            return None
        return "does not pass host authorization through the Rust policy runner"
    if mode == "native_result_conversion":
        if sdk == "python" and re.search(r"_c\(self\._list_spans_sync\(", body[1]):
            file_text = (ROOT / body[0]).read_text(errors="ignore")
            has_native_fallbacks = (
                re.search(r"def _list_spans_sync\b[\s\S]*?list_spans_with_parents[\s\S]*?list_spans\(", file_text)
                is not None
            )
            maps_storage_rows = re.search(
                r"['\"]span_id['\"]\s*:\s*r\[0\][\s\S]*?['\"]trace_id['\"]\s*:\s*r\[1\]",
                file_text,
            ) is not None
            if has_native_fallbacks and maps_storage_rows:
                return None
        return "does not only translate the Rust span result into the public host DTO"
    if allow_row and allow_row.get("mode") == "value_accessor":
        # Immutable option/result accessors and defensive DTO copies carry
        # host values but do not decide runtime behavior.
        if is_pure_getter(item, body) or re.fullmatch(
            r"\{?\s*return\s+(?:(?:this|[A-Za-z_]\w*)\.)?[A-Za-z_$][\w$]*(?:\.deepCopy\(\))?\s*;?\s*\}?", source.strip()
        ):
            return None
        return "is not a value accessor or defensive DTO copy"
    if allow_row and allow_row.get("mode") == "dto_conversion":
        # An explicit per-symbol exception for converting an already
        # Rust-normalized value into a language-native request DTO.
        if re.search(r"(?:new\s+[A-Z]\w*|new\(\)|Serialize|serialize|to_openai_tool|parameters_schema|function)", source, re.I):
            return None
        return "does not only convert a normalized value into a host DTO"
    if allow_row and allow_row.get("mode") == "workflow_spec_builder":
        if re.search(r"_graph\(\).*(?:update|set)|(?:add|entry|edge|conditional|map_step)", body[1], re.I):
            return None
        return "does not only build a declarative workflow DTO"
    if allow_row and allow_row.get("mode") == "storage_initialize":
        if re.search(r"get_running_loop|_loop|initialize", body[1], re.I):
            return None
        return "does not only bind the host storage adapter runtime"
    if allow_row and allow_row.get("mode") == "callback_registration":
        if re.search(r"\b(?:Tool|Workflow|StepPrimitive|Subagent)\s*\(", source) or "dec(" in source or "return dec" in source:
            return None
        return "does not only register a host callback descriptor"
    if is_pure_getter(item, body):
        return None
    if category == "ffi_lifecycle":
        if (reaches_native(sdk, item, checker, body[1]) or is_pure_getter(item, body)
                or re.search(r"invokeExact\s*\(|(?:abiVersion|AbiVersion)\s*\(\)|\breturn\s+(?:e\.)?(?:Message|Cause)\b", source)):
            return None
        return "does not marshal to a native operation or expose a simple native handle"
    if category == "async_callback":
        if reaches_native(sdk, item, checker, body[1]):
            return None
        if (
            sdk == "python"
            and item.get("public_path") == "ish.integrations.protocols.mcp_server.MCPServer.run_stdio"
            and "_handle_request_json" in body[1]
            and checker.python_operation_reachable(
                (ROOT / body[0]).read_text(errors="ignore"),
                "_handle_request_json",
                "MCPServer",
                "mcp.server.dispatch",
            )
        ):
            return None
        if re.search(r"(?:\b\w*(?:callback|handler|execute|generate|authorize|evaluator|subscriber|delegate|invoke)\s*\(|\.\w*(?:Execute|Invoke|Handler|Callback)\s*\()", source, re.I):
            return None
        if re.search(r"(?:policyEngine|policy_engine|onEvent|on_event|callback|handler|executeFn|execute_fn)", source, re.I) and re.search(r"(?:new\s+\w+|return\s+\w+\s*\(|return\s+new\s+\w+)", source):
            return None
        if is_pure_getter(item, body) or re.search(r"(?:deepCopy|clone)\s*\(\)", source):
            return None
        return "does not invoke a requested host callback or delegate to Rust"
    if category == "http_server":
        if reaches_native(sdk, item, checker, body[1]):
            return None
        if name.lower() in {"start", "stop", "close", "port", "setapprovalwebhook", "serve_forever", "serve", "__call__"} and re.search(
            r"(?:listener|server|socket|accept|serve_forever|shutdown|webhookUrl|publicBaseUrl|\.port|HTTPServer)", source, re.I
        ):
            return None
        if name == "address" and sdk == "typescript" and re.search(r"this\.server\??\.address\s*\(", body[1]):
            return None
        return "does not delegate request/response planning to Rust"
    if category == "storage_connector":
        if reaches_native(sdk, item, checker, body[1]) or re.search(
            r"\b(?:connector|StorageConnector|put_if|query|delete|on_close|callback)\b", source, re.I
        ):
            return None
        if name in {"initialize", "get", "put", "put_if", "query", "delete", "get_step_result", "claim_workflow_step", "save_step_result"}:
            return None
        return "does not bridge a host StorageConnector callback"
    return "has an unsupported host-adapter category"


def is_allowed_by_contract(item: dict, contract_members: dict[str, set[str]]) -> bool:
    host_ids = (item.get("mapping") or {}).get("host_contract_ids", [])
    return bool(host_ids) and all(
        value in contract_members and item.get("id") in contract_members[value]
        for value in host_ids
    )


_BRANCH_COUNT_CACHE: dict[tuple[str, str], int | None] = {}


def branch_count(sdk: str, item: dict, checker) -> int | None:
    key = (sdk, item.get("id", ""))
    if key not in _BRANCH_COUNT_CACHE:
        _BRANCH_COUNT_CACHE[key] = _branch_count_uncached(sdk, item, checker)
    return _BRANCH_COUNT_CACHE[key]


def _branch_count_uncached(sdk: str, item: dict, checker) -> int | None:
    """Count control-flow nodes in the exact declaration body where available."""
    public_path = item.get("public_path", "")
    name = item.get("name", "")
    if sdk == "python":
        body = declaration_body(sdk, item, checker)
        if body is None:
            return None
        try:
            return python_ast_branch_count(ast.parse(textwrap.dedent(body[1])))
        except SyntaxError:
            return None
    if sdk == "typescript":
        sources = checker.sdk_sources(item, {"typescript": checker.source_files(ROOT / "sdks/typescript")})
        for source in sources:
            declarations = checker.typescript_callable_bodies(str(source))
            for header, body, owner in declarations.get(name, []):
                expected_owner = item.get("type")
                if expected_owner and owner and owner.split(".")[-1] != expected_owner.split(".")[-1]:
                    continue
                return tree_sitter_branch_count(sdk, body)
        return None
    if sdk == "csharp" and item.get("kind") == "property":
        sources = checker.sdk_sources(item, {"csharp": checker.source_files(ROOT / "sdks/csharp")})
        for source in sources:
            text = source.read_bytes()
            tree = get_parser("csharp").parse(text)
            if tree.root_node.has_error:
                continue
            pending = [tree.root_node]
            while pending:
                node = pending.pop()
                pending.extend(node.named_children)
                if node.type != "property_declaration":
                    continue
                name_node = node.child_by_field_name("name")
                owner_node = node.parent
                owner = owner_node.child_by_field_name("name") if owner_node else None
                if (name_node and name_node.text.decode() == name and
                        (not item.get("type") or owner is None or owner.text.decode() == item["type"].split(".")[-1])):
                    return sum(1 for child in walk_tree(node) if child.type in {
                        "if_statement", "for_statement", "foreach_statement", "while_statement",
                        "switch_statement", "catch_clause", "conditional_expression",
                    })
        return None
    sources = checker.sdk_sources(item, {sdk: checker.source_files(ROOT / "sdks" / sdk)})
    if sdk == "go":
        indexed = checker.go_ts_callable_index("go").get(name, [])
        expected_owner = (item.get("type") or "").split(".")[-1]
        for body, owner, _ in indexed:
            if owner and expected_owner and owner != expected_owner:
                continue
            return tree_sitter_branch_count(sdk, body)
        return None
    for source in sources:
        if sdk == "go":
            rows = [(candidate, body, owner) for candidate, body, owner in checker.go_callable_bodies(source)]
        else:
            rows = [(name, row["body"], row.get("owner")) for row in checker.method_declarations(source, name)]
        for candidate, body, owner in rows:
            if candidate != name:
                continue
            expected_owner = item.get("type")
            if expected_owner and owner and owner.split(".")[-1] != expected_owner.split(".")[-1]:
                continue
            return tree_sitter_branch_count(sdk, body)
    return None


def python_ast_branch_count(tree: ast.AST) -> int:
    # A declaration's budget is its own control flow. Nested functions and
    # lambdas are discovered and checked independently by the callable scan;
    # including their bodies here would charge the same branches to both the
    # enclosing method and the callback.
    if isinstance(tree, ast.Module) and len(tree.body) == 1 and isinstance(
        tree.body[0], (ast.FunctionDef, ast.AsyncFunctionDef)
    ):
        tree = tree.body[0]
    count = 0
    pending = [tree]
    while pending:
        node = pending.pop()
        if node is not tree and isinstance(
            node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)
        ):
            continue
        pending.extend(ast.iter_child_nodes(node))
        if isinstance(node, (ast.For, ast.AsyncFor, ast.While, ast.Match)):
            count += 1
        elif isinstance(node, ast.Try):
            count += 1 + len(node.handlers)
        elif isinstance(node, ast.If):
            if not is_guard_condition(ast.unparse(node.test)):
                count += 1
        elif isinstance(node, ast.IfExp):
            if not is_guard_condition(ast.unparse(node.test)):
                count += 1
        elif isinstance(node, ast.BoolOp):
            # Boolean short-circuit expressions can encode hidden policy
            # branches even without an explicit ``if`` statement.
            count += max(0, len(node.values) - 1)
        elif isinstance(node, (ast.ListComp, ast.SetComp, ast.DictComp, ast.GeneratorExp)):
            count += sum(len(generator.ifs) for generator in node.generators)
    return count


def tree_sitter_branch_count(sdk: str, body: str) -> int:
    """Use each language's Tree-sitter grammar to count control-flow nodes."""
    inner = body.strip()
    if sdk == "csharp" and inner.startswith("=>"):
        inner = f"return {inner[2:].strip().rstrip(';')};"
    if sdk == "java":
        inner = re.sub(r"^throws\s+[\w., ]+\s*\{", "{", inner, count=1)
    if inner.startswith("{") and inner.endswith("}"):
        inner = inner[1:-1]
    if sdk == "typescript":
        source = f"function __ish_gate__() {{\n{inner}\n}}"
        language = "typescript"
        branch_types = {"if_statement", "for_statement", "for_in_statement", "while_statement", "switch_statement", "try_statement", "catch_clause", "ternary_expression"}
    elif sdk == "go":
        source = f"package gate\nfunc __ish_gate__() {{\n{inner}\n}}"
        language = "go"
        branch_types = {"if_statement", "for_statement", "expression_switch_statement", "type_switch_statement", "select_statement"}
    elif sdk == "csharp":
        source = f"class __Gate {{ void __ish_gate__() {{\n{inner}\n}} }}"
        language = "csharp"
        branch_types = {"if_statement", "for_statement", "foreach_statement", "while_statement", "switch_statement", "try_statement", "catch_clause", "conditional_expression"}
    elif sdk == "java":
        source = f"class __Gate {{ void __ish_gate__() {{\n{inner}\n}} }}"
        language = "java"
        branch_types = {"if_statement", "for_statement", "enhanced_for_statement", "while_statement", "switch_statement", "switch_expression", "try_statement", "catch_clause", "ternary_expression"}
    else:
        return 0
    tree = get_parser(language).parse(source.encode("utf-8"))
    if tree.root_node.has_error:
        raise ValueError(f"could not parse {sdk} declaration body for wrapper-only AST check: {inner[:240]!r}")
    nested_callable_types = {
        "typescript": {"function_declaration", "method_definition", "arrow_function", "function_expression"},
        "go": {"function_declaration", "method_declaration", "func_literal"},
        "csharp": {"method_declaration", "constructor_declaration", "lambda_expression", "local_function_statement"},
        "java": {"method_declaration", "constructor_declaration", "lambda_expression"},
    }[sdk]
    root_callable = next(
        (
            node
            for node in walk_tree(tree.root_node)
            if node.type in nested_callable_types
            and node.child_by_field_name("name") is not None
            and node.child_by_field_name("name").text.decode("utf-8", "replace")
            == "__ish_gate__"
        ),
        None,
    )
    if root_callable is None:
        raise ValueError(f"could not find wrapper-only synthetic callable for {sdk}")
    count = 0
    pending = [root_callable]
    while pending:
        node = pending.pop()
        if node is not root_callable and node.type in nested_callable_types:
            continue
        pending.extend(node.named_children)
        if node.type not in branch_types:
            continue
        if node.type in {"if_statement", "while_statement", "ternary_expression", "conditional_expression"}:
            condition = node.child_by_field_name("condition")
            if condition is not None and is_guard_condition(condition.text.decode("utf-8", "replace")):
                continue
        count += 1
    return count


def walk_tree(node):
    pending = [node]
    while pending:
        current = pending.pop()
        yield current
        pending.extend(current.named_children)


NULL_GUARD_CALL = re.compile(
    r"^(?:java\.util\.)?Objects\.requireNonNull\s*\(|^(?:System\.)?(?:ArgumentNullException|ArgumentException|ArgumentOutOfRangeException|"
    r"ObjectDisposedException|InvalidOperationException)\.(?:ThrowIf\w*)\s*\(")


def constructed_error_sites(sdk: str, source: Path) -> list[dict]:
    """Return exact sites which construct an error that can escape a call."""
    relative = source.relative_to(ROOT).as_posix()
    rows: list[dict] = []
    if sdk == "python":
        text = source.read_text(errors="ignore")
        try:
            tree = ast.parse(text)
        except SyntaxError:
            return []
        for node in ast.walk(tree):
            # A raise of a constructed error, or an `assert` (an AssertionError the SDK raises for an argument it judged itself).
            if (isinstance(node, ast.Raise) and isinstance(node.exc, ast.Call)) or isinstance(node, ast.Assert):
                snippet = ast.get_source_segment(text, node) or ast.unparse(node)
                rows.append({"sdk": sdk, "file": relative, "line": node.lineno,
                             "column": node.col_offset + 1, "snippet": snippet.strip()})
        return rows
    tree = parsed_source(sdk, str(source))
    if tree is None or tree.root_node.has_error:
        return []
    if sdk == "go":
        for node in walk_tree(tree.root_node):
            if node.type != "call_expression":
                continue
            function = node.child_by_field_name("function")
            name = function.text.decode("utf-8", "replace") if function is not None else ""
            # An error the SDK mints (errors.New, fmt.Errorf, a typed-error constructor such as NewInvalidArgumentError) or a
            # panic: a Go nil/required-argument guard is one of these unless it reports the fact to Rust (host.value.require).
            arguments = node.child_by_field_name("arguments")
            argument = arguments.text.decode("utf-8", "replace").strip("() \t\n") if arguments is not None else ""
            # `panic(err)` re-raises an error Rust (or a host call) already produced; a panic of a message the SDK words is its own.
            reraise = name == "panic" and re.fullmatch(r"\w+(?:\(.*\))?", argument, re.S) and not argument.startswith(("fmt.", "errors."))
            if (name in {"errors.New", "fmt.Errorf", "panic"} and not reraise) or re.fullmatch(r"New\w*Error", name):
                rows.append({"sdk": sdk, "file": relative, "line": node.start_point.row + 1,
                             "column": node.start_point.column + 1,
                             "snippet": node.text.decode("utf-8", "replace").strip()})
        return rows
    for node in walk_tree(tree.root_node):
        if node.type in {"method_invocation", "invocation_expression"}:
            # The null/argument guards of the standard libraries throw without a `new`: Java Objects.requireNonNull, C#
            # ArgumentNullException.ThrowIfNull and the other ThrowIf helpers.
            call = node.text.decode("utf-8", "replace")
            if NULL_GUARD_CALL.match(call) and not any(r["line"] == node.start_point.row + 1 and r["column"] == node.start_point.column + 1 for r in rows):
                rows.append({"sdk": sdk, "file": relative, "line": node.start_point.row + 1,
                             "column": node.start_point.column + 1, "snippet": call.strip()})
            continue
        if node.type not in {"throw_statement", "throw_expression"}:
            continue
        # `throw new X(...)`, or a TypeScript `throw makeError(...)` (an error built by a call).
        if not any(child.type in {"new_expression", "object_creation_expression", "call_expression"} for child in walk_tree(node)):
            continue
        rows.append({"sdk": sdk, "file": relative, "line": node.start_point.row + 1,
                     "column": node.start_point.column + 1,
                     "snippet": node.text.decode("utf-8", "replace").strip()})
    return rows


def is_rust_error_reconstruction(site: dict) -> bool:
    """Recognize a typed error reconstructed directly from Rust's envelope."""
    path, snippet = site["file"], site["snippet"]
    if path.endswith(("/errors_gen.go", "/Errors.g.cs", "/IshException.java")):
        return True
    if any(marker in snippet for marker in (
        "FromEnvelope(", "fromEnvelope(", "from_envelope(",
        "error(envelope", "envelope.error", "envelope.Error", "env.Message", "env.message",
    )):
        return True
    return path == "sdks/go/native/native.go" and snippet == "errors.New(msg)"


def site_identity(site: dict) -> tuple[str, str, int, str]:
    return (site["sdk"], site["file"], site["line"],
            hashlib.sha256(site["snippet"].encode("utf-8")).hexdigest())


def finding_group(site: dict) -> str:
    text = (site["file"] + " " + site["snippet"]).lower()
    if any(word in text for word in ("agent", "runner", "subagent", "fleet", "delegat")):
        return "agent-runner"
    if any(word in text for word in ("tool", "mcp", "a2a", "acp", "protocol", "prompt", "resource", "completion")):
        return "tools-mcp-protocols"
    if any(word in text for word in ("workflow", "storage", "persist", "checkpoint", "sqlite", "wal")):
        return "workflows-persistence-storage"
    if any(word in text for word in ("stream", "http", "server", "event", "sse", "webhook")):
        return "streams-http-events"
    return "context-skills-models-misc"


def portable_rule(site: dict) -> str:
    """Give equivalent cross-language checks a stable rule id."""
    lowered = site["snippet"].lower()
    canonical = (
        ("sandboxorpath", "sandbox-or-path-type-validation"),
        ("primitive", "runner-primitive-kind-validation"),
        ("a subagent is a", "subagent-kind-validation"),
        ("subagent needs an execute", "subagent-executor-validation"),
        ("model accepts a model config", "model-provider-argument-routing"),
        ("draft_model", "draft-model-provider-argument-routing"),
        ("takes a hostmodelprovider", "host-model-provider-type-validation"),
        ("json.rawjson", "exact-json-integer-host-capability"),
        ("losslessly parse large json integers", "exact-json-integer-host-capability"),
        ("condition is empty", "workflow-condition-validation"),
        ("client must not be", "http-client-required"),
        ("subagent callback must be callable", "subagent-callback-callability"),
    )
    for marker, rule in canonical:
        if marker in lowered:
            return rule
    guard = re.search(r"(?:requirenonnull|throwifnull\w*)\s*\(\s*([\w.]+)", lowered)
    if guard:
        return f"null-guard-{guard.group(1)}"
    argument = re.search(r"argumentnullexception\s*\(\s*nameof\((\w+)\)", lowered)
    if argument:
        return f"required-argument-{argument.group(1)}"
    enum_value = re.search(r"unknown\s+([a-z0-9_]+)\s+value", lowered)
    if enum_value:
        return f"enum-value-{enum_value.group(1)}"
    strings = re.findall(r'(?:"([^"\n]+)"|\'([^\'\n]+)\')', site["snippet"])
    message = max((a or b for a, b in strings), key=len, default=site["snippet"])
    message = re.sub(r"[%$][a-zA-Z]|\{[^}]*\}", " value ", message)
    message = re.sub(r"[^a-z0-9]+", "-", message.lower()).strip("-")
    return (message or hashlib.sha256(site["snippet"].encode()).hexdigest()[:12])[:96]


@lru_cache(maxsize=1)
def generator_source_index() -> tuple[list[tuple[Path, list[str]]], list[tuple[Path, int, str]]]:
    templates: list[tuple[Path, list[str]]] = []
    constants: list[tuple[Path, int, str]] = []
    for path in sorted((ROOT / "sdks/generator/targets").rglob("*")):
        if not path.is_file():
            continue
        if path.suffix in {".tmpl", ".txt"}:
            templates.append((path, path.read_text(errors="ignore").splitlines()))
        elif path.suffix == ".py":
            try:
                tree = ast.parse(path.read_text(errors="ignore"))
            except SyntaxError:
                continue
            constants.extend((path, node.lineno, node.value) for node in ast.walk(tree)
                             if isinstance(node, ast.Constant) and isinstance(node.value, str))
    return templates, constants


def generator_origin(site: dict) -> tuple[str | None, int | None]:
    """Map a generated finding to its checked-in template or generator literal."""
    source = ROOT / site["file"]
    head = source.read_text(errors="ignore")[:300]
    if "generated" not in head.lower() or "do not edit" not in head.lower():
        return None, None
    if source.name == "types_gen.go":
        emitter = ROOT / "sdks/generator/targets/go.py"
        line = next(index for index, text in enumerate(emitter.read_text().splitlines(), 1)
                    if 'files["ish/types_gen.go"]' in text)
        return emitter.relative_to(ROOT).as_posix(), line
    quoted = [a or b for a, b in re.findall(r'(?:"([^"\n]{6,})"|\'([^\'\n]{6,})\')', site["snippet"])]
    templates, constants = generator_source_index()
    shared = {"callbacks.py", "module_items.py", "native_library.py", "runner.py", "sandboxes.py", "streams.py"}

    def relevant(path: Path) -> bool:
        relative = path.as_posix().lower()
        if path.name in shared:
            return True
        return (
            path.name.startswith(site["sdk"])
            or f"/{site['sdk']}_templates/" in relative
            or f"/targets/{site['sdk']}.py" in relative
        )

    first_line = site["snippet"].splitlines()[0].strip()
    if first_line:
        for path, lines in templates:
            if not relevant(path):
                continue
            for line, text in enumerate(lines, 1):
                if first_line == text.strip():
                    return path.relative_to(ROOT).as_posix(), line

    for needle in sorted(quoted, key=len, reverse=True):
        for path, lines in templates:
            if not relevant(path):
                continue
            for line, text in enumerate(lines, 1):
                if needle in text:
                    return path.relative_to(ROOT).as_posix(), line
        matches = [(path, line) for path, line, value in constants if relevant(path) and needle in value]
        if matches:
            preferred = [row for row in matches if site["sdk"] in row[0].name]
            path, line = (preferred or matches)[0]
            return path.relative_to(ROOT).as_posix(), line
    basename = source.name
    for path in sorted((ROOT / "sdks/generator/targets").glob("*.py")):
        for line, text in enumerate(path.read_text(errors="ignore").splitlines(), 1):
            if basename in text:
                return path.relative_to(ROOT).as_posix(), line
    return f"sdks/generator/targets/{site['sdk']}.py", 1


def write_findings(rows: list[dict], json_path: Path) -> None:
    json_path.parent.mkdir(parents=True, exist_ok=True)
    json_path.write_text(json.dumps(rows, indent=2, sort_keys=True) + "\n")
    counts = Counter((row["proposed_group"], row["sdk"], row["classification"]) for row in rows)
    lines = ["# Thin-wrapper findings", "", "## Counts", "",
             "| Group | SDK | Classification | Count |", "|---|---|---|---:|"]
    lines.extend(f"| {group} | {sdk} | {classification} | {count} |"
                 for (group, sdk, classification), count in sorted(counts.items()))
    portable: dict[str, list[dict]] = {}
    for row in rows:
        if row["classification"] == "portable":
            portable.setdefault(row["rule"], []).append(row)
    lines += ["", "## Portable rules", ""]
    for rule, members in sorted(portable.items()):
        sdks = ", ".join(sorted({row["sdk"] for row in members}))
        lines.append(f"- `{rule}` ({sdks}, {len(members)} site{'s' if len(members) != 1 else ''})")
    json_path.with_suffix(".md").write_text("\n".join(lines) + "\n")


def csharp_property_body(source: Path, name: str, owner_name: str | None) -> str | None:
    """Resolve the complete property declaration including getter/setter bodies."""
    raw = source.read_bytes()
    tree = get_parser("csharp").parse(raw)
    if tree.root_node.has_error:
        return None
    for node in walk_tree(tree.root_node):
        if node.type != "property_declaration":
            continue
        name_node = node.child_by_field_name("name")
        owner_node = node.parent
        owner = owner_node.child_by_field_name("name") if owner_node else None
        if (name_node and name_node.text.decode("utf-8", "replace") == name and
                (not owner_name or owner is None or owner.text.decode("utf-8", "replace") == owner_name.split(".")[-1])):
            return raw[node.start_byte:node.end_byte].decode("utf-8", "replace")
    return None


def is_guard_condition(condition: str) -> bool:
    condition = re.sub(r"\s+", " ", condition.strip().strip("()"))
    if not condition:
        return False
    # Marshaling and resource guards are not local policy branches. Accept a
    # simple identifier compared with a null/empty/boolean sentinel, plus the
    # common TryGetProperty/HasValue checks used to construct DTOs.
    if re.fullmatch(
        r"(?:!?\s*[\w.]+(?:\(\))?\s*(?:==|!=|===|!==|is|is not)\s*(?:None|null|nil|true|false|0|empty|EMPTY_STRING|\{\})|"
        r"(?:None|null|nil|true|false|0|empty|EMPTY_STRING)\s*(?:==|!=|===|!==|is|is not)\s*[\w.]+(?:\(\))?|"
        r"!?\s*[\w.]+\.(?:HasValue|IsNull|IsEmpty|IsClosed|IsDisposed)|"
        r"!?\s*[\w.]+\.(?:TryGetProperty|TryGetValue)\s*\([^;]*\))",
        condition,
        re.I,
    ):
        return True
    return bool(re.fullmatch(
        r"(?:!\s*)?(?:[\w.]*?(?:err|error|exception|handle|token|result|response|envelope|option|options|payload|value|pointer|ptr|status|ok|available|cancelled)[\w.]*)\s*(?:==|!=|is not|is|===|!==)\s*(?:None|null|nil|true|false|0|empty|\"\"|''|\{\})"
        r"|(?:None|null|nil|true|false|0|empty|\"\"|'')\s*(?:==|!=|is not|is|===|!==)\s*[\w.]+"
        r"|!?\s*(?:result\.ok|response\.ok|envelope\.ok|cancelled|disposed|closed|isClosed|is_disposed)",
        condition,
        re.I,
    ))


def strip_comments_and_literals(text: str, sdk: str) -> str:
    """Avoid firing local-logic tripwires on prose, comments, and string data."""
    if sdk == "python":
        try:
            tokens = list(__import__("tokenize").generate_tokens(iter(text.splitlines(keepends=True)).__next__))
            lines = text.splitlines(keepends=True)
            for token in tokens:
                if token.type in {__import__("tokenize").COMMENT, __import__("tokenize").STRING}:
                    start_line, start_col = token.start
                    end_line, end_col = token.end
                    if start_line == end_line:
                        lines[start_line - 1] = lines[start_line - 1][:start_col] + " " * (end_col - start_col) + lines[start_line - 1][end_col:]
                    else:
                        for line_number in range(start_line, end_line + 1):
                            left = start_col if line_number == start_line else 0
                            right = end_col if line_number == end_line else len(lines[line_number - 1].rstrip("\n"))
                            lines[line_number - 1] = lines[line_number - 1][:left] + " " * (right - left) + lines[line_number - 1][right:]
            return "".join(lines)
        except (IndentationError, SyntaxError, StopIteration):
            return text
    # For brace languages, strip comments and quoted literals while preserving
    # newlines so source locations remain stable.
    return re.sub(r"//[^\n]*|/\*[\s\S]*?\*/|\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`", " ", text)


def module_mutable_state_names(source: Path, sdk: str) -> list[str]:
    """Find module/type-level mutable caches and registries using syntax trees.

    Ordinary immutable constants and per-call request maps are ignored. The
    rule targets long-lived mutable state (cache/registry/handle tables) which
    can create SDK-local behavior or lifecycle semantics.
    """
    text = source.read_text(errors="ignore")
    candidates: list[str] = []
    state_name = re.compile(r"(?:cache|registry|registr(?:y|ies)|handles?|callbacks?|state|pending|lookup|stores?|connectors?|libraries)", re.I)
    if sdk == "python":
        try:
            tree = ast.parse(text)
        except SyntaxError:
            return []
        for node in tree.body:
            if not isinstance(node, (ast.Assign, ast.AnnAssign)):
                continue
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            value = node.value
            mutable = isinstance(value, (ast.Dict, ast.List, ast.Set)) or (
                isinstance(value, ast.Call) and isinstance(value.func, ast.Name)
                and value.func.id in {"dict", "list", "set"}
            )
            if mutable:
                for target in targets:
                    name = target.id if isinstance(target, ast.Name) else ""
                    if state_name.search(name):
                        candidates.append(name)
    else:
        language = {"typescript": "typescript", "go": "go", "csharp": "csharp", "java": "java"}[sdk]
        raw = text.encode("utf-8")
        tree = get_parser(language).parse(raw)
        if tree.root_node.has_error:
            return []
        if sdk == "typescript":
            declarations = [n for n in tree.root_node.named_children if n.type == "lexical_declaration"]
            for declaration in declarations:
                value = raw[declaration.start_byte:declaration.end_byte].decode("utf-8", "replace")
                if re.search(r"\b(?:Map|Set|WeakMap|WeakSet)\s*<|\bnew\s+(?:Map|Set|WeakMap|WeakSet)\b", value):
                    names = re.findall(r"\b(?:const|let|var)\s+([A-Za-z_$][\w$]*)", value)
                    candidates.extend(name for name in names if state_name.search(name))
        elif sdk == "go":
            declarations = [n for n in tree.root_node.named_children if n.type == "var_declaration"]
            for declaration in declarations:
                value = raw[declaration.start_byte:declaration.end_byte].decode("utf-8", "replace")
                if re.search(r"\bmap\s*\[|\[\]\s*[A-Za-z_*]", value):
                    names = re.findall(r"\bvar\s+([A-Za-z_]\w*)", value)
                    candidates.extend(name for name in names if state_name.search(name))
        else:
            node_types = {"field_declaration"}
            pending = [tree.root_node]
            while pending:
                node = pending.pop()
                pending.extend(node.named_children)
                if node.type not in node_types:
                    continue
                value = raw[node.start_byte:node.end_byte].decode("utf-8", "replace")
                if "static" not in value:
                    continue
                if sdk == "java" and "final" in value and re.search(r"\b(?:List|Map|Set)\.of\s*\(", value):
                    continue
                if not re.search(r"\b(?:Map|Set|Dictionary|ConcurrentHashMap|ConcurrentMap|List|ArrayList|HashMap)\b", value):
                    continue
                names = re.findall(r"\b([A-Za-z_$][\w$]*)\s*(?:=|;)", value)
                candidates.extend(name for name in names if state_name.search(name))
    return candidates


def is_pure_getter(item: dict, body: tuple[str, str] | None) -> bool:
    if body is None:
        # A missing body is not evidence of a getter. Treating it as one made
        # source-resolution failures look like harmless property accessors.
        return False


    source = body[1].strip()
    python_source = re.sub(r"^(?:@[A-Za-z_][\w.]*(?:\([^\n]*\))?\s*\n)+", "", source)
    if item.get("sdk") == "python" and python_source.startswith(("def ", "async def ")):
        try:
            parsed = ast.parse(python_source)
            fn = next(n for n in parsed.body if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef)))
            # A DTO-style property with a direct field getter and setter is
            # still a value accessor. Recognize only the exact two-member
            # shape; do not infer that arbitrary Python properties are DTOs.
            if item.get("kind") == "property" and item.get("name") == fn.name:
                source_tree = ast.parse((ROOT / body[0]).read_text(errors="ignore"))
                owner = (item.get("type") or "").split(".")[-1]
                cls = next((node for node in ast.walk(source_tree)
                            if isinstance(node, ast.ClassDef) and node.name == owner), None)
                setter = None
                if cls is not None:
                    for member in cls.body:
                        if not isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)):
                            continue
                        if any(isinstance(decorator, ast.Attribute)
                               and decorator.attr == "setter"
                               and isinstance(decorator.value, ast.Name)
                               and decorator.value.id == fn.name
                               for decorator in member.decorator_list):
                            setter = member
                            break
                getter_field = (
                    len(fn.body) == 1 and isinstance(fn.body[0], ast.Return)
                    and isinstance(fn.body[0].value, ast.Attribute)
                    and isinstance(fn.body[0].value.value, ast.Name)
                    and fn.body[0].value.value.id == "self"
                )
                setter_field = (
                    setter is not None and len(setter.body) == 1
                    and isinstance(setter.body[0], ast.Assign)
                    and len(setter.body[0].targets) == 1
                    and isinstance(setter.body[0].targets[0], ast.Attribute)
                    and isinstance(setter.body[0].targets[0].value, ast.Name)
                    and setter.body[0].targets[0].value.id == "self"
                    and isinstance(setter.body[0].value, ast.Name)
                    and len(setter.args.args) == 2
                    and setter.body[0].value.id == setter.args.args[1].arg
                )
                if getter_field and setter_field and fn.body[0].value.attr == setter.body[0].targets[0].attr:
                    return True
            # A leading docstring documents the accessor; it is not behaviour.
            statements = fn.body[1:] if (len(fn.body) > 1 and isinstance(fn.body[0], ast.Expr)
                                         and isinstance(fn.body[0].value, ast.Constant)
                                         and isinstance(fn.body[0].value.value, str)) else fn.body
            if len(statements) == 1 and isinstance(statements[0], ast.Return):
                value = statements[0].value
                if (
                    item.get("kind") == "property"
                    and isinstance(value, ast.Attribute)
                    and isinstance(value.value, ast.Name)
                    and value.value.id == "self"
                    and value.attr.startswith("_")
                ):
                    return True
                if isinstance(value, ast.Attribute) and isinstance(value.value, ast.Attribute):
                    if isinstance(value.value.value, ast.Name) and value.value.value.id == "self" and value.value.attr.startswith("_"):
                        return True
            # Opaque native handle properties may guard access with the
            # wrapper's closed-state check. This is resource-lifecycle glue;
            # the returned value itself comes directly from the Rust handle.
            if item.get("kind") == "property" and item.get("name", "").lower().endswith("handle") and len(fn.body) == 2:
                first, second = fn.body
                guarded = (
                    isinstance(first, ast.Expr)
                    and isinstance(first.value, ast.Call)
                    and isinstance(first.value.func, ast.Attribute)
                    and isinstance(first.value.func.value, ast.Name)
                    and first.value.func.value.id == "self"
                    and first.value.func.attr == "_ensure_open"
                )
                returned_native_handle = (
                    isinstance(second, ast.Return)
                    and isinstance(second.value, ast.Attribute)
                    and second.value.attr == "handle"
                    and isinstance(second.value.value, ast.Attribute)
                    and isinstance(second.value.value.value, ast.Name)
                    and second.value.value.value.id == "self"
                    and second.value.value.attr.startswith("_")
                )
                if guarded and returned_native_handle:
                    return True
        except (SyntaxError, StopIteration):
            pass
    if item.get("sdk") == "csharp" and item.get("kind") == "property":
        # Auto-properties are value carriers. Expression-bodied properties
        # are getters only when they return a stored member without a call.
        if re.search(r"\{\s*(?:get|set|init)\s*;\s*\}", source):
            return True
        if re.search(r"=>\s*(?:this\.)?_[A-Za-z_]\w*\s*;?\s*$", source):
            return True
    if item.get("name", "").lower().endswith(("handle", "abiversion")) and re.fullmatch(
        r"\{?\s*return\s+(?:this\.|self\.|[A-Za-z_$][\w$]*\.)?[A-Za-z_$][\w$]*(?:\(\))?\s*;?\s*\}?",
        source,
    ):
        return True
    if item.get("sdk") == "python" and re.fullmatch(r"(?:self\.)?_[A-Za-z_]\w*\.[A-Za-z_]\w*", source):
        return True
    if item.get("sdk") == "go" and re.fullmatch(
        r"\{\s*return\s+[A-Za-z_]\w*\.[A-Za-z_]\w*,\s*nil\s*\}", source
    ):
        return True
    return bool(re.fullmatch(r"(?:\{\s*)?(?:return\s+)?(?:this\.|self\.|s\.)?[A-Za-z_$][\w$]*(?:\s*,\s*nil)?(?:\s*;)?\s*\}?", source))


def python_accessor_projects_rust_value(item: dict, body: tuple[str, str] | None) -> bool:
    """Recognize a one-hop Python property projection from a native (C ABI) snapshot.

    The getter must project one named field from a same-class property whose
    body directly reads a native snapshot. This does not permit arbitrary
    helper chains.
    """
    if item.get("sdk") != "python" or body is None:
        return False
    try:
        getter_tree = ast.parse(textwrap.dedent(body[1]))
        getter = next(
            node for node in getter_tree.body
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
        )
    except (SyntaxError, StopIteration):
        return False
    if len(getter.body) != 1 or not isinstance(getter.body[0], ast.Return):
        return False
    projection = getter.body[0].value
    if not (
        isinstance(projection, ast.Subscript)
        and isinstance(projection.value, ast.Attribute)
        and isinstance(projection.value.value, ast.Name)
        and projection.value.value.id == "self"
        and isinstance(projection.slice, ast.Constant)
        and isinstance(projection.slice.value, str)
    ):
        return False
    property_name = projection.value.attr
    source = ROOT / body[0]
    try:
        source_text = source.read_text()
        tree = ast.parse(source_text)
    except (OSError, SyntaxError):
        return False
    class_name = item.get("public_path", "").split(".")[-2:-1]
    for node in ast.walk(tree):
        if not isinstance(node, ast.ClassDef) or (class_name and node.name != class_name[0]):
            continue
        for member in node.body:
            if not isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)) or member.name != property_name:
                continue
            is_property = any(isinstance(decorator, ast.Name) and decorator.id == "property" for decorator in member.decorator_list)
            if is_property:
                text = ast.get_source_segment(source_text, member) or ""
                return bool(re.search(r"self\._native\.[A-Za-z_]\w*\s*\(", text))
    return False


def python_assigned_lambda_body(source: str, name: str, owner: str | None) -> str | None:
    """Resolve module/class lambda aliases by their declared binding name."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    scope: ast.Module | ast.ClassDef = tree
    if owner:
        scope = next(
            (node for node in ast.walk(tree)
             if isinstance(node, ast.ClassDef) and node.name == owner),
            tree,
        )
    for node in getattr(scope, "body", []):
        value = None
        targets: list[ast.expr] = []
        if isinstance(node, (ast.Assign, ast.AnnAssign)):
            value = node.value
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
        if not isinstance(value, ast.Lambda):
            continue
        if any(isinstance(target, ast.Name) and target.id == name for target in targets):
            return ast.unparse(value.body)
        if any(isinstance(target, ast.Attribute) and target.attr == name for target in targets):
            return ast.unparse(value.body)
    return None


def python_property_lambda_body(source: str, name: str, owner: str | None) -> str | None:
    """Resolve ``property(lambda ...)`` and its setter without hiding the body."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    scope: ast.Module | ast.ClassDef = tree
    if owner:
        scope = next((node for node in ast.walk(tree)
                      if isinstance(node, ast.ClassDef) and node.name == owner), tree)
    for node in getattr(scope, "body", []):
        value = node.value if isinstance(node, (ast.Assign, ast.AnnAssign)) else None
        targets = node.targets if isinstance(node, ast.Assign) else ([node.target] if isinstance(node, ast.AnnAssign) else [])
        if not any((isinstance(t, ast.Name) and t.id == name) or
                   (isinstance(t, ast.Attribute) and t.attr == name) for t in targets):
            continue
        if isinstance(value, ast.Call) and isinstance(value.func, ast.Name) and value.func.id == "property":
            parts = [arg for arg in value.args if isinstance(arg, ast.Lambda)]
            parts.extend(kw.value for kw in value.keywords if isinstance(kw.value, ast.Lambda))
            return "\n".join(ast.unparse(part.body) for part in parts) if parts else None
    return None


@lru_cache(maxsize=1)
def python_class_index() -> dict[str, list[ast.ClassDef]]:
    index: dict[str, list[ast.ClassDef]] = {}
    for source in (ROOT / "sdks/python/src").rglob("*.py"):
        try:
            tree = ast.parse(source.read_text(errors="ignore"))
        except SyntaxError:
            continue
        for node in ast.walk(tree):
            if isinstance(node, ast.ClassDef):
                index.setdefault(node.name, []).append(node)
    return index


def python_cross_file_inherited_callable_body(owner: str, name: str, checker, item: dict) -> str | None:
    """Resolve a concrete inherited Python method from its defining SDK module."""
    class_index = python_class_index()
    visited: set[str] = set()
    pending = [owner.split(".")[-1]]
    while pending:
        cls_name = pending.pop(0)
        if cls_name in visited:
            continue
        visited.add(cls_name)
        for cls in class_index.get(cls_name, []):
            for member in cls.body:
                if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)) and member.name == name:
                    return ast.unparse(member)
                if isinstance(member, (ast.Assign, ast.AnnAssign)):
                    value = member.value
                    targets = member.targets if isinstance(member, ast.Assign) else [member.target]
                    if isinstance(value, ast.Lambda) and any(
                        isinstance(target, ast.Name) and target.id == name for target in targets
                    ):
                        return ast.unparse(value.body)
                    if isinstance(value, ast.Call) and isinstance(value.func, ast.Name) and value.func.id == "property":
                        for lam in value.args:
                            if isinstance(lam, ast.Lambda) and any(
                                isinstance(target, ast.Name) and target.id == name for target in targets
                            ):
                                return ast.unparse(lam.body)
            pending.extend(base.id for base in cls.bases if isinstance(base, ast.Name))
    return None


def python_module_lambda_body(source: str, item: dict) -> str | None:
    """Resolve a module lambda using its reflected parameter list."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    expected = [
        row.get("name") for row in item.get("parameters", [])
        if row.get("name") not in {"self", "cls"}
    ]
    matches = []
    for node in tree.body:
        if not isinstance(node, (ast.Assign, ast.AnnAssign)) or not isinstance(node.value, ast.Lambda):
            continue
        args = node.value.args
        names = [arg.arg for arg in args.posonlyargs + args.args + args.kwonlyargs]
        if args.vararg:
            names.append(args.vararg.arg)
        if args.kwarg:
            names.append(args.kwarg.arg)
        if names == expected:
            matches.append(ast.unparse(node.value.body))
    return matches[0] if len(matches) == 1 else None


def python_inherited_callable_body(source: str, owner: str, name: str) -> str | None:
    """Resolve a concrete base implementation for simple Python inheritance."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    cls = next((node for node in ast.walk(tree)
                if isinstance(node, ast.ClassDef) and node.name == owner), None)
    if cls is None:
        return None
    for base in cls.bases:
        # a generic base (`Base[T]`) is its class `Base`
        base = base.value if isinstance(base, ast.Subscript) else base
        base_name = base.id if isinstance(base, ast.Name) else None
        if not base_name:
            continue
        body = checker_body = None
        for node in getattr(tree, "body", []):
            if not isinstance(node, ast.ClassDef) or node.name != base_name:
                continue
            for member in node.body:
                if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)) and member.name == name:
                    checker_body = ast.unparse(member)
                elif isinstance(member, (ast.Assign, ast.AnnAssign)):
                    value = member.value
                    targets = member.targets if isinstance(member, ast.Assign) else [member.target]
                    if isinstance(value, ast.Lambda) and any(
                        isinstance(target, ast.Name) and target.id == name for target in targets
                    ):
                        checker_body = ast.unparse(value.body)
            if checker_body:
                body = checker_body
                break
        if body:
            return body
    return None


def is_native_c_abi_export(item: dict) -> bool:
    return item.get("name", "").startswith("Native") and item.get("module", "").startswith("ish")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--findings-json", type=Path, help="write the complete constructed-error inventory")
    args = parser.parse_args()
    inventory = json.loads(INVENTORY.read_text())
    ownership = json.loads(OWNERSHIP.read_text())
    allow_doc = json.loads(ALLOWLIST.read_text())
    contracts = allowed_contracts(allow_doc)
    dto_member_ids = {
        row.get("id") for row in allow_doc.get("dto_members", []) if row.get("reason", "").strip()
    }
    contract_members = {
        contract_id: {member.get("id") for member in row["members"]}
        for contract_id, row in contracts.items()
    }
    inventory_by_id = {item.get("id"): item for item in inventory.get("api_items", [])}
    mapped_contract_ids: dict[str, set[str]] = {key: set() for key in contracts}
    for item in inventory.get("api_items", []):
        for contract_id in (item.get("mapping") or {}).get("host_contract_ids", []):
            if contract_id in mapped_contract_ids:
                mapped_contract_ids[contract_id].add(item.get("id"))
    for contract_id, members in contract_members.items():
        for member_id in members:
            item = inventory_by_id.get(member_id)
            if item is None or contract_id not in (item.get("mapping") or {}).get("host_contract_ids", []):
                errors_message = f"wrapper allowlist {contract_id} contains a stale/non-matching member {member_id}"
                raise ValueError(errors_message)
        missing = mapped_contract_ids[contract_id] - members
        if missing:
            raise ValueError(f"wrapper allowlist {contract_id} omits {len(missing)} mapped members")
    dto_symbols = {
        (row.get("sdk", ""), row.get("public_path", ""))
        for row in allow_doc.get("dto_symbols", [])
        if row.get("reason", "").strip()
    }
    symbols = {}
    for row in allow_doc.get("symbols", []):
        key = (row.get("sdk"), row.get("public_path"))
        if key in symbols or row.get("category") not in allow_doc["categories"] or not row.get("reason", "").strip():
            raise ValueError(f"invalid or duplicate exact-symbol allowlist entry: {row!r}")
        source = ROOT / row.get("path", "")
        if not source.is_file() or not source.resolve().is_relative_to(ROOT.resolve()):
            raise ValueError(f"allowlisted symbol path must name an SDK source file: {row!r}")
        symbols[key] = row
    state_rows = {}
    for row in allow_doc.get("mutable_state", []):
        key = (row.get("sdk"), row.get("path"), row.get("name"))
        if (key in state_rows or row.get("category") not in allow_doc["categories"]
                or not row.get("reason", "").strip()):
            raise ValueError(f"invalid or duplicate mutable-state allowlist entry: {row!r}")
        source = ROOT / row.get("path", "")
        if row.get("sdk") not in SDK_NAMES or not source.is_file() or not source.resolve().is_relative_to(ROOT.resolve()):
            raise ValueError(f"mutable-state allowlist path must name an SDK source file: {row!r}")
        state_rows[key] = row
    private_symbols = {}
    for row in allow_doc.get("private_symbols", []):
        key = (row.get("sdk"), row.get("path"), row.get("name"))
        budget = row.get("branch_budget", 3)
        if (
            key in private_symbols
            or row.get("category") not in allow_doc["categories"]
            or not row.get("reason", "").strip()
            or not isinstance(budget, int)
            or isinstance(budget, bool)
            or budget < 0
            or (budget > 3 and not row.get("branch_reason", "").strip())
        ):
            raise ValueError(f"invalid or duplicate private_symbols allowlist entry: {row!r}")
        source = ROOT / row.get("path", "")
        if row.get("sdk") not in SDK_NAMES or not source.is_file() or not source.resolve().is_relative_to(ROOT.resolve()):
            raise ValueError(f"private_symbols allowlist path must name an SDK source file: {row!r}")
        private_symbols[key] = row
    constructed_errors = {}
    for row in allow_doc.get("constructed_errors", []):
        key = (row.get("sdk"), row.get("path"), row.get("line"), row.get("snippet_sha256"))
        source = ROOT / row.get("path", "")
        if (
            key in constructed_errors
            or row.get("sdk") not in SDK_NAMES
            or row.get("category") not in allow_doc["categories"]
            or not row.get("reason", "").strip()
            or not isinstance(row.get("line"), int)
            or not re.fullmatch(r"[0-9a-f]{64}", str(row.get("snippet_sha256", "")))
            or not source.is_file()
            or not source.resolve().is_relative_to(ROOT.resolve())
        ):
            raise ValueError(f"invalid or duplicate constructed_errors allowlist entry: {row!r}")
        constructed_errors[key] = row
    checker = load_source_checker()
    errors: list[str] = []

    # This enforces the recorded, exact declaration -> SDK body -> native
    # bridge -> Rust capability chain. The separate checker validates all links.
    callable_items = [
        item for item in inventory.get("api_items", [])
        if item.get("sdk") in DECLARATION_SDK_NAMES
        and item.get("kind") in CALLABLE_KINDS[item["sdk"]]
    ]
    callable_ids = {item.get("id") for item in callable_items}
    if len(callable_ids) != len(callable_items):
        raise ValueError("public API inventory has duplicate callable declaration IDs")
    print("wrapper-only: indexing generated value members", flush=True)
    generated_value_members = {
        item.get("id") for item in callable_items
        if is_generated_value_member(item, checker) or is_python_value_member(item, checker)
    }
    dto_ids = {
        item.get("id") for item in callable_items
        if is_constructor(item) or is_disposal(item)
        or is_dto(item, dto_member_ids)
        or item.get("id") in generated_value_members
        or (item.get("sdk"), item.get("public_path", "")) in dto_symbols
    }
    in_scope_ids = callable_ids - dto_ids
    print(f"wrapper-only: indexed; checking missing Rust paths across {len(callable_items)} declarations", flush=True)
    paths = {row.get("id"): row for row in ownership.get("call_paths", [])}

    for key, symbol in symbols.items():
        exact_ids = {
            item.get("id") for item in callable_items
            if (item.get("sdk"), item.get("public_path", "")) == key
            and not is_constructor(item) and not is_disposal(item)
            and item.get("id") not in dto_ids
            and item.get("id") not in generated_value_members
            and (item.get("sdk"), item.get("public_path", "")) not in dto_symbols
        }
        hashes = symbol.get("body_hashes", {})
        abstracts = symbol.get("abstract_member_ids", {})
        for api_id in exact_ids - set(hashes) - set(abstracts):
            errors.append(f"exact allowlisted symbol {key[0]}:{key[1]} does not pin public member {api_id} to a reviewed body")
        for api_id, reason in abstracts.items():
            item = inventory_by_id.get(api_id)
            if api_id not in exact_ids or not reason.strip() or not is_abstract_host_callback(item, symbol, contracts):
                errors.append(f"exact allowlisted symbol {key[0]}:{key[1]} has an invalid abstract-member exemption for {api_id}")

    # Contract membership is never a blanket exemption. Every allowlisted
    # member records its exact source body and the source-level basis for
    # treating that body as an interface, DTO, direct Rust path, or host
    # boundary. This makes adapter review stale as soon as a body changes.
    for contract_id, contract in contracts.items():
        for member in contract["members"]:
            item = inventory_by_id[member["id"]]
            audit = member.get("audit")
            if not isinstance(audit, dict):
                errors.append(f"wrapper allowlist {contract_id} member {member['id']} has no line-level audit record")
                continue
            identity = (item.get("sdk"), item.get("public_path"), item.get("kind"))
            if (audit.get("sdk"), audit.get("public_path"), audit.get("kind")) != identity:
                errors.append(f"wrapper allowlist {contract_id} member {member['id']} audit identity is stale")
                continue
            sdk = item.get("sdk")
            if sdk not in DECLARATION_SDK_NAMES or item.get("kind") not in CALLABLE_KINDS[sdk]:
                if audit.get("exclusion") != "non_callable_surface_member":
                    errors.append(f"wrapper allowlist {contract_id} non-callable member {member['id']} lacks an explicit exclusion")
                continue
            if is_constructor(item):
                excluded = "constructor"
            elif is_disposal(item):
                excluded = "disposal"
            elif (is_dto(item, dto_member_ids) or item.get("id") in generated_value_members
                  or (sdk, item.get("public_path", "")) in dto_symbols):
                excluded = "dto"
            else:
                excluded = None
            if excluded:
                if audit.get("exclusion") != excluded:
                    errors.append(f"wrapper allowlist {contract_id} member {member['id']} must be classified as {excluded}")
                continue
            body = declaration_body(sdk, item, checker)
            symbol = symbols.get((sdk, item.get("public_path", "")))
            # A generated `_ish_core` binding has no hand-written body to pin:
            # has_direct_c_abi_binding verifies the exact generated method,
            # its generator banner, and the C ABI operation it reaches.
            if has_direct_c_abi_binding(item, checker):
                if audit.get("classification") != "c_abi_binding":
                    errors.append(f"wrapper allowlist {contract_id} member {member['id']} is not classified as its generated C ABI binding")
                continue
            if body is None:
                if (audit.get("classification") != "abstract_interface"
                        or not is_abstract_host_callback(item, symbol, contracts)):
                    errors.append(f"wrapper allowlist {contract_id} member {member['id']} has no auditable implementation body")
                continue
            digest = hashlib.sha256(body[1].encode("utf-8")).hexdigest()
            if audit.get("source_path") != body[0] or audit.get("body_sha256") != digest:
                errors.append(f"wrapper allowlist {contract_id} member {member['id']} source body changed since review")
                continue
            if is_python_protocol_stub(body) and is_abstract_host_callback(item, symbol, contracts):
                observed = "abstract_interface"
            elif is_pure_getter(item, body):
                observed = "native_or_value_accessor"
            elif reaches_native(sdk, item, checker, body[1]):
                observed = "rust_call_path"
            else:
                adapter_error = validate_adapter_body(sdk, item, body, symbol, contracts, checker)
                if adapter_error:
                    errors.append(f"wrapper allowlist {contract_id} member {member['id']} fails adapter audit: {adapter_error}")
                    continue
                category = symbol.get("mode") if symbol and symbol.get("mode") else contract["category"]
                observed = "host_adapter:" + str(category)
            if audit.get("classification") != observed:
                errors.append(f"wrapper allowlist {contract_id} member {member['id']} classification is stale (expected {observed})")
    for item in callable_items:
        if (item.get("mapping") or {}).get("classification") != "portable":
            continue
        if (is_constructor(item) or is_disposal(item) or is_dto(item, dto_member_ids)
                or item.get("id") in generated_value_members):
            continue
        if (item.get("sdk"), item.get("public_path", "")) in dto_symbols:
            continue
        if item.get("id") not in paths:
            if (item.get("sdk"), item.get("public_path", "")) in symbols:
                continue
            body = declaration_body(item["sdk"], item, checker)
            body_is_protocol_stub = body is not None and body[1].strip() in {"...", "pass", "raise NotImplementedError"}
            if (body is None or body_is_protocol_stub or is_python_protocol_stub(body)) and is_abstract_host_callback(item, None, contracts):
                continue
            if body is None and is_abstract_host_callback(item, None, contracts):
                continue
            if body is not None and is_pure_getter(item, body):
                continue
            if (body is None or not reaches_native(item["sdk"], item, checker, body[1])) and not has_direct_c_abi_binding(item, checker):
                errors.append(f"{item['sdk']}:{item.get('public_path')}: no verified Rust call path")

    audited = Counter()
    checked_ids: set[str] = set()
    print("wrapper-only: checking adapter ownership and branch budgets", flush=True)
    checked_progress = 0
    for item in inventory.get("api_items", []):
        sdk = item.get("sdk")
        if sdk not in DECLARATION_SDK_NAMES or item.get("kind") not in CALLABLE_KINDS[sdk]:
            continue
        if is_constructor(item):
            audited["constructor"] += 1
            continue
        if is_disposal(item):
            audited["dispose"] += 1
            continue
        if (is_dto(item, dto_member_ids) or item.get("id") in generated_value_members
                or (sdk, item.get("public_path", "")) in dto_symbols):
            audited["explicit_dto"] += 1
            continue
        checked_ids.add(item.get("id"))
        checked_progress += 1
        if checked_progress % 250 == 0:
            print(f"wrapper-only: checked {checked_progress} in-scope declarations", flush=True)
        mapping = item.get("mapping") or {}
        allow_row = symbols.get((sdk, item.get("public_path", "")))
        permitted = is_allowed_by_contract(item, contract_members) or bool(allow_row)
        classification = mapping.get("classification")
        body = declaration_body(sdk, item, checker)
        body_is_protocol_stub = body is not None and (body[1].strip() in {"...", "pass", "raise NotImplementedError"} or is_python_protocol_stub(body))
        if (body is None or body_is_protocol_stub or is_python_protocol_stub(body)) and is_abstract_host_callback(item, allow_row, contracts):
            audited["abstract_host_callback"] += 1
            continue
        has_verified_path = item.get("id") in paths and classification == "portable"
        direct_c_abi = has_direct_c_abi_binding(item, checker)
        if body is not None and is_pure_getter(item, body):
            audited["simple_getter"] += 1
            continue
        if direct_c_abi:
            audited["direct_c_abi_binding"] += 1
            continue
        if body is None:
            if is_abstract_host_callback(item, allow_row, contracts):
                audited["abstract_host_callback"] += 1
                continue
            errors.append(f"{sdk}:{item.get('public_path')}: public callable has no resolved implementation body")
            continue
        if permitted:
            adapter_error = validate_adapter_body(sdk, item, body, allow_row, contracts, checker)
            if adapter_error:
                errors.append(f"{sdk}:{item.get('public_path')}: allowlisted adapter {adapter_error}")
            else:
                audited["host_adapter"] += 1
            # Apply the same branch ceiling to adapter bodies; only a named
            # callback/transport boundary may be exempted by a focused rule.
            branches = branch_count(sdk, item, checker)
            branch_limit = allow_row.get("branch_budget", 3) if allow_row else 3
            branch_reason = allow_row.get("branch_reason", "").strip() if allow_row else ""
            if branches is None:
                errors.append(f"{sdk}:{item.get('public_path')}: allowlisted adapter has no branch-count evidence")
            if branch_limit > 3 and not branch_reason:
                errors.append(f"{sdk}:{item.get('public_path')}: elevated branch budget requires an exact reason")
            if branches is not None and branches > branch_limit:
                errors.append(f"{sdk}:{item.get('public_path')}: {branches} control-flow branches exceed exact limit of {branch_limit}")
            continue
        if not has_verified_path and not reaches_native(sdk, item, checker, body[1]):
            errors.append(f"{sdk}:{item.get('public_path')}: callable does not reach a Rust binding and is not an approved host adapter or DTO")
            continue
        audited["rust_path"] += 1
        branches = branch_count(sdk, item, checker)
        if branches is None:
            errors.append(f"{sdk}:{item.get('public_path')}: implementation body has no branch-count evidence")
        elif branches > 3:
            errors.append(f"{sdk}:{item.get('public_path')}: {branches} control-flow branches exceed the limit of 3")

    # Ban the high-risk local implementation primitives from all production
    # source files not explicitly named as unavoidable host adapters. Specific
    # symbols, rather than whole SDKs, may be exempted in wrapper_allowlist.json.
    print("wrapper-only: scanning local-logic primitives", flush=True)
    finding_rows: list[dict] = []

    def record_source_finding(sdk: str, relative: str, line: int, snippet: str, rule: str) -> None:
        site = {"sdk": sdk, "file": relative, "line": line, "column": 1, "snippet": snippet.strip()}
        template, template_line = generator_origin(site)
        finding_rows.append({
            **site,
            "generator_template": template,
            "generator_template_line": template_line,
            "proposed_group": finding_group(site),
            "classification": "portable",
            "reason": None,
            "rule": rule,
        })

    for sdk in sorted(SDK_NAMES):
        for source in checker.source_files(ROOT / "sdks" / sdk):
            relative = source.relative_to(ROOT).as_posix()
            # Conformance runners and API-probe utilities are verification
            # programs, not SDK runtime code. Their loops and assertions test
            # behavior; they do not ship as library implementation. Public
            # SDK declarations are still covered by the inventory gate above.
            if "/conformance/" in relative or relative.startswith((
                "sdks/go/cmd/conformance/", "sdks/go/internal/apiprobe/", "sdks/typescript/scripts/",
            )):
                continue
            if any(part.lower() in IGNORED_PARTS | {"examples"} for part in source.parts):
                continue
            if source.name.endswith(("_test.go", "_test.py", "Tests.cs", "Test.java")) or relative in KERNEL_SOURCES:
                continue
            source_text = source.read_text(errors="ignore")
            for name in module_mutable_state_names(source, sdk):
                if (sdk, relative, name) not in state_rows:
                    errors.append(f"{relative}: module-level mutable state {name!r} is not an approved host adapter")
                    line = next((index for index, text in enumerate(source_text.splitlines(), 1) if name in text), 1)
                    record_source_finding(sdk, relative, line, source_text.splitlines()[line - 1], "module-mutable-state")
            code = strip_comments_and_literals(source_text, sdk)
            if sdk == "python":
                for binding in assigned_lambda_bindings(source_text):
                    errors.append(f"{relative}: lambda-bound implementation {binding} must be a named function")
                for name, line, branches in python_private_callable_branches(source_text):
                    allow_private = private_symbols.get((sdk, relative, name))
                    limit = allow_private.get("branch_budget", 3) if allow_private else 3
                    if branches > limit:
                        errors.append(
                            f"{relative}:{line}: private/nested callable {name} has {branches} branches; portable policy must move to Rust"
                        )
                        snippet = source_text.splitlines()[line - 1] if line <= len(source_text.splitlines()) else name
                        record_source_finding(sdk, relative, line, snippet, "control-flow-branch-budget")
            else:
                for name, line, branches in tree_sitter_private_callable_branches(sdk, source):
                    allow_private = private_symbols.get((sdk, relative, name))
                    limit = allow_private.get("branch_budget", 3) if allow_private else 3
                    if branches > limit:
                        errors.append(
                            f"{relative}:{line}: private/unexported callable or constructor {name} has {branches} branches; portable policy must move to Rust"
                        )
                        snippet = source_text.splitlines()[line - 1] if line <= len(source_text.splitlines()) else name
                        record_source_finding(sdk, relative, line, snippet, "control-flow-branch-budget")
            for label, pattern in FORBIDDEN_PATTERNS:
                match = pattern.search(code)
                if match:
                    errors.append(f"{relative}: local {label} primitive found outside allowlist")
                    line = code.count("\n", 0, match.start()) + 1
                    snippet = source_text.splitlines()[line - 1] if line <= len(source_text.splitlines()) else match.group(0)
                    record_source_finding(sdk, relative, line, snippet, "forbidden-" + re.sub(r"[^a-z0-9]+", "-", label.lower()).strip("-"))

    print("wrapper-only: scanning constructed errors", flush=True)
    seen_constructed: set[tuple[str, str, int, str]] = set()
    for sdk in sorted(SDK_NAMES):
        for source in checker.source_files(ROOT / "sdks" / sdk):
            relative = source.relative_to(ROOT).as_posix()
            if "/conformance/" in relative or relative.startswith((
                "sdks/go/cmd/conformance/", "sdks/go/internal/apiprobe/", "sdks/typescript/scripts/",
            )):
                continue
            if any(part.lower() in IGNORED_PARTS | {"examples"} for part in source.parts):
                continue
            if source.name.endswith(("_test.go", "_test.py", "Tests.cs", "Test.java")):
                continue
            for site in constructed_error_sites(sdk, source):
                if is_rust_error_reconstruction(site):
                    continue
                identity = site_identity(site)
                seen_constructed.add(identity)
                allow_row = constructed_errors.get(identity)
                template, template_line = generator_origin(site)
                row = {
                    **site,
                    "generator_template": template,
                    "generator_template_line": template_line,
                    "proposed_group": finding_group(site),
                    "classification": "plumbing" if allow_row else "portable",
                    "reason": allow_row.get("reason") if allow_row else None,
                    "rule": None if allow_row else portable_rule(site),
                }
                finding_rows.append(row)
                if allow_row is None:
                    errors.append(
                        f"{site['file']}:{site['line']}: SDK constructs error {site['snippet']!r}; "
                        "portable error policy must come from Rust or the exact plumbing site must be allowlisted"
                    )
    stale_constructed = set(constructed_errors) - seen_constructed
    for sdk, path, line, _ in sorted(stale_constructed):
        errors.append(f"constructed-error allowlist entry is stale: {sdk}:{path}:{line}")
    finding_rows = list({
        (row["sdk"], row["file"], row["line"], row.get("column", 1), row["snippet"], row["classification"], row["rule"]): row
        for row in finding_rows
    }.values())
    finding_rows.sort(key=lambda row: (row["sdk"], row["file"], row["line"], row.get("column", 1), row["snippet"]))
    if args.findings_json:
        write_findings(finding_rows, args.findings_json)

    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import generated_sdks
    errors.extend(f"generated SDK coverage: {problem}" for problem in generated_sdks.verify())
    print(generated_sdks.SUMMARY)
    print(f"Wrapper-only declaration gate: {len(callable_items)} Python/TypeScript declarations; source policy gate: all five SDKs; {len(contracts)} approved host-adapter contracts")
    unchecked_ids = in_scope_ids - checked_ids
    if unchecked_ids:
        errors.append(f"{len(unchecked_ids)} public callable declarations were not checked")
    print(f"Coverage: checked={len(checked_ids)}/{len(in_scope_ids)} in-scope public methods; unchecked={len(unchecked_ids)}")
    print("Audited classifications: " + ", ".join(f"{name}={count}" for name, count in sorted(audited.items())))
    if errors:
        print(f"FAIL: {len(errors)} wrapper-only violations", file=sys.stderr)
        for error in errors:
            print(f"  - {error}", file=sys.stderr)
        return 1
    print("PASS: all portable callables have a Rust path; no unallowlisted host-only callable, excessive branching, or banned local primitive was found")
    print("LIMIT: static source rules do not prove dynamic callback behavior or semantic equivalence for arbitrary user code")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
