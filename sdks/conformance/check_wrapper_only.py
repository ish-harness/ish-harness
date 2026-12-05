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
import importlib.util
import json
import re
import sys
from functools import lru_cache
from pathlib import Path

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
SDK_NAMES = {"python", "typescript", "go", "csharp", "java"}
CALLABLE_KINDS = {
    "python": {"function", "method"},
    "typescript": {"FunctionDeclaration", "MethodDeclaration", "GetAccessor", "SetAccessor"},
    "go": {"function", "method"},
    "csharp": {"method"},
    "java": {"method"},
}
IGNORED_PARTS = {"tests", "test", "node_modules", "target", "bin", "obj", "dist", ".venv", "build"}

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
)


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
        result[contract] = row
    return result


def is_disposal(item: dict) -> bool:
    name = item.get("name", "")
    return name in {"close", "dispose", "Dispose", "Close", "__exit__", "__aexit__"}


def is_constructor(item: dict) -> bool:
    name = item.get("name", "")
    kind = item.get("kind", "").lower()
    return kind == "constructor" or name in {"__init__", "__new__"} or name == "create_strict" or (
        item.get("sdk") == "go" and kind == "function" and name.startswith("New")
    )


def is_dto(item: dict, dto_contracts: set[str]) -> bool:
    mapping = item.get("mapping") or {}
    generated = item.get("name") in {
        "Equals", "GetHashCode", "ToString", "Deconstruct", "op_Equality",
        "op_Inequality", "<Clone>$",
    }
    explicit = item.get("sdk", ""), item.get("type", "")
    return generated or bool(dto_contracts.intersection(mapping.get("host_contract_ids", []))) or explicit in _DTO_TYPES


_DTO_TYPES: set[tuple[str, str]] = set()


def declaration_body(sdk: str, item: dict, checker) -> tuple[str, str] | None:
    """Return source path and exact body for an SDK declaration."""
    name = item.get("name", "")
    sources = checker.sdk_sources(item, {sdk: checker.source_files(ROOT / "sdks" / sdk)})
    for source in sources:
        relative = source.relative_to(ROOT).as_posix()
        if sdk == "python":
            owner = item.get("type")
            qualified = f"{owner}.{name}" if owner and owner not in {"function", "module"} else name
            body = checker.python_callable_body(source.read_text(errors="ignore"), qualified)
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
            for row in checker.method_declarations(source, name):
                expected_owner = item.get("type")
                if expected_owner and row.get("owner") and row["owner"].split(".")[-1] != expected_owner.split(".")[-1]:
                    continue
                return relative, row["body"]
    return None


FFI_MARKERS = {
    "python": re.compile(r"(?:_ish_core\.|ish_invoke_json_py|\b_invoke\s*\(|\.invoke\s*\(|\.run\s*\(|\._native\.)"),
    "typescript": re.compile(r"(?:invokeRustOperation|\.(?:invoke|call)(?:\s*<[^>]+>)?\s*\(|\.runAgent\s*\()"),
    "go": re.compile(r"(?:\.Invoke\s*\(|\.InvokeRaw\s*\(|ish_ffi_call|\binvoke\s*\(|\.RunAgent\s*\()"),
    "csharp": re.compile(r"(?:\.Call\s*\(|\.Invoke\s*\(|ish_ffi_call|NativeMethods\.|\.RunAgent\s*\()"),
    "java": re.compile(r"(?:\.invoke\s*\(|\binvoke\s*\(|\.call\s*\(|ish_ffi_call|downcall\s*\(|\.runAgent\s*\()"),
}


def reaches_native(sdk: str, item: dict, checker, body: str) -> bool:
    if FFI_MARKERS[sdk].search(body):
        return True
    if sdk == "python" and is_native_pyo3_export(item):
        return True
    # Follow one same-file helper edge. Only count a helper if its body itself
    # reaches a native bridge; arbitrary local processing is not a bridge.
    name_pattern = re.compile(r"\b([A-Za-z_$][\w$]*)\s*\(")
    referenced = set(name_pattern.findall(body))
    sources = checker.sdk_sources(item, {sdk: checker.source_files(ROOT / "sdks" / sdk)})
    for source in sources:
        if sdk == "python":
            text = source.read_text(errors="ignore")
            for helper in referenced:
                candidate = checker.python_callable_body(text, helper)
                if candidate and FFI_MARKERS[sdk].search(candidate):
                    return True
        elif sdk == "typescript":
            for helper in referenced:
                if any(FFI_MARKERS[sdk].search(candidate_body) for _, candidate_body, _ in checker.typescript_callable_bodies(str(source)).get(helper, [])):
                    return True
        elif sdk == "go":
            if any(helper in referenced and FFI_MARKERS[sdk].search(candidate_body)
                   for helper, candidate_body, _ in checker.go_callable_bodies(source)):
                return True
        else:
            for helper in referenced:
                if any(FFI_MARKERS[sdk].search(candidate["body"]) for candidate in checker.method_declarations(source, helper)):
                    return True
    return False


def is_allowed_by_contract(mapping: dict, contracts: dict[str, dict]) -> bool:
    host_ids = mapping.get("host_contract_ids", [])
    return bool(host_ids) and all(value in contracts for value in host_ids)


def branch_count(sdk: str, item: dict, checker) -> int | None:
    """Count control-flow nodes in the exact declaration body where available."""
    public_path = item.get("public_path", "")
    name = item.get("name", "")
    if sdk == "python":
        qualified = public_path.removeprefix("ish.")
        sources = checker.sdk_sources(item, {"python": checker.source_files(ROOT / "sdks/python")})
        for source in sources:
            body = checker.python_callable_body(source.read_text(errors="ignore"), qualified)
            if body:
                try:
                    tree = ast.parse(body)
                except SyntaxError:
                    return None
                return python_ast_branch_count(tree)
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
    sources = checker.sdk_sources(item, {sdk: checker.source_files(ROOT / "sdks" / sdk)})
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
    count = 0
    for node in ast.walk(tree):
        if isinstance(node, (ast.For, ast.AsyncFor, ast.While, ast.Match)):
            count += 1
        elif isinstance(node, ast.If):
            if not is_guard_condition(ast.unparse(node.test)):
                count += 1
        elif isinstance(node, ast.IfExp):
            if not is_guard_condition(ast.unparse(node.test)):
                count += 1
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
        branch_types = {"if_statement", "for_statement", "for_in_statement", "while_statement", "switch_statement", "catch_clause", "ternary_expression"}
    elif sdk == "go":
        source = f"package gate\nfunc __ish_gate__() {{\n{inner}\n}}"
        language = "go"
        branch_types = {"if_statement", "for_statement", "expression_switch_statement", "type_switch_statement", "select_statement"}
    elif sdk == "csharp":
        source = f"class __Gate {{ void __ish_gate__() {{\n{inner}\n}} }}"
        language = "csharp"
        branch_types = {"if_statement", "for_statement", "foreach_statement", "while_statement", "switch_statement", "catch_clause", "conditional_expression"}
    elif sdk == "java":
        source = f"class __Gate {{ void __ish_gate__() {{\n{inner}\n}} }}"
        language = "java"
        branch_types = {"if_statement", "for_statement", "enhanced_for_statement", "while_statement", "switch_statement", "switch_expression", "catch_clause", "ternary_expression"}
    else:
        return 0
    tree = get_parser(language).parse(source.encode("utf-8"))
    if tree.root_node.has_error:
        raise ValueError(f"could not parse {sdk} declaration body for wrapper-only AST check: {inner[:240]!r}")
    count = 0
    pending = [tree.root_node]
    while pending:
        node = pending.pop()
        pending.extend(node.named_children)
        if node.type not in branch_types:
            continue
        if node.type in {"if_statement", "while_statement", "ternary_expression", "conditional_expression"}:
            condition = node.child_by_field_name("condition")
            if condition is not None and is_guard_condition(condition.text.decode("utf-8", "replace")):
                continue
        count += 1
    return count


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
                if not re.search(r"\b(?:Map|Set|Dictionary|ConcurrentHashMap|ConcurrentMap|List|ArrayList|HashMap)\b", value):
                    continue
                names = re.findall(r"\b([A-Za-z_$][\w$]*)\s*(?:=|;)", value)
                candidates.extend(name for name in names if state_name.search(name))
    return candidates


def is_pure_getter(item: dict, body: tuple[str, str] | None) -> bool:
    if body is None:
        return True
    source = body[1].strip()
    return bool(re.fullmatch(r"(?:\{\s*)?(?:return\s+)?(?:this\.|self\.|s\.)?[A-Za-z_$][\w$]*(?:\s*,\s*nil)?(?:\s*;)?\s*\}?", source))


def is_native_pyo3_export(item: dict) -> bool:
    return item.get("name", "").startswith("Native") and item.get("module", "").startswith("ish")


def main() -> int:
    inventory = json.loads(INVENTORY.read_text())
    ownership = json.loads(OWNERSHIP.read_text())
    allow_doc = json.loads(ALLOWLIST.read_text())
    contracts = allowed_contracts(allow_doc)
    dto_contracts = set(allow_doc.get("dto_contracts", []))
    global _DTO_TYPES
    _DTO_TYPES = {
        (row.get("sdk", ""), row.get("type", ""))
        for row in allow_doc.get("dto_types", [])
    }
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
        if not source.is_file() or not str(source.resolve()).startswith(str(ROOT.resolve()) + "/"):
            raise ValueError(f"allowlisted symbol path must name an SDK source file: {row!r}")
        symbols[key] = row
    state_rows = {}
    for row in allow_doc.get("mutable_state", []):
        key = (row.get("sdk"), row.get("path"), row.get("name"))
        if (key in state_rows or row.get("category") not in allow_doc["categories"]
                or not row.get("reason", "").strip()):
            raise ValueError(f"invalid or duplicate mutable-state allowlist entry: {row!r}")
        source = ROOT / row.get("path", "")
        if row.get("sdk") not in SDK_NAMES or not source.is_file() or not str(source.resolve()).startswith(str(ROOT.resolve()) + "/"):
            raise ValueError(f"mutable-state allowlist path must name an SDK source file: {row!r}")
        state_rows[key] = row
    checker = load_source_checker()
    errors: list[str] = []

    # This enforces the recorded, exact declaration -> SDK body -> native
    # bridge -> Rust capability chain. The separate checker validates all links.
    portable = [
        item for item in inventory.get("api_items", [])
        if item.get("sdk") in SDK_NAMES
        and item.get("kind") in CALLABLE_KINDS[item["sdk"]]
        and (item.get("mapping") or {}).get("classification") == "portable"
    ]
    paths = {row.get("id"): row for row in ownership.get("call_paths", [])}
    for item in portable:
        if item.get("id") not in paths:
            body = declaration_body(item["sdk"], item, checker)
            if body is None or not reaches_native(item["sdk"], item, checker, body[1]):
                errors.append(f"{item['sdk']}:{item.get('public_path')}: no verified Rust call path")

    for item in inventory.get("api_items", []):
        sdk = item.get("sdk")
        if sdk not in SDK_NAMES or item.get("kind") not in CALLABLE_KINDS[sdk]:
            continue
        if is_constructor(item) or is_disposal(item) or is_dto(item, dto_contracts) or (sdk, item.get("public_path", "")) in dto_symbols:
            continue
        mapping = item.get("mapping") or {}
        host_ids = set(mapping.get("host_contract_ids", []))
        allow_row = symbols.get((sdk, item.get("public_path", "")))
        permitted = is_allowed_by_contract(mapping, contracts) or bool(allow_row)
        classification = mapping.get("classification")
        body = declaration_body(sdk, item, checker)
        has_verified_path = item.get("id") in paths and classification == "portable"
        if not permitted and not has_verified_path and is_pure_getter(item, body):
            continue
        if not permitted and not has_verified_path and body is None and not mapping.get("rust_capability"):
            # Zero-argument accessors and generated property surfaces are DTO
            # reads, not executable capabilities. The inventory distinguishes
            # these imperfectly across language reflection APIs.
            params = [p for p in item.get("parameters", []) if p.get("name") not in {"self", "this", "receiver"}]
            if not params or is_pure_getter(item, body):
                continue
        if not permitted and not has_verified_path and (body is None or not reaches_native(sdk, item, checker, body[1])):
            errors.append(f"{sdk}:{item.get('public_path')}: callable does not reach a Rust binding and is not an approved host adapter or DTO")
            continue
        if permitted:
            continue
        branches = branch_count(sdk, item, checker)
        if branches is not None and branches > 3:
            errors.append(f"{sdk}:{item.get('public_path')}: {branches} control-flow branches exceed the limit of 3")

    # Ban the high-risk local implementation primitives from all production
    # source files not explicitly named as unavoidable host adapters. Specific
    # symbols, rather than whole SDKs, may be exempted in wrapper_allowlist.json.
    allowed_paths = {row.get("path") for row in allow_doc.get("files", [])}
    for sdk in sorted(SDK_NAMES):
        for source in checker.source_files(ROOT / "sdks" / sdk):
            relative = source.relative_to(ROOT).as_posix()
            if any(part.lower() in IGNORED_PARTS | {"examples", "cmd"} for part in source.parts):
                continue
            if source.name.endswith(("_test.go", "_test.py", "Tests.cs", "Test.java")):
                continue
            if relative in allowed_paths:
                continue
            for name in module_mutable_state_names(source, sdk):
                if (sdk, relative, name) not in state_rows:
                    errors.append(f"{relative}: module-level mutable state {name!r} is not an approved host adapter")
            code = strip_comments_and_literals(source.read_text(errors="ignore"), sdk)
            for label, pattern in FORBIDDEN_PATTERNS:
                if pattern.search(code):
                    errors.append(f"{relative}: local {label} primitive found outside allowlist")

    print(f"Wrapper-only declaration gate: {len(portable)} portable callable declarations; {len(contracts)} approved host-adapter contracts")
    if errors:
        print(f"FAIL: {len(errors)} wrapper-only violations", file=sys.stderr)
        for error in errors[:150]:
            print(f"  - {error}", file=sys.stderr)
        if len(errors) > 150:
            print(f"  ... {len(errors) - 150} more", file=sys.stderr)
        return 1
    print("PASS: all portable callables have a Rust path; no unallowlisted host-only callable, excessive branching, or banned local primitive was found")
    print("LIMIT: static source rules do not prove dynamic callback behavior or semantic equivalence for arbitrary user code")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
