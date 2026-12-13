#!/usr/bin/env python3
"""Check source evidence behind the SDK ownership inventory.

Unlike declaration mapping, this gate resolves each portable API row to a Rust
implementation source and each SDK row to an implementation source. It also
checks a per-callable call-path record tying the SDK declaration, its language
bridge, and a Rust capability together. This is stronger than declaration
mapping alone, but remains source-link evidence: it does not perform
interprocedural analysis or prove that every runtime branch reaches the bridge.
"""

from __future__ import annotations

import ast
import json
import re
import shutil
import subprocess
import sys
import textwrap
from collections import Counter
from functools import lru_cache
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
INVENTORY = ROOT / "sdks/conformance/public-api-surface.json"
CAPABILITIES = ROOT / "sdks/conformance/capabilities.json"
MANIFEST = ROOT / "sdks/c/abi/operations.json"
CALL_PATHS = ROOT / "sdks/conformance/source-ownership-map.json"

SOURCE_SUFFIXES = {".py", ".go", ".cs", ".java", ".ts", ".js", ".mjs"}

CALLABLE_KINDS = {
    "python": {"method", "constructor", "function"},
    "typescript": {"MethodDeclaration", "MethodSignature", "Constructor", "FunctionDeclaration"},
    "go": {"method", "constructor", "function"},
    "csharp": {"method", "constructor"},
    "java": {"method", "constructor"},
}

BRIDGES = {
    "python": ("sdks/python/src/ish/abi.py", ("ish_invoke_json_py",)),
    "typescript": ("sdks/typescript/src/index.ts", ("invokeRustOperation",)),
    "go": ("sdks/go/client.go", ("ish_ffi_call", "func (.*) Invoke")),
    "csharp": ("sdks/csharp/IshClient.cs", ("ish_ffi_call", "Call(string operation")),
    "java": ("sdks/java/src/main/java/io/github/ishharness/IshClient.java", ("ish_ffi_call", "JsonNode invoke")),
}


def callable_rows(inventory: dict) -> list[dict]:
    return [
        item for item in inventory.get("api_items", [])
        if item.get("sdk") in CALLABLE_KINDS
        and item.get("kind") in CALLABLE_KINDS[item["sdk"]]
        and (item.get("mapping") or {}).get("classification") == "portable"
    ]


def named_brace_body(source: str, signature: str) -> str | None:
    """Extract the brace body immediately following an exact recorded signature."""
    start = source.find(signature)
    if start < 0 or source.find(signature, start + len(signature)) >= 0:
        return None
    signature_end = start + len(signature)
    opening = (
        signature_end - 1
        if signature.rstrip().endswith("{")
        else source.find("{", signature_end)
    )
    if opening < 0:
        return None
    depth = 0
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[opening:index + 1]
    return None


def rust_impl_method_body(source: str, impl_type: str, method_name: str) -> str | None:
    """Extract a method body from the named Rust impl block."""
    impl_matches = list(re.finditer(rf"\bimpl\s+(?:<[^>]+>\s*)?{re.escape(impl_type)}\b", source))
    if len(impl_matches) != 1:
        return None
    opening = source.find("{", impl_matches[0].end())
    if opening < 0:
        return None
    depth = 0
    impl_end = -1
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                impl_end = index + 1
                break
    if impl_end < 0:
        return None
    body = source[opening + 1:impl_end - 1]
    methods = list(re.finditer(rf"\bfn\s+{re.escape(method_name)}\s*(?:<[^>]*>)?\s*\(", body))
    if len(methods) != 1:
        return None
    paren = body.find("(", methods[0].start())
    depth = 0
    close = -1
    for index in range(paren, len(body)):
        if body[index] == "(":
            depth += 1
        elif body[index] == ")":
            depth -= 1
            if depth == 0:
                close = index
                break
    if close < 0:
        return None
    brace = body.find("{", close + 1)
    if brace < 0:
        return None
    depth = 0
    for index in range(brace, len(body)):
        if body[index] == "{":
            depth += 1
        elif body[index] == "}":
            depth -= 1
            if depth == 0:
                return body[brace:index + 1]
    return None


def rust_free_function_body(source: str, function_name: str) -> str | None:
    """Extract one Rust free-function body, including functions with generics."""
    matches = list(re.finditer(rf"\b(?:pub\s+)?fn\s+{re.escape(function_name)}\b", source))
    if len(matches) != 1:
        return None
    opening_paren = source.find("(", matches[0].end())
    if opening_paren < 0:
        return None
    depth = 0
    close_paren = -1
    for index in range(opening_paren, len(source)):
        if source[index] == "(":
            depth += 1
        elif source[index] == ")":
            depth -= 1
            if depth == 0:
                close_paren = index
                break
    if close_paren < 0:
        return None
    opening_brace = source.find("{", close_paren + 1)
    if opening_brace < 0:
        return None
    depth = 0
    for index in range(opening_brace, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[opening_brace:index + 1]
    return None


def python_callable_body(source: str, qualified_name: str) -> str | None:
    """Return the AST source for a named Python function or method."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    names = qualified_name.split(".")
    candidates = []

    def visit(node, parents):
        for child in getattr(node, "body", []):
            if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                path = [*parents, child.name]
                if path == names:
                    candidates.append(child)
                visit(child, path)
            elif isinstance(child, ast.ClassDef):
                visit(child, [*parents, child.name])

    visit(tree, [])
    if len(candidates) != 1:
        return None
    lines = source.splitlines()
    node = candidates[0]
    return "\n".join(lines[node.lineno - 1:node.end_lineno])


def python_callable_at_line(source: str, line: int) -> tuple[str, str, str | None, dict[str, list[str]]] | None:
    """Resolve the callable containing an evidence line, including its class."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    classes: dict[str, list[str]] = {}
    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            classes[node.name] = [
                base.id if isinstance(base, ast.Name) else base.attr
                for base in node.bases
                if isinstance(base, (ast.Name, ast.Attribute))
            ]
    candidates: list[tuple[ast.AST, str | None]] = []

    def visit(node: ast.AST, owner: str | None = None) -> None:
        for child in getattr(node, "body", []):
            if isinstance(child, ast.ClassDef):
                visit(child, child.name)
            elif isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                if child.lineno <= line <= child.end_lineno:
                    candidates.append((child, owner))
                visit(child, owner)

    visit(tree)
    if not candidates:
        return None
    node, owner = min(candidates, key=lambda pair: pair[0].end_lineno - pair[0].lineno)
    lines = source.splitlines()
    return "\n".join(lines[node.lineno - 1:node.end_lineno]), node.name, owner, classes


@lru_cache(maxsize=128)
def _python_named_index(text: str):
    """Index one generated Python module once for repeated ownership lookups."""
    classes: dict[str, list[str]] = {}
    aliases: dict[str, str] = {}
    candidates: list[tuple[str, str | None, str]] = []
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return classes, aliases, candidates
    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            classes[node.name] = [
                base.id if isinstance(base, ast.Name) else base.attr
                for base in node.bases if isinstance(base, (ast.Name, ast.Attribute))
            ]
        elif isinstance(node, ast.Assign) and isinstance(node.value, ast.Name):
            for target in node.targets:
                if isinstance(target, ast.Name):
                    aliases[target.id] = node.value.id
    parents = {child: parent for parent in ast.walk(tree) for child in ast.iter_child_nodes(parent)}

    def visit(node: ast.AST, owner: str | None = None) -> None:
        for child in ast.iter_child_nodes(node):
            child_owner = child.name if isinstance(child, ast.ClassDef) else owner
            name = child.name if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)) else None
            if isinstance(child, ast.Lambda):
                parent = parents.get(child)
                if isinstance(parent, ast.Call) and isinstance(parent.func, ast.Name) and parent.func.id == "staticmethod":
                    parent = parents.get(parent)
                if isinstance(parent, (ast.Assign, ast.AnnAssign)):
                    targets = parent.targets if isinstance(parent, ast.Assign) else [parent.target]
                    names = [target.id for target in targets if isinstance(target, ast.Name)]
                    name = names[0] if len(names) == 1 else None
            if name:
                body = ast.get_source_segment(text, child)
                if body is not None:
                    candidates.append((name, owner, body))
            visit(child, child_owner)

    visit(tree)
    return classes, aliases, candidates


def python_named_callable(source: str | list[str], symbol: str, public_name: str, expected_owner: str | None):
    """Resolve a named function/lambda in its declaring class or inherited base."""
    sources = [source] if isinstance(source, str) else source
    classes: dict[str, list[str]] = {}
    aliases: dict[str, str] = {}
    candidates: list[tuple[str, str | None, str]] = []
    for text in sources:
        source_classes, source_aliases, source_candidates = _python_named_index(text)
        classes.update(source_classes)
        aliases.update(source_aliases)
        candidates.extend(candidate for candidate in source_candidates if candidate[0] == public_name)
    if expected_owner is not None:
        actual_expected = aliases.get(expected_owner, expected_owner)
        class_graph = python_project_class_graph()
        class_graph.update(classes)
        candidates = [
            candidate for candidate in candidates
            if candidate[1] is not None and (
                candidate[1] == actual_expected
                or python_class_inherits(class_graph, actual_expected, candidate[1])
            )
        ]
    else:
        candidates = [candidate for candidate in candidates if candidate[1] is None]
    if len(candidates) != 1:
        return None
    return candidates[0][2], classes


def python_callable_invokes(body: str, callee: str) -> bool:
    """Check that a callable body actually invokes a named helper."""
    try:
        tree = ast.parse(textwrap.dedent(body))
    except SyntaxError:
        return False
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        function = node.func
        if isinstance(function, ast.Name) and function.id == callee:
            return True
        if isinstance(function, ast.Attribute) and function.attr == callee:
            return True
    return False


def python_unique_callable_by_name(source: str, name: str, owner: str | None = None) -> str | None:
    """Resolve one helper definition by name in the evidence source file."""
    if owner is not None:
        found = python_named_callable(source, name, name, owner)
        return found[0] if found else None
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    lines = source.splitlines()
    matches: list[str] = []
    parents = {child: parent for parent in ast.walk(tree) for child in ast.iter_child_nodes(parent)}
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == name:
            matches.append("\n".join(lines[node.lineno - 1:node.end_lineno]))
        elif isinstance(node, ast.Lambda):
            parent = parents.get(node)
            if isinstance(parent, ast.Call) and isinstance(parent.func, ast.Name) and parent.func.id == "staticmethod":
                parent = parents.get(parent)
            if isinstance(parent, ast.Assign):
                targets = parent.targets
            elif isinstance(parent, ast.AnnAssign):
                targets = [parent.target]
            else:
                targets = []
            if any(isinstance(target, ast.Name) and target.id == name for target in targets):
                segment = ast.get_source_segment(source, node)
                if segment:
                    matches.append(segment)
    return matches[0] if len(matches) == 1 else None


@lru_cache(maxsize=1)
def python_base_names(node: ast.ClassDef) -> list[str]:
    """The base class names of a class (a generic base `Base[T]` is `Base`)."""
    bases = [base.value if isinstance(base, ast.Subscript) else base for base in node.bases]
    return [base.id if isinstance(base, ast.Name) else base.attr for base in bases if isinstance(base, (ast.Name, ast.Attribute))]


def python_inherited_named_callable(sources, symbol: str, name: str, owner: str | None):
    """`python_named_callable` on the owner, else on its nearest base class that declares it (an inherited method)."""
    found = python_named_callable(sources, symbol, name, owner)
    if found is not None or not owner:
        return found
    graph, seen, pending = _python_project_class_graph(), {owner}, list(_python_project_class_graph().get(owner, []))
    while pending:
        base = pending.pop(0)
        if base in seen:
            continue
        seen.add(base)
        found = python_named_callable(sources, symbol, name, base)
        if found is not None:
            return found
        pending.extend(graph.get(base, []))
    return None


def python_project_class_graph() -> dict[str, list[str]]:
    """Collect class base names across the Python SDK for inherited API methods (a fresh copy: callers extend it)."""
    return {name: list(bases) for name, bases in _python_project_class_graph().items()}


@lru_cache(maxsize=1)
def _python_project_class_graph() -> dict[str, list[str]]:
    graph: dict[str, list[str]] = {}
    for path in (ROOT / "sdks/python/src/ish").rglob("*.py"):
        try:
            tree = ast.parse(path.read_text(errors="ignore"))
        except (OSError, SyntaxError):
            continue
        for node in ast.walk(tree):
            if isinstance(node, ast.ClassDef):
                graph[node.name] = python_base_names(node)
    return graph


@lru_cache(maxsize=128)
def _python_reachability_index(sources: tuple[str, ...]):
    declarations: dict[tuple[str | None, str], list[ast.AST]] = {}
    globals_by_name: dict[str, list[ast.AST]] = {}
    classes: dict[str, list[str]] = {}
    attribute_types: dict[tuple[str, str], str] = {}

    def add(owner: str | None, name: str, node: ast.AST) -> None:
        declarations.setdefault((owner, name), []).append(node)
        if owner is None:
            globals_by_name.setdefault(name, []).append(node)

    def visit_scope(node: ast.AST, owner: str | None = None) -> None:
        for child in ast.iter_child_nodes(node):
            if isinstance(child, ast.ClassDef):
                classes[child.name] = python_base_names(child)
                # a class-level annotation `name: Class` declares the class of an attribute (`self.name`)
                for member in child.body:
                    if (isinstance(member, ast.AnnAssign) and isinstance(member.target, ast.Name)
                            and isinstance(member.annotation, ast.Name)):
                        attribute_types[(child.name, member.target.id)] = member.annotation.id
                visit_scope(child, child.name)
            elif isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                add(owner, child.name, child)
                visit_scope(child, owner)
            elif isinstance(child, (ast.Assign, ast.AnnAssign)) and owner is not None:
                value = child.value
                if isinstance(value, ast.Lambda):
                    targets = child.targets if isinstance(child, ast.Assign) else [child.target]
                    for target in targets:
                        if isinstance(target, ast.Name):
                            add(owner, target.id, value)
                visit_scope(child, owner)
            else:
                visit_scope(child, owner)

    for text in sources:
        try:
            tree = ast.parse(text)
        except SyntaxError:
            continue
        visit_scope(tree)
    return declarations, globals_by_name, classes, attribute_types


def python_operation_reachable(
    source: str | list[str], public_name: str, expected_owner: str | None, operation: str
) -> bool:
    """Check an operation literal in the declared callable or its named local delegates.

    The walk follows `self.method()` calls and unique module-level helper calls in
    the same file. For chained host objects (for example `_require_open().read()`),
    it follows a uniquely named method only when no same-class target exists.
    """
    sources = (source,) if isinstance(source, str) else tuple(source)
    declarations, globals_by_name, classes, attribute_types = _python_reachability_index(sources)
    graph = python_project_class_graph()
    graph.update(classes)
    owner_candidates = [expected_owner]
    if expected_owner is not None:
        owner_candidates.extend(sorted({
            owner for owner, _ in declarations
            if owner is not None and owner != expected_owner
            and python_class_inherits(graph, expected_owner, owner)
        }))
    starts = [
        (owner, node)
        for owner in owner_candidates
        for node in declarations.get((owner, public_name), [])
    ]
    if not starts and expected_owner is None:
        starts = [(None, node) for node in declarations.get((None, public_name), [])]
    if len(starts) != 1:
        return False

    pending: list[tuple[ast.AST, str | None]] = [(starts[0][1], starts[0][0])]
    seen: set[tuple[int, str | None]] = set()
    while pending:
        node, owner = pending.pop()
        key = (id(node), owner)
        if key in seen:
            continue
        seen.add(key)
        pascal_name = "".join(piece[:1].upper() + piece[1:] for piece in re.split(r"[._]", operation) if piece)
        if any(
            (isinstance(part, ast.Constant) and part.value == operation)
            or (isinstance(part, ast.Attribute) and part.attr == pascal_name
                and isinstance(part.value, ast.Name) and part.value.id in {"Op", "_Op"})
            for part in ast.walk(node)
        ):
            return True
        for call in (part for part in ast.walk(node) if isinstance(part, ast.Call)):
            func = call.func
            if isinstance(func, ast.Attribute):
                if isinstance(func.value, ast.Name) and func.value.id == "self":
                    targets = declarations.get((owner, func.attr), [])
                    target_owner = owner
                    if not targets:
                        ancestors: list[str] = []
                        pending_ancestors = list(graph.get(owner, [])) if owner else []
                        seen_ancestors: set[str] = set()
                        while pending_ancestors:
                            ancestor = pending_ancestors.pop()
                            if ancestor in seen_ancestors:
                                continue
                            seen_ancestors.add(ancestor)
                            ancestors.append(ancestor)
                            pending_ancestors.extend(graph.get(ancestor, []))
                        inherited = [
                            (ancestor, candidate)
                            for ancestor in ancestors
                            for candidate in declarations.get((ancestor, func.attr), [])
                        ]
                        if len(inherited) == 1:
                            target_owner, target = inherited[0]
                            pending.append((target, target_owner))
                        continue
                elif (isinstance(func.value, ast.Attribute) and isinstance(func.value.value, ast.Name)
                      and func.value.value.id == "self" and (owner, func.value.attr) in attribute_types):
                    # `self.<attribute>.<method>()` on an attribute whose class the owner declares
                    target_owner = attribute_types[(owner, func.value.attr)]
                    targets = declarations.get((target_owner, func.attr), [])
                else:
                    targets = [
                        candidate
                        for (candidate_owner, candidate_name), nodes in declarations.items()
                        if candidate_name == func.attr
                        for candidate in nodes
                    ]
                    target_owner = None
            elif isinstance(func, ast.Name):
                targets = globals_by_name.get(func.id, [])
                target_owner = None
            else:
                continue
            if len(targets) == 1:
                pending.append((targets[0], target_owner))
    return False


def python_class_inherits(classes: dict[str, list[str]], child: str, parent: str) -> bool:
    pending, visited = list(classes.get(child, [])), set()
    while pending:
        current = pending.pop()
        if current == parent:
            return True
        if current not in visited:
            visited.add(current)
            pending.extend(classes.get(current, []))
    return False


@lru_cache(maxsize=16)
def typescript_callable_bodies(path: str) -> dict[str, list[tuple[str, str, str | None]]]:
    """Parse TypeScript declarations with the SDK's compiler and return headers/bodies."""
    node = shutil.which("node")
    package = ROOT / "sdks/typescript/node_modules/typescript"
    if not node or not package.exists():
        return {}
    script = r'''const fs=require("fs"), path=require("path");
const ts=require(path.join(process.cwd(),"sdks/typescript/node_modules/typescript"));
const filename=process.argv[1], source=fs.readFileSync(filename,"utf8");
const kind=filename.endsWith(".tsx")?ts.ScriptKind.TSX:filename.endsWith(".js")?ts.ScriptKind.JS:ts.ScriptKind.TS;
const sf=ts.createSourceFile(filename,source,ts.ScriptTarget.Latest,true,kind), out=Object.create(null);
function visit(n, owner=null){
  const name=ts.isConstructorDeclaration(n)?"constructor":n.name&&n.name.getText(sf);
  if(name&&n.body&&ts.isBlock(n.body)&&(
      ts.isFunctionDeclaration(n)||ts.isMethodDeclaration(n)||ts.isConstructorDeclaration(n)||
      ts.isGetAccessorDeclaration(n)||ts.isSetAccessorDeclaration(n))){
    const key=name, start=n.getStart(sf), bodyStart=n.body.getStart(sf);
    (out[key]??=[]).push([source.slice(start,bodyStart),n.body.getText(sf),owner]);
  }
  const childOwner=ts.isClassDeclaration(n)||ts.isClassExpression(n)?n.name?.getText(sf)??owner:owner;
  ts.forEachChild(n,child=>visit(child,childOwner));
}
visit(sf); process.stdout.write(JSON.stringify(out));'''
    try:
        result = subprocess.run(
            [node, "-e", script, path], cwd=ROOT, capture_output=True,
            text=True, check=True, timeout=30,
        )
        return json.loads(result.stdout)
    except (OSError, subprocess.SubprocessError, json.JSONDecodeError):
        return {}


def go_callable_bodies(path: Path) -> list[tuple[str, str, str | None]]:
    """Extract Go function/method bodies for bounded source call-path checks."""
    text = source_text(path)
    found: list[tuple[str, str, str | None]] = []
    pattern = re.compile(r"(?m)^func\s+(?:\(([^\n]*?)\)\s*)?([A-Za-z_]\w*)\s*\(")
    for match in pattern.finditer(text):
        name = match.group(2)
        receiver = match.group(1) or ""
        owner_match = re.search(r"(?:\*\s*)?([A-Za-z_]\w*)\s*$", receiver)
        owner = owner_match.group(1) if owner_match else None
        opening = text.find("(", match.start(), match.end())
        depth = 0
        closing = -1
        for pos in range(opening, len(text)):
            if text[pos] == "(":
                depth += 1
            elif text[pos] == ")":
                depth -= 1
                if depth == 0:
                    closing = pos
                    break
        if closing < 0:
            continue
        brace = text.find("{", closing + 1)
        semicolon = text.find(";", closing + 1)
        if brace < 0 or (semicolon >= 0 and semicolon < brace):
            continue
        nesting = 0
        for pos in range(brace, len(text)):
            if text[pos] == "{":
                nesting += 1
            elif text[pos] == "}":
                nesting -= 1
                if nesting == 0:
                    found.append((name, text[brace:pos + 1], owner))
                    break
    return found


@lru_cache(maxsize=8)
def go_ts_callable_index(sdk: str) -> dict[str, list[tuple[str, str, str | None, str]]]:
    """Index current Go/TypeScript method bodies without trusting audit excerpts."""
    indexed: dict[str, list[tuple[str, str, str | None, str]]] = {}
    for path in source_files(ROOT / "sdks" / sdk):
        if any(part.lower() in {"test", "tests", "node_modules", "target", "dist"} for part in path.parts):
            continue
        if sdk == "go":
            for name, body, owner in go_callable_bodies(path):
                indexed.setdefault(name, []).append((body, owner or "", path.relative_to(ROOT).as_posix()))
        else:
            for name, declarations in typescript_callable_bodies(str(path)).items():
                for header, body, owner in declarations:
                    indexed.setdefault(name, []).append((body, owner or "", path.relative_to(ROOT).as_posix()))
    return indexed



def names_operation(text: str, operation: str) -> bool:
    """True when ``text`` names an ABI operation by quoted literal or generated constant.

    Migrated SDKs (see check_sdk_ops_generated.py) reference operations through a
    generated ``Op<PascalName>`` constant instead of spelling the operation string.
    """
    if f'"{operation}"' in text or f"`{operation}`" in text:
        return True
    name = "".join(part[:1].upper() + part[1:] for part in re.split(r"[._]", operation) if part)
    return re.search(rf"\b(?:op|Ops\.|Op\.){name}\b", text) is not None



def operations_named(text: str, prefix: str) -> list[str]:
    """ABI operations with ``prefix`` that ``text`` names by literal or generated constant."""
    manifest = json.loads(MANIFEST.read_text())["operations"]
    return [op for op in manifest if op.startswith(prefix) and names_operation(text, op)]


def trace_go_ts_operation(
    sdk: str, body: str, owner: str | None, source: str, symbol: str, operation: str,
    max_depth: int = 8,
) -> list[dict[str, str]] | None:
    """Follow named helpers from a Go/TS declaration to the mapped Rust op.

    This intentionally permits ambiguous receiver types only when a current
    callable body is actually linked by name. Each returned node is later
    checked against the current source text, so stale/colliding excerpts fail.
    """
    indexed = go_ts_callable_index(sdk)
    start = {"source": source, "symbol": symbol}
    queue: list[tuple[str, str, str | None, list[dict[str, str]]]] = [(body, source, owner, [start])]
    visited: set[tuple[str, str, str | None]] = set()
    skip = {
        "if", "for", "switch", "select", "catch", "function", "return", "map", "filter",
        "reduce", "Promise", "String", "Number", "Boolean", "Object", "Array", "Error",
        "Set", "Map", "JSON", "Math", "Date", "fmt", "make", "append", "len", "panic",
        "defer", "go", "new", "throw", "typeof", "require", "import", "as", "await",
    }
    while queue:
        current, current_source, current_owner, chain = queue.pop(0)
        if names_operation(current, operation):
            return chain
        if len(chain) >= max_depth:
            continue
        refs: list[tuple[str, bool]] = []
        for match in re.finditer(
            r"(?:(?P<receiver>(?:this|self|[A-Za-z_$][\w$]*)(?:\s*\.\s*[A-Za-z_$][\w$]*)*)\s*\.\s*)?(?P<name>[A-Za-z_$][\w$]*)(?:\s*<[^>]*>)?\s*\(",
            current,
        ):
            name = match.group("name")
            if name not in skip:
                receiver = match.group("receiver") or ""
                refs.append((name, receiver in {"this", "self"}))
        for name, same_instance in dict.fromkeys(refs):
            for candidate, candidate_owner, candidate_source in indexed.get(name, []):
                if same_instance and current_owner and candidate_owner and candidate_owner != current_owner:
                    continue
                key = (candidate_source, name, candidate_owner)
                if key in visited:
                    continue
                visited.add(key)
                queue.append((candidate, candidate_source, candidate_owner,
                              [*chain, {"source": candidate_source, "symbol": name}]))
    return None



TS_NATIVE_BINDING = ROOT / "sdks/typescript/src/generated/native.ts"
# Generated binding functions the TypeScript Agent and IshClient use for agent runs, and the C ABI entry each must name.
TS_AGENT_BINDINGS = (
    "runAgentJson", "runAgentJsonWithCallbacks", "runAgentJsonWithModelCallback",
    "streamAgentJson", "streamAgentJsonWithCallbacks", "streamAgentJsonWithModelCallback",
    "streamAgentSyncJson", "streamAgentSyncCancelableJson",
)


def typescript_binding_entry(native: str, export: str) -> str | None:
    """The C ABI entry point the generated TypeScript binding function `export` calls (None when it names none)."""
    body = (named_brace_body(native, "export const nativeAddon") or native) + ";"  # the last member ends at "\n};"
    match = re.search(rf"\b{export}:\s*\([^)]*\)\s*=>(?P<body>.*?)(?:,\n  [a-zA-Z]+:|\n}};)", body, flags=re.S)
    if not match:
        return None
    entry = re.search(r"ENTRIES\.(\w+)", match.group("body"))
    if not entry:
        return None
    proto = re.search(rf"\b{entry.group(1)}:\s*{{ proto: \"void \*(ish_ffi_\w+)\(", native)
    return proto.group(1) if proto else None


def typescript_binding_reaches_agent_entry(native: str, c_api: str, export: str) -> bool:
    """The generated binding marshals `export` to a completion agent entry that Rust implements with run_agent."""
    entry = typescript_binding_entry(native, export)
    if entry not in {"ish_ffi_agent_run_completion_v2", "ish_ffi_agent_stream_completion_v2"}:
        return False
    declared = f'pub unsafe extern "C" fn {entry}('
    return declared in c_api and "ffi_agent_completion_v2(" in c_api and "run_agent(" in c_api


def typescript_runs_agent_pump(item: dict, bodies: list) -> bool:
    """A TypeScript blocking agent call: its body runs the glue runSync, which calls the generated runAgentSync binding,
    whose C ABI entry is the Rust agent completion entry point (run through the Rust pump)."""
    if item.get("sdk") != "typescript" or not any(
        "runSync(loadNativeAgentAddon()," in (entry.get("body_excerpt") or "") for entry in bodies
    ):
        return False
    glue_text = source_text(ROOT / "sdks/typescript/src/glue/agent.ts")
    start = glue_text.find("export function runSync(")
    glue = glue_text[start:glue_text.find("\n}\n", start)] if start >= 0 else None
    return bool(glue and "addon.runAgentSync(" in glue and typescript_binding_reaches_agent_entry(
        source_text(TS_NATIVE_BINDING), source_text(ROOT / "crates/ish-core/src/ffi/c_api.rs"), "runAgentSync"))


# AgentCall form -> (the glue call its body makes, that glue function, the generated binding the glue function calls).
# The pull forms open a Rust agent stream (agent.stream.open) and start the run on it through AgentCall.onStream, which
# plans the run (this.prepare()) with the stream handle; the push forms hand their consumer to the run (on_event, Rust's
# __ish_event requests); the SSE forms map Rust's server.stream_record over another verified form.
TS_AGENT_CALL_FORMS = {
    "run": ("runSync(loadNativeAgentAddon(), this.prepare(),", "runSync", "runAgentSync"),
    "runAsync": ("runAsync(loadNativeAgentAddon(), this.prepare(),", "runAsync", "runAgentAsync"),
    "streamTo": ("runSync(loadNativeAgentAddon(), this.prepare(), { ...this.options, on_event: onEvent }", "runSync", "runAgentSync"),
    "streamToAsync": ("runAsync(loadNativeAgentAddon(), this.prepare(), { ...this.options, on_event: onEvent }", "runAsync", "runAgentAsync"),
}
TS_AGENT_CALL_STARTED = {"stream": ("pumpStream(loadNativeAgentAddon(), this.onStream(stream),", "pumpStream", "streamAgentEvents"),
                         "streamAsync": ("runAsync(loadNativeAgentAddon(), this.onStream(stream),", "runAsync", "runAgentAsync")}
TS_AGENT_CALL_SSE = {"streamSse": "openSseStream(this.stream(token))", "streamSseAsync": "openAsyncSseStream(this.streamAsync(signal))",
                     "streamSseTo": "this.streamTo((event) => onFrame(sseRecord(event))",
                     "streamSseToAsync": "this.streamToAsync((event) => onFrame(sseRecord(event))"}
TS_AGENT_CALL_FACTORIES = {"IshClient": ("agentCall", "new AgentCall(() => composeAgentRequest(request),"),
                           # A Runner form runs the AgentCall of its own request (and records its result: finish/track).
                           "Runner": ("call", "new AgentCall(() => composeAgentRequest(request),")}
TS_AGENT_CALL_RESULT_HOOKS = {"Runner": ("finish", "track")}
# An Agent form is `return this.client.<form>(this.forPrompt(prompt), ...)`: the IshClient call of the same name.
TS_AGENT_DELEGATION = re.compile(r"\{\s*return this\.client\.(\w+)\(this\.forPrompt\(prompt\)[^;]*;\s*\}", re.S)


# A TypeScript blocking pull stream steps the Rust pump of its run: AgentStream.next takes one item of the pump that
# AgentCall.stream starts (the glue pumpStream over the generated streamAgentEvents binding, whose C ABI entry is the
# Rust agent completion entry point), and Rust's ish_ffi_pump_next makes each event it hands over the stream's current
# one, as agent.stream.advance does. SseStream.next and both iterators step through AgentStream.next.
TS_STREAM_PUMP_STEPS = {
    ("AgentStream", "next"): "return this.pump.next().done !== true;",
    ("SseStream", "next"): "return this.events.next();",
    ("AgentStream", "[Symbol.iterator]"): "while (this.next()) yield this.event();",
    ("SseStream", "[Symbol.iterator]"): "while (this.next()) yield this.frame();",
}


def typescript_stream_pump_step(item: dict, bodies: list[str], cap: str | None) -> bool:
    """A TypeScript blocking stream member mapped to agent.stream.advance that steps the run's Rust pump (see above)."""
    step = TS_STREAM_PUMP_STEPS.get((item.get("type"), item.get("name")))
    if item.get("sdk") != "typescript" or cap != "agent.stream.advance" or step is None or not any(step in (body or "") for body in bodies):
        return False
    index = source_text(ROOT / "sdks/typescript/src/index.ts")
    methods = typescript_callable_bodies(str(ROOT / "sdks/typescript/src/index.ts"))
    streams = [body for _h, body, owner in methods.get("stream", []) if owner == "AgentCall"]
    glue = [body for _h, body, _o in typescript_callable_bodies(str(ROOT / "sdks/typescript/src/glue/agent.ts")).get("pumpStream", [])]
    pump = rust_free_function_body(source_text(ROOT / "crates/ish-core/src/ffi/pump.rs"), "ish_ffi_pump_next") or ""
    return bool(
        "openAgentStream = (stream, pump) => new AgentStream(stream, pump);" in index
        and len(streams) == 1
        and "openAgentStream(stream, pumpStream(loadNativeAgentAddon(), this.onStream(stream)," in streams[0]
        and names_operation(streams[0], "agent.stream.open")
        and len(glue) == 1 and "addon.streamAgentEvents(" in glue[0]
        and typescript_binding_reaches_agent_entry(source_text(TS_NATIVE_BINDING), source_text(ROOT / C_ABI_ENTRY_SOURCE), "streamAgentEvents")
        and "stream::take_current(" in pump
    )


def typescript_agent_call_form(item: dict, bodies: list[str]) -> bool:
    """A TypeScript Agent/IshClient agent call: its body is one `return this.<factory>(...).<form>(...)`, the factory builds
    the AgentCall, and that AgentCall form runs a glue function whose generated binding is the Rust agent completion
    entry point (the SSE forms map Rust's server.stream_record over another such form)."""
    owner = item.get("type")
    if item.get("sdk") != "typescript" or owner not in ("Agent", "Runner", *TS_AGENT_CALL_FACTORIES):
        return False
    index = str(ROOT / "sdks/typescript/src/index.ts")
    methods = typescript_callable_bodies(index)

    def factory_builds_call(cls: str) -> bool:
        factory, construction = TS_AGENT_CALL_FACTORIES[cls]
        found = [body for _h, body, current in methods.get(factory, []) if current == cls]
        return len(found) == 1 and construction in found[0]

    if not factory_builds_call("IshClient") or (owner != "Agent" and not factory_builds_call(owner)):
        return False
    factory = TS_AGENT_CALL_FACTORIES["IshClient"][0]
    native, c_api = source_text(TS_NATIVE_BINDING), source_text(ROOT / C_ABI_ENTRY_SOURCE)
    glue = typescript_callable_bodies(str(ROOT / "sdks/typescript/src/glue/agent.ts"))

    def agent_call(form: str) -> str | None:
        found = [body for _h, body, current in methods.get(form, []) if current == "AgentCall"]
        return found[0] if len(found) == 1 else None

    def runs_rust(form: str, depth: int = 0) -> bool:
        body = agent_call(form)
        if body is None or depth > 1:
            return False
        if form in TS_AGENT_CALL_SSE:
            return TS_AGENT_CALL_SSE[form] in body and runs_rust(
                {"streamSse": "stream", "streamSseAsync": "streamAsync", "streamSseTo": "streamTo",
                 "streamSseToAsync": "streamToAsync"}[form], depth + 1)
        if form in TS_AGENT_CALL_STARTED:
            on_stream = agent_call("onStream")
            call, function, binding = TS_AGENT_CALL_STARTED[form]
            return bool(call in body and names_operation(body, "agent.stream.open") and on_stream is not None
                        and "this.prepare()" in on_stream and "stream_handle: stream" in on_stream and glue_reaches(function, binding))
        call, function, binding = TS_AGENT_CALL_FORMS.get(form, (None, None, None))
        return bool(call and call in body and glue_reaches(function, binding))

    def glue_reaches(function: str, binding: str) -> bool:
        found = [body for _h, body, _o in glue.get(function, [])]
        return len(found) == 1 and f"addon.{binding}(" in found[0] and typescript_binding_reaches_agent_entry(native, c_api, binding)

    pattern = re.compile(rf"\{{\s*return this\.{factory}\([^;]*?\)\.(\w+)\([^;]*\);\s*\}}", re.S)

    def client_form_runs_rust(name: str) -> bool:
        found = [body for _h, body, current in methods.get(name, []) if current == "IshClient"]
        match = pattern.fullmatch((found[0] or "").strip()) if len(found) == 1 else None
        return bool(match and runs_rust(match.group(1)))

    for body in bodies:
        text = (body or "").strip()
        if owner == "Agent":
            delegated = TS_AGENT_DELEGATION.fullmatch(text)
            if delegated and client_form_runs_rust(delegated.group(1)):
                return True
            continue
        if owner in TS_AGENT_CALL_RESULT_HOOKS:
            hooks = "|".join(TS_AGENT_CALL_RESULT_HOOKS[owner])
            own = re.compile(rf"\{{\s*return (?:this\.(?:{hooks})\()?this\.{TS_AGENT_CALL_FACTORIES[owner][0]}\(request\)\.(\w+)\(\w*\)\)?;\s*\}}", re.S)
            match = own.fullmatch(text)
            hooks_record = all(
                len(found := [b for _h, b, current in methods.get(hook, []) if current == owner]) == 1
                and ("this.currentHistory = " in found[0] or "this.finish(" in found[0])
                for hook in TS_AGENT_CALL_RESULT_HOOKS[owner]
            )
            if match and hooks_record and runs_rust(match.group(1)):
                return True
            continue
        match = pattern.fullmatch(text)
        if match and runs_rust(match.group(1)):
            return True
    return False


# ---- Python C ABI binding evidence -------------------------------------------
#
# The Python SDK reaches Rust only through the C ABI. Every native symbol the
# hand-written Python layer calls (`_ish_core.NativeX`, `_ish_core.*_py`) is
# defined in the GENERATED module below; its body names each ABI operation
# through the generated `Op.<Pascal>` constants, or runs a completion entry
# point through `_kernel.run`/`arun`/`retain`. The evidence below verifies the
# exact generated definition (function, or class + method, found with `ast`),
# and refuses a module that lost its generator banner so hand-written code
# cannot satisfy it.

PYTHON_GENERATED_CORE = "sdks/python/src/ish/_ish_core.py"
PYTHON_OPS_SOURCE = "sdks/python/src/ish/_ops_gen.py"
C_ABI_HEADER = "sdks/c/include/ish.h"
C_ABI_ENTRY_SOURCE = "crates/ish-core/src/ffi/c_api.rs"
PYTHON_GENERATED_BANNER = "# Code generated by sdks/generator/generate.py; DO NOT EDIT."
KERNEL_COMPLETION_CALLS = frozenset({"run", "arun", "retain"})
KERNEL_GENERIC_CALLS = frozenset({"call", "call_json"})


@lru_cache(maxsize=None)
def python_op_constants() -> dict[str, str]:
    """`Op.<Pascal>` -> operation name, from the generated `_ops_gen.py`."""
    try:
        tree = ast.parse(source_text(ROOT / PYTHON_OPS_SOURCE))
    except SyntaxError:
        return {}
    constants: dict[str, str] = {}
    for node in tree.body:
        if isinstance(node, ast.ClassDef) and node.name == "Op":
            for statement in node.body:
                if (
                    isinstance(statement, ast.Assign)
                    and len(statement.targets) == 1
                    and isinstance(statement.targets[0], ast.Name)
                    and isinstance(statement.value, ast.Constant)
                    and isinstance(statement.value.value, str)
                ):
                    constants[statement.targets[0].id] = statement.value.value
    return constants


def python_op_constant_name(operation: str) -> str:
    """The `Op.<Pascal>` spelling of an operation (for error messages)."""
    names = [name for name, value in python_op_constants().items() if value == operation]
    return f"Op.{names[0]}" if names else f"Op.<{operation}>"


@lru_cache(maxsize=None)
def generated_python_core() -> dict:
    """Index the generated `_ish_core.py`: banner, module functions, class methods."""
    text = source_text(ROOT / PYTHON_GENERATED_CORE)
    index: dict = {"banner": text.splitlines()[:1] == [PYTHON_GENERATED_BANNER], "functions": {}, "classes": {}, "bases": {}, "constants": {}}
    try:
        tree = ast.parse(text)
    except SyntaxError:
        index["banner"] = False
        return index
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            index["functions"][node.name] = node
        elif isinstance(node, ast.ClassDef):
            index["classes"][node.name] = {
                child.name: child for child in node.body
                if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef))
            }
            # The generated bases a class inherits methods from, and its `NAME = Op.Pascal` class constants (the
            # operation an inherited method names through `self.NAME`, as _Handle.close does with _CLOSE).
            index["bases"][node.name] = [base.id for base in node.bases if isinstance(base, ast.Name)]
            index["constants"][node.name] = {
                target.id: child.value.attr
                for child in node.body if isinstance(child, ast.Assign)
                and isinstance(child.value, ast.Attribute) and isinstance(child.value.value, ast.Name)
                and child.value.value.id == "Op"
                for target in child.targets if isinstance(target, ast.Name)
            }
    return index


def generated_python_mro(owner: str) -> list[str]:
    """`owner` and the generated classes it inherits from, nearest first (single inheritance in _ish_core.py)."""
    core, chain = generated_python_core(), []
    while owner in core["classes"] and owner not in chain:
        chain.append(owner)
        bases = [base for base in core["bases"].get(owner, []) if base in core["classes"]]
        owner = bases[0] if len(bases) == 1 else ""
    return chain


def generated_python_class_op(owner: str, name: str) -> str | None:
    """The `Op` constant (Pascal name) the class constant `name` of `owner` resolves to, looked up along its bases."""
    core = generated_python_core()
    for cls in generated_python_mro(owner):
        if name in core["constants"].get(cls, {}):
            return core["constants"][cls][name]
    return None


def generated_python_def(symbol: str):
    """The exact generated definition `function` or `Class.method`, else None."""
    core = generated_python_core()
    if not isinstance(symbol, str) or not symbol:
        return None
    if "." in symbol:
        owner, method = symbol.split(".", 1)
        for cls in generated_python_mro(owner):  # an inherited method is the base class's definition
            if method in core["classes"][cls]:
                return core["classes"][cls][method]
        return None
    return core["functions"].get(symbol)


def generated_python_c_abi_reach(symbol: str) -> dict:
    """What one generated definition does at the C ABI boundary.

    `operations`: operations it names through `Op.<Pascal>`; `entry_points`:
    `ish_ffi_*` entry names it passes as call arguments; `completion`: it calls
    `_kernel.run`/`arun`/`retain`; `generic`: it forwards one of its own
    parameters as the operation of `_kernel.call`/`call_json`; `calls`: the
    generated helpers it invokes (`name`, or `Class.method` via self/cls).
    """
    node = generated_python_def(symbol)
    reach = {"operations": set(), "unknown_ops": set(), "entry_points": set(), "completion": False, "generic": False, "calls": set()}
    if node is None:
        return reach
    owner = symbol.split(".", 1)[0] if "." in symbol else None
    constants = python_op_constants()
    parameters = {arg.arg for arg in [*node.args.posonlyargs, *node.args.args, *node.args.kwonlyargs]}
    for child in ast.walk(node):
        if isinstance(child, ast.Attribute) and isinstance(child.value, ast.Name) and child.value.id == "Op":
            if child.attr in constants:
                reach["operations"].add(constants[child.attr])
            else:
                reach["unknown_ops"].add(child.attr)
        # `self.NAME` where NAME is a class constant `Op.Pascal` of the symbol's class or a generated base.
        if (owner and isinstance(child, ast.Attribute) and isinstance(child.value, ast.Name)
                and child.value.id == "self" and (pascal := generated_python_class_op(owner, child.attr))):
            if pascal in constants:
                reach["operations"].add(constants[pascal])
            else:
                reach["unknown_ops"].add(pascal)
        if not isinstance(child, ast.Call):
            continue
        function = child.func
        # `contextvars.Context.run(_kernel.run, entry, ...)`: the kernel completion call made in a copied context.
        if (isinstance(function, ast.Attribute) and function.attr == "run" and child.args
                and isinstance(child.args[0], ast.Attribute) and isinstance(child.args[0].value, ast.Name)
                and child.args[0].value.id == "_kernel" and child.args[0].attr in KERNEL_COMPLETION_CALLS):
            reach["completion"] = True
        for argument in child.args:
            if isinstance(argument, ast.Constant) and isinstance(argument.value, str) and re.fullmatch(r"ish_ffi_\w+", argument.value):
                reach["entry_points"].add(argument.value)
        if isinstance(function, ast.Attribute) and isinstance(function.value, ast.Name):
            if function.value.id == "_kernel" and function.attr in KERNEL_COMPLETION_CALLS:
                reach["completion"] = True
            elif (
                function.value.id == "_kernel"
                and function.attr in KERNEL_GENERIC_CALLS
                and child.args
                and isinstance(child.args[0], ast.Name)
                and child.args[0].id in parameters
            ):
                reach["generic"] = True
            elif function.value.id in {"self", "cls"} and owner:
                reach["calls"].add(f"{owner}.{function.attr}")
            elif function.value.id in generated_python_core()["classes"]:
                reach["calls"].add(f"{function.value.id}.{function.attr}")
        elif isinstance(function, ast.Name):
            reach["calls"].add(function.id)
    return reach


def generated_c_abi_binding_record(symbol: str) -> dict:
    """Evidence record for a generated definition: what it reaches, following one helper hop if it names nothing itself.

    Used by generate_source_ownership_map.py; check_call_path_records re-verifies
    every recorded field against the current generated source.
    """
    record: dict = {"source": PYTHON_GENERATED_CORE, "symbol": symbol}
    reach = generated_python_c_abi_reach(symbol)
    helpers: list[str] = []
    if not (reach["operations"] or (reach["entry_points"] and reach["completion"]) or reach["generic"]):
        for helper in sorted(reach["calls"]):
            if generated_python_def(helper) is None:
                continue
            hop = generated_python_c_abi_reach(helper)
            if hop["operations"] or (hop["completion"] and (reach["entry_points"] | hop["entry_points"])):
                helpers = [helper]
                reach = {
                    **hop,
                    "entry_points": reach["entry_points"] | hop["entry_points"],
                }
                break
    if helpers:
        record["helpers"] = helpers
    if reach["operations"]:
        record["operations"] = sorted(reach["operations"])
    if reach["completion"] and reach["entry_points"]:
        record["entry_points"] = sorted(reach["entry_points"])
    if not reach["operations"] and not record.get("entry_points") and reach["generic"]:
        record["generic_operation"] = True
    return record


def rust_entry_point_exported(entry: str) -> bool:
    """A C ABI entry point is declared in the public header and exported by Rust."""
    header = source_text(ROOT / C_ABI_HEADER)
    rust = source_text(ROOT / C_ABI_ENTRY_SOURCE)
    return bool(
        re.search(rf"\b{re.escape(entry)}\s*\(", header)
        and re.search(rf"#\[no_mangle\]\s*pub\s+(?:unsafe\s+)?extern\s+\"C\"\s+fn\s+{re.escape(entry)}\s*\(", rust)
    )


def verify_generated_c_abi_binding(label: str, binding: object, operations: set[str]) -> list[str]:
    """Verify one generated `_ish_core` definition reaches the recorded C ABI targets.

    The record names the definition (`function` or `Class.method`), an optional
    chain of generated helpers it delegates to (each must be invoked by its
    predecessor), and what it reaches: `operations` (each named via
    `Op.<Pascal>` in the chain and present in the ABI manifest),
    `entry_points` (completion entry points passed in the chain to
    `_kernel.run`/`arun`/`retain`, declared in ish.h and exported by Rust), or
    `generic_operation` (the raw invoke forwarding its caller's operation).
    """
    if not isinstance(binding, dict):
        return [f"{label}: Python evidence has no generated C ABI binding record"]
    errors: list[str] = []
    if binding.get("source") != PYTHON_GENERATED_CORE:
        errors.append(f"{label}: C ABI binding source must be the generated {PYTHON_GENERATED_CORE}, not {binding.get('source')!r}")
        return errors
    if not generated_python_core()["banner"]:
        errors.append(
            f"{label}: {PYTHON_GENERATED_CORE} lacks its generator banner {PYTHON_GENERATED_BANNER!r}; "
            "hand-written code cannot stand in for the generated C ABI binding"
        )
        return errors
    symbol = binding.get("symbol")
    if generated_python_def(symbol) is None:
        errors.append(f"{label}: generated C ABI binding {symbol!r} is absent from {PYTHON_GENERATED_CORE}")
        return errors
    reach = generated_python_c_abi_reach(symbol)
    named_ops = set(reach["operations"])
    entries = set(reach["entry_points"])
    completion, generic = reach["completion"], reach["generic"]
    unknown = set(reach["unknown_ops"])
    previous, previous_calls = symbol, reach["calls"]
    for helper in binding.get("helpers") or []:
        if helper not in previous_calls:
            errors.append(f"{label}: generated helper hop {helper!r} is not invoked by {previous!r}")
            return errors
        if generated_python_def(helper) is None:
            errors.append(f"{label}: generated helper {helper!r} is absent from {PYTHON_GENERATED_CORE}")
            return errors
        hop = generated_python_c_abi_reach(helper)
        named_ops |= hop["operations"]
        entries |= hop["entry_points"]
        unknown |= hop["unknown_ops"]
        completion = completion or hop["completion"]
        generic = generic or hop["generic"]
        previous, previous_calls = helper, hop["calls"]
    if unknown:
        errors.append(f"{label}: generated binding {symbol!r} names unknown operation constants {sorted('Op.' + name for name in unknown)}")
    recorded_ops = binding.get("operations") or []
    recorded_entries = binding.get("entry_points") or []
    recorded_generic = binding.get("generic_operation") is True
    if not recorded_ops and not recorded_entries and not recorded_generic:
        errors.append(f"{label}: generated binding {symbol!r} records no C ABI operation or entry point")
    for operation in recorded_ops:
        if operation not in operations:
            errors.append(f"{label}: recorded C ABI operation {operation!r} is absent from the ABI manifest")
        elif operation not in named_ops:
            errors.append(
                f"{label}: generated binding {symbol!r} does not name the recorded operation "
                f"{operation!r} ({python_op_constant_name(operation)})"
            )
    for entry in recorded_entries:
        if entry not in entries or not completion:
            errors.append(f"{label}: generated binding {symbol!r} does not run the recorded completion entry point {entry!r} through _kernel")
        elif not rust_entry_point_exported(entry):
            errors.append(f"{label}: completion entry point {entry!r} is not declared in {C_ABI_HEADER} and exported by {C_ABI_ENTRY_SOURCE}")
    if recorded_generic and not generic:
        errors.append(f"{label}: generated binding {symbol!r} does not forward its operation parameter to _kernel.call/call_json")
    return errors


def verify_rust_call_chain(label: str, chain: list[tuple[str, str]], core_calls: list[str]) -> list[str]:
    """Each Rust function in `chain` calls the next; the last makes every core call."""
    errors: list[str] = []
    bodies = []
    for source, function in chain:
        body = rust_free_function_body(source_text(ROOT / source), function)
        if body is None:
            errors.append(f"{label}: Rust function {function!r} is absent (or ambiguous) in {source}")
            return errors
        bodies.append(body)
    for (_, function), body, (_, callee) in zip(chain, bodies, chain[1:]):
        if not re.search(rf"\b{re.escape(callee)}\s*\(", body):
            errors.append(f"{label}: Rust function {function!r} does not call {callee!r}")
    for core_call in core_calls:
        parts = re.split(r"::|\.", core_call)
        pattern = (
            rf"\b{re.escape(parts[-2])}\s*::\s*{re.escape(parts[-1])}\s*\(" if "::" in core_call and len(parts) >= 2
            else rf"\b{re.escape(parts[-1])}\s*\("
        )
        if not re.search(pattern, bodies[-1]):
            errors.append(f"{label}: Rust function {chain[-1][1]!r} does not make core call {core_call!r}")
    return errors


def python_reexports_generated_class(source: str, public_name: str, generated_name: str) -> bool:
    """`public_name = _ish_core.generated_name` (also inside tuple assignments) at module level."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return False
    for node in tree.body:
        if not isinstance(node, ast.Assign):
            continue
        for target in node.targets:
            targets = target.elts if isinstance(target, ast.Tuple) else [target]
            values = node.value.elts if isinstance(node.value, (ast.Tuple, ast.List)) else [node.value]
            if len(targets) != len(values):
                continue
            for name, value in zip(targets, values):
                if (
                    isinstance(name, ast.Name) and name.id == public_name
                    and isinstance(value, ast.Attribute) and value.attr == generated_name
                    and isinstance(value.value, ast.Name) and value.value.id == "_ish_core"
                ):
                    return True
    return False


# Public declarations whose Rust path is a completion entry point rather than a
# named operation: the C entry point, its Rust call chain, and the shared-core
# calls the chain must end in.
PYTHON_COMPLETION_PATHS = {
    "ish.primitives.agent.Agent.run": {
        "bindings": [("NativeRunner.run_sync", ["NativeRunner._execute"], "ish_ffi_agent_run_completion_v2")],
        "rust_chain": [
            (C_ABI_ENTRY_SOURCE, "ish_ffi_agent_run_completion_v2"),
            (C_ABI_ENTRY_SOURCE, "ffi_agent_completion_v2"),
            (C_ABI_ENTRY_SOURCE, "agent_run_response"),
            ("crates/ish-core/src/ffi.rs", "run_agent"),
        ],
        "core_calls": ["CoreRunner::with_config", "run_with_history_events_typed"],
    },
}



# ---- Python agent call forms and host-callback entry calls --------------------

PY_AGENT_SOURCE = "sdks/python/src/ish/primitives/agent.py"
PY_RUNNER_SOURCE = "sdks/python/src/ish/primitives/runner.py"
PY_CLIENT_SOURCE = "sdks/python/src/ish/client.py"
# Runner method -> the generated NativeRunner method its body runs on the NativeRunner _prepare_run builds (the push
# stream forms run run_sync with the consumer as the run's on_event, Rust's __ish_event requests).
PY_RUNNER_NATIVE = {"run": "run_sync", "run_async": "run_sync", "stream": "_stream", "stream_async": "_stream",
                    "_stream_to": "run_sync", "_stream_to_async": "run_sync"}
# Mapped capability -> the C ABI completion entry points that implement it.
PY_ENTRY_CAPABILITIES = {
    "workflow-graph-validation": {"ish_ffi_workflow_graph_run_completion", "ish_ffi_workflow_sequence_run_completion"},
    "workflows-checkpoints-approval-resume": {"ish_ffi_workflow_callback_step_run_completion"},
    "persistence-adapters": {"ish_ffi_transactional_side_effect_run_completion"},
}


def python_method_node(source: str, owner: str | None, name: str):
    """The unique `owner.name` method (or module function when owner is None) of a Python source file."""
    try:
        tree = ast.parse(source_text(ROOT / source))
    except SyntaxError:
        return None
    scopes = [node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == owner] if owner else [tree]
    found = [node for scope in scopes for node in scope.body
             if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name == name]
    return found[0] if len(found) == 1 else None


def _python_statements(node) -> list:
    """A function's statements without its docstring."""
    body = list(node.body)
    if body and isinstance(body[0], ast.Expr) and isinstance(body[0].value, ast.Constant) and isinstance(body[0].value.value, str):
        body = body[1:]
    return body


def _self_calls(node, receiver: str) -> list:
    """The calls `<receiver>.<name>(...)` in node, receiver being `self` or `self.runner`."""
    return [child for child in ast.walk(node) if isinstance(child, ast.Call) and isinstance(child.func, ast.Attribute)
            and ast.unparse(child.func.value) == receiver]


def python_agent_form_chain(name: str, depth: int = 0) -> tuple[str, str] | None:
    """_HostAgent.<name> -> (the Runner method it runs, the generated NativeRunner method that runs), when its body
    makes exactly one `self.runner.<method>(...)` call, or calls exactly one other public _HostAgent form that does."""
    node = python_method_node(PY_AGENT_SOURCE, "_HostAgent", name)
    if node is None or depth > 2:
        return None
    runner_calls = _self_calls(node, "self.runner")
    if len(runner_calls) == 1:
        call = runner_calls[0]
        method = call.func.attr
        if method not in PY_RUNNER_NATIVE:
            return None
        # The policy is the runner call's policy_engine, or the policy_engine field of the RunnerRunRequest it runs.
        request = call.args[0] if call.args else None
        request_keywords = (
            request.keywords if isinstance(request, ast.Call) and isinstance(request.func, ast.Name)
            and request.func.id == "RunnerRunRequest" else []
        )
        policy = [keyword for keyword in [*call.keywords, *request_keywords] if keyword.arg == "policy_engine"]
        if "policy" in name and not (len(policy) == 1 and ast.unparse(policy[0].value) == "policy"):
            return None
        return method, PY_RUNNER_NATIVE[method]
    if runner_calls:
        return None
    # Otherwise it runs exactly one other public _HostAgent form (drained, or framed as server-sent events).
    forms = [call.func.attr for call in _self_calls(node, "self") if not call.func.attr.startswith("_")]
    return python_agent_form_chain(forms[0], depth + 1) if len(forms) == 1 else None


def _verify_python_client_agent_form(label: str, name: str) -> list[str]:
    """IshClient.<name> -> AgentRequest(request)._run("<name>", ...) -> _HostAgent.<name>."""
    node = python_method_node(PY_CLIENT_SOURCE, "IshClient", name)
    statements = _python_statements(node) if node is not None else []
    refusal = f"_ish_core._refuse_on_loop('IshClient.{name}')"
    if statements and ast.unparse(statements[0]) == refusal:
        statements = statements[1:]
    only = statements[0] if len(statements) == 1 else None
    value = only.value if isinstance(only, (ast.Return, ast.Expr)) else None
    value = value.value if isinstance(value, (ast.Await, ast.YieldFrom)) else value
    if (isinstance(only, ast.AsyncFor) and len(only.body) == 1 and not only.orelse
            and ast.unparse(only.body[0]) == f"yield {ast.unparse(only.target)}"):
        value = only.iter
    delegated = (isinstance(value, ast.Call) and isinstance(value.func, ast.Attribute) and value.func.attr == "_run"
                 and ast.unparse(value.func.value) == "AgentRequest(request)" and value.args
                 and isinstance(value.args[0], ast.Constant) and value.args[0].value == name)
    runner = python_method_node(PY_CLIENT_SOURCE, "AgentRequest", "_run")
    host = python_method_node(PY_CLIENT_SOURCE, "AgentRequest", "_host")
    runner_text = ast.unparse(runner) if runner is not None else ""
    host_text = ast.unparse(host) if host is not None else ""
    if (not delegated or "getattr(agent, form)(" not in runner_text
            or "self._host()" not in runner_text or "_HostAgent(" not in host_text):
        return [f"{label}: IshClient form does not run _HostAgent.{name} through AgentRequest._run"]
    return []


def verify_python_agent_form(label: str, item: dict, detail: dict, operations: set[str]) -> list[str]:
    """An Agent call form (or an IshClient form that runs it): Agent.<form> -> IshClient.<form> -> AgentRequest._run
    -> _HostAgent.<form> -> Runner.<method> -> NativeRunner.<run_sync|_stream> -> ish_ffi_agent_run_completion_v2."""
    owner, name = item.get("type"), item.get("name", "")
    form = name
    if owner == "Agent":
        node = python_method_node(PY_AGENT_SOURCE, "Agent", name)
        client_calls = _self_calls(node, "self._client") if node is not None else []
        if len(client_calls) != 1 or client_calls[0].func.attr != name:
            return [f"{label}: Agent.{name} does not delegate to self._client.{name}"]
        client_errors = _verify_python_client_agent_form(label, name)
        if client_errors:
            return client_errors
    elif owner == "IshClient":
        client_errors = _verify_python_client_agent_form(label, name)
        if client_errors:
            return client_errors
    else:
        return [f"{label}: Python agent-form evidence names an unknown owner {owner!r}"]
    chain = python_agent_form_chain(form)
    if chain is None:
        return [f"{label}: _HostAgent.{form} does not run exactly one Runner method (with the policy where it takes one)"]
    method, native = chain
    if (detail.get("runner_method"), detail.get("native_method")) != chain:
        return [f"{label}: recorded Runner/NativeRunner methods {detail.get('runner_method')!r}/{detail.get('native_method')!r} are not {chain}"]
    runner_body = python_method_node(PY_RUNNER_SOURCE, "Runner", method)
    prepare = python_method_node(PY_RUNNER_SOURCE, "Runner", "_prepare_run")
    builder = python_method_node(PY_RUNNER_SOURCE, "Runner", "_build_native_runner")
    runner_text = ast.unparse(runner_body) if runner_body is not None else ""
    errors: list[str] = []
    if "context.run(self._prepare_run," not in runner_text or f"native.{native}" not in runner_text:
        errors.append(f"{label}: Runner.{method} does not run NativeRunner.{native} on the NativeRunner _prepare_run builds")
    if prepare is None or "self._build_native_runner(" not in ast.unparse(prepare) or "policy_engine)" not in ast.unparse(prepare):
        errors.append(f"{label}: Runner._prepare_run does not build the NativeRunner (with the run's policy_engine)")
    if builder is None or "_ish_core.NativeRunner(" not in ast.unparse(builder) or "_ish_core._or(policy_engine, self.policy_engine)" not in ast.unparse(builder):
        errors.append(f"{label}: Runner._build_native_runner does not construct the generated NativeRunner with the run's policy")
    binding = {"source": PYTHON_GENERATED_CORE, "symbol": f"NativeRunner.{native}", "helpers": ["NativeRunner._execute"],
               "entry_points": ["ish_ffi_agent_run_completion_v2"]}
    errors.extend(verify_generated_c_abi_binding(label, binding, operations))
    expected = PYTHON_COMPLETION_PATHS["ish.primitives.agent.Agent.run"]
    errors.extend(verify_rust_call_chain(label, expected["rust_chain"], expected["core_calls"]))
    return errors


def python_completion_entry_call(item: dict) -> str | None:
    """The completion entry an IshClient host-callback run form passes to the generated _ish_core._run_entry (blocking,
    with its own public name) or _run_entry_async: its only return, the last statement of its body. Statements before
    it may only bind the request and handler table it passes (imports, assignments, a conditional assignment)."""
    name = item.get("name", "")
    node = python_method_node(PY_CLIENT_SOURCE, item.get("type"), name)
    statements = _python_statements(node) if node is not None else []
    prelude = statements[:-1]
    binds_only = all(
        isinstance(stmt, (ast.ImportFrom, ast.Assign))
        or (isinstance(stmt, ast.If) and not stmt.orelse and all(isinstance(inner, ast.Assign) for inner in stmt.body))
        for stmt in prelude
    ) and not any(isinstance(inner, ast.Return) for stmt in prelude for inner in ast.walk(stmt))
    value = statements[-1].value if statements and binds_only and isinstance(statements[-1], ast.Return) else None
    value = value.value if isinstance(value, ast.Await) else value
    if not isinstance(value, ast.Call):
        return None
    target, args = ast.unparse(value.func), value.args
    literal = lambda arg: arg.value if isinstance(arg, ast.Constant) and isinstance(arg.value, str) else None  # noqa: E731
    if target == "_ish_core._run_entry" and len(args) >= 2 and literal(args[0]) == f"{item.get('type')}.{name}":
        return literal(args[1])
    if target == "_ish_core._run_entry_async" and args and name.endswith("_async"):
        return literal(args[0])
    return None


def verify_python_completion_entry_call(label: str, item: dict, detail: dict) -> list[str]:
    """IshClient.<x>_run(_async) -> generated _run_entry(_async) -> `_kernel.run`/`arun` of the recorded completion entry,
    a C ABI entry point implementing the mapped capability."""
    entry = python_completion_entry_call(item)
    cap = (item.get("mapping") or {}).get("rust_capability")
    if entry is None or entry != detail.get("entry_point"):
        return [f"{label}: body does not pass the recorded completion entry {detail.get('entry_point')!r} to _ish_core._run_entry(_async)"]
    if entry not in PY_ENTRY_CAPABILITIES.get(cap, set()):
        return [f"{label}: completion entry {entry!r} does not implement mapped capability {cap!r}"]
    helper = "_run_entry_async" if item.get("name", "").endswith("_async") else "_run_entry"
    generated = generated_python_def(helper)
    text = ast.unparse(generated) if generated is not None else ""
    if not generated_python_core()["banner"] or ("_kernel.arun(entry," not in text and "_kernel.run, entry," not in text):
        return [f"{label}: generated _ish_core.{helper} does not run its entry through _kernel"]
    if not re.search(rf'pub (?:unsafe )?extern "C" fn {re.escape(entry)}\(', source_text(ROOT / C_ABI_ENTRY_SOURCE)):
        return [f"{label}: {entry!r} is not a C ABI entry point of {C_ABI_ENTRY_SOURCE}"]
    return []


def verify_python_completion_path(label: str, public_path: str, binding_records: object, operations: set[str]) -> list[str]:
    """Verify the generated adapters and Rust chain of a completion-entry public path."""
    expected = PYTHON_COMPLETION_PATHS[public_path]
    records = binding_records if isinstance(binding_records, list) else []
    by_symbol = {row.get("symbol"): row for row in records if isinstance(row, dict)}
    errors: list[str] = []
    for symbol, helpers, entry in expected["bindings"]:
        row = by_symbol.get(symbol)
        if row is None or row.get("entry_points") != [entry] or list(row.get("helpers") or []) != helpers:
            errors.append(f"{label}: evidence lacks the generated completion binding {symbol!r} -> {entry!r}")
            continue
        errors.extend(verify_generated_c_abi_binding(label, row, operations))
    chains = expected.get("rust_chains") or [(expected["rust_chain"], expected["core_calls"])]
    for chain, core_calls in chains:
        errors.extend(verify_rust_call_chain(label, chain, core_calls))
    return errors


def python_declaration_body(item: dict, sources: list[str]) -> str | None:
    """The declared callable: the exact owner's definition, else a unique inherited one."""
    owner, name = item.get("type"), item.get("name", "")
    if owner:
        exact = [body for text in sources if (body := python_callable_body(text, f"{owner}.{name}")) is not None]
        if len(exact) == 1:
            return textwrap.dedent(exact[0])
        if exact:
            return None
    found = python_named_callable(sources, name, name, owner)
    return found[0] if found else None


def python_evidence_path_bodies(label: str, item: dict, sources: list[str], source: str, path: object) -> tuple[list[str], list[str]]:
    """Walk a recorded Python call path: the declaration, then each helper hop it invokes."""
    body = python_declaration_body(item, sources)
    if body is None:
        return [], [f"{label}: Python callable {item.get('type') or 'module'}.{item.get('name')} is absent or ambiguous"]
    hops = path if isinstance(path, list) else []
    if not hops or hops[0] != label:
        return [], [f"{label}: Python C ABI trace does not start at the declared callable"]
    bodies = [body]
    for helper in hops[1:]:
        if not isinstance(helper, str):
            return [], [f"{label}: Python call-path hop {helper!r} is not a callable name"]
        helper_name = helper.rsplit(".", 1)[-1]
        helper_owner = helper.rsplit(".", 1)[0].rsplit(".", 1)[-1] if "." in helper else None
        if not python_callable_invokes(body, helper_name):
            return [], [f"{label}: declared Python call-path hop {helper!r} is not called by its predecessor"]
        helper_body = python_unique_callable_by_name(source_text(ROOT / source), helper_name, helper_owner)
        if helper_body is None:
            return [], [f"{label}: declared Python call-path helper {helper!r} is ambiguous or absent in {source}"]
        body = textwrap.dedent(helper_body)  # a method hop is indented in its class
        bodies.append(body)
    return bodies, []


def python_call_targets(body: str) -> set[str]:
    """Dotted call targets in a body (`self._native.get`, `_ish_core.NativeX`), plus `getattr(x, 'm', ...)` calls."""
    try:
        tree = ast.parse(textwrap.dedent(body))
    except SyntaxError:
        return set()
    targets: set[str] = set()
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        targets.add(ast.unparse(node.func))
        if (
            isinstance(node.func, ast.Name) and node.func.id == "getattr" and len(node.args) >= 2
            and isinstance(node.args[1], ast.Constant) and isinstance(node.args[1].value, str)
        ):
            targets.add(ast.unparse(node))
    return targets


def native_call_method(native_call: str, generated_class: str) -> str | None:
    """The generated method a recorded native call reaches (None if it names another class)."""
    getattr_call = re.fullmatch(r"getattr\((.+), '(\w+)'(?:, .*)?\)", native_call)
    if getattr_call:
        return getattr_call.group(2) if "native" in getattr_call.group(1).lower() else None
    if native_call == f"_ish_core.{generated_class}":
        return "__init__"
    receiver, _, method = native_call.rpartition(".")
    if receiver == f"_ish_core.{generated_class}":
        return method
    if receiver.startswith("_ish_core."):
        return None
    return method if receiver and "native" in receiver.lower() else None


def verify_python_c_abi_method(label: str, item: dict, detail: dict, sdk_sources: list[str], operations: set[str]) -> list[str]:
    """Python callable -> generated `_ish_core.NativeX.method` -> recorded C ABI operation(s)."""
    errors: list[str] = []
    source = detail.get("source")
    binding = detail.get("binding")
    symbol = binding.get("symbol") if isinstance(binding, dict) else None
    if not isinstance(symbol, str) or symbol.count(".") != 1:
        return [f"{label}: Python C ABI method evidence has no generated `Class.method` binding: {symbol!r}"]
    generated_class, generated_method = symbol.split(".")
    errors.extend(verify_generated_c_abi_binding(label, binding, operations))
    py_type, py_name = item.get("type"), item.get("name", "")
    expected_methods = {py_name}
    native_call = detail.get("native_call")
    if native_call is None:
        # The public declaration is the generated class itself, re-exported.
        if py_type != generated_class:
            errors.append(f"{label}: public type {py_type!r} is not the generated class {generated_class!r} and records no native call")
        elif generated_method not in expected_methods:
            errors.append(f"{label}: generated method {generated_method!r} does not match the public declaration {py_name!r}")
        elif not any(
            python_reexports_generated_class(source_text(ROOT / path), py_type, generated_class)
            for path in dict.fromkeys([*sdk_sources, source])
        ):
            errors.append(f"{label}: {py_type} is not re-exported as _ish_core.{generated_class} in {sdk_sources}")
        return errors
    reached = native_call_method(str(native_call), generated_class)
    if reached is None or reached != generated_method:
        errors.append(f"{label}: recorded native call {native_call!r} does not reach the generated binding {symbol!r}")
        return errors
    py_sources = [source_text(ROOT / path) for path in dict.fromkeys([*sdk_sources, source])]
    bodies, path_errors = python_evidence_path_bodies(label, item, py_sources, source, detail.get("path") or [label])
    if path_errors:
        return errors + path_errors
    if native_call not in python_call_targets(bodies[-1]):
        errors.append(f"{label}: Python wrapper does not call the recorded native method {native_call!r}")
    if not str(native_call).startswith("_ish_core.") and f"_ish_core.{generated_class}" not in source_text(ROOT / source):
        errors.append(f"{label}: {source} never constructs _ish_core.{generated_class}, so {native_call!r} is not its binding")
    return errors


def verify_python_c_abi_function(label: str, item: dict, detail: dict, sdk_sources: list[str], operations: set[str]) -> list[str]:
    """Python callable/helper path -> generated `_ish_core.function` -> recorded C ABI operation(s)."""
    errors: list[str] = []
    source = detail.get("source")
    binding = detail.get("binding")
    symbol = binding.get("symbol") if isinstance(binding, dict) else None
    if not isinstance(symbol, str) or not symbol or "." in symbol:
        return [f"{label}: Python C ABI function evidence has no generated function binding: {symbol!r}"]
    errors.extend(verify_generated_c_abi_binding(label, binding, operations))
    if detail.get("native_call") != f"_ish_core.{symbol}":
        errors.append(f"{label}: recorded native call {detail.get('native_call')!r} is not _ish_core.{symbol}")
        return errors
    py_sources = [source_text(ROOT / path) for path in dict.fromkeys([*sdk_sources, source])]
    bodies, path_errors = python_evidence_path_bodies(label, item, py_sources, source, detail.get("path"))
    if path_errors:
        return errors + path_errors
    if f"_ish_core.{symbol}" not in python_call_targets(bodies[-1]):
        errors.append(f"{label}: exact declared Python callable/helper path does not call _ish_core.{symbol}")
    caller_ops = detail.get("caller_operations") or []
    if binding.get("generic_operation") is True:
        constants = python_op_constants()
        named = {
            constants.get(match)
            for body in bodies
            for match in re.findall(r"\bOp\.(\w+)\b", body)
        }
        for operation in caller_ops:
            if operation not in operations:
                errors.append(f"{label}: caller operation {operation!r} is absent from the ABI manifest")
            elif operation not in named:
                errors.append(f"{label}: Python call path does not pass {python_op_constant_name(operation)} to the generic invoke")
    elif caller_ops:
        errors.append(f"{label}: caller_operations are only meaningful for the generic invoke")
    return errors


def generated_state_from_response(constructor: str, attribute: str) -> bool:
    """`constructor` stores `self.<attribute>` only as a field of its own operation response.

    Every assignment of the attribute must be `self.<attribute> = r[...]` where
    `r` is bound in the same constructor to the result of `_call(...)` or
    `_kernel.call(...)` (the operation the constructor names through `Op`).
    """
    node = generated_python_def(constructor)
    if node is None:
        return False
    response_bound = any(
        isinstance(child, ast.Assign)
        and any(isinstance(target, ast.Name) and target.id == "r" for target in child.targets)
        and isinstance(child.value, ast.Call)
        and ast.unparse(child.value.func) in {"_call", "_kernel.call"}
        for child in ast.walk(node)
    )
    assigns = [
        child for child in ast.walk(node) if isinstance(child, ast.Assign)
        and any(
            isinstance(target, ast.Attribute) and target.attr == attribute
            and isinstance(target.value, ast.Name) and target.value.id == "self"
            for target in child.targets
        )
    ]
    return response_bound and bool(assigns) and all(
        isinstance(child.value, ast.Subscript)
        and isinstance(child.value.value, ast.Name) and child.value.value.id == "r"
        for child in assigns
    )


def generated_state_getter(symbol: str) -> tuple[str, str] | None:
    """(attribute, constructor) when generated `Class.method` only returns response state its constructor stored."""
    node = generated_python_def(symbol)
    if node is None or "." not in symbol:
        return None
    statements = node.body
    if not (
        len(statements) == 1 and isinstance(statements[0], ast.Return)
        and isinstance(statements[0].value, ast.Attribute)
        and isinstance(statements[0].value.value, ast.Name) and statements[0].value.value.id == "self"
    ):
        return None
    owner = symbol.split(".", 1)[0]
    attribute = statements[0].value.attr
    constructor = f"{owner}.__init__"
    if generated_state_from_response(constructor, attribute):
        return attribute, constructor
    return None


def verify_generated_state_getter(label: str, item: dict, detail: dict, sdk_sources: list[str], operations: set[str]) -> list[str]:
    """A re-exported generated getter returning state its constructor stored from a recorded operation."""
    errors: list[str] = []
    binding = detail.get("binding")
    if not isinstance(binding, dict):
        return [f"{label}: generated state getter evidence has no binding"]
    symbol, attribute, constructor = binding.get("symbol"), binding.get("state_attribute"), binding.get("state_source")
    if not isinstance(symbol, str) or symbol.count(".") != 1 or symbol.split(".")[1] != item.get("name") or symbol.split(".")[0] != item.get("type"):
        return [f"{label}: generated state getter {symbol!r} is not the public declaration"]
    if not isinstance(constructor, str) or constructor.split(".")[0] != symbol.split(".")[0] or constructor.split(".")[-1] != "__init__":
        return [f"{label}: generated state getter does not name its class constructor: {constructor!r}"]
    errors.extend(verify_generated_c_abi_binding(label, {**binding, "symbol": constructor}, operations))
    getter = generated_python_def(symbol)
    statements = getter.body if getter is not None else []
    if not (
        len(statements) == 1 and isinstance(statements[0], ast.Return)
        and isinstance(statements[0].value, ast.Attribute) and statements[0].value.attr == attribute
        and isinstance(statements[0].value.value, ast.Name) and statements[0].value.value.id == "self"
    ):
        errors.append(f"{label}: generated {symbol} does not only return self.{attribute}")
    if not generated_state_from_response(constructor, str(attribute)):
        errors.append(f"{label}: generated {constructor} does not store self.{attribute} from its operation response")
    if not any(python_reexports_generated_class(source_text(ROOT / path), item.get("type"), symbol.split(".")[0]) for path in sdk_sources):
        errors.append(f"{label}: {item.get('type')} is not re-exported from _ish_core in {sdk_sources}")
    return errors


def _sequence_runner(c_api: str, _workflows: str, completion: str) -> bool:
    runner = named_brace_body(c_api, 'pub unsafe extern "C" fn ish_ffi_workflow_sequence_run(')
    return "ish_ffi_workflow_sequence_run(" in completion and bool(runner and "crate::workflows::run_sequence_cancelable(" in runner)


def _graph_runner(c_api: str, workflows: str, completion: str) -> bool:
    runner = named_brace_body(c_api, 'pub unsafe extern "C" fn ish_ffi_workflow_graph_run_cancelable(')
    return ("pub async fn run_spec_json_cancelable(" in workflows and "ish_ffi_workflow_graph_run_cancelable(" in completion
            and bool(runner and "Workflow::run_spec_json_cancelable(" in runner))


# Generated TypeScript binding -> (mapped capabilities, its C ABI completion entry, check of the Rust implementation it runs).
TS_FEATURE_BINDINGS = {
    **{binding: ({"workflow.graph.validate", "workflow-graph-validation"}, "ish_ffi_workflow_graph_run_completion", _graph_runner)
       for binding in ("runWorkflowGraphJson", "runWorkflowGraphSync")},
    **{binding: ({"workflow.graph.validate", "workflow-graph-validation"}, "ish_ffi_workflow_sequence_run_completion", _sequence_runner)
       for binding in ("runWorkflowSequenceJson", "runWorkflowSequenceSync")},
    **{binding: ({"workflows-checkpoints-approval-resume"}, "ish_ffi_workflow_callback_step_run_completion",
                 lambda c_api, _w, _c: "crate::workflows::run_durable_step_with_store_cancelable(" in c_api)
       for binding in ("runWorkflowCallbackStepJson", "runWorkflowCallbackStepSync")},
    **{binding: ({"persistence-adapters"}, "ish_ffi_transactional_side_effect_run_completion",
                 lambda c_api, _w, completion: "ish_ffi_transactional_side_effect_run" in completion)
       for binding in ("runTransactionalSideEffectJson", "runTransactionalSideEffectSync")},
    # IshClient.openStorageConnector / openWorkflowStepStore: Rust opens a persistence handle the host store serves.
    "createStorageConnector": ({"persistence-adapters"}, "ish_ffi_persistence_open_connector_completion",
                               lambda c_api, _w, completion: "ish_ffi_persistence_open_connector(" in completion),
}


def verify_rust_feature_dispatch(sdk: str, item: dict, body: str) -> bool:
    """Verify known Rust-native dispatch families that do not use JSON operations."""
    public_path = item.get("public_path", "")
    capability = (item.get("mapping") or {}).get("rust_capability")
    name = (item.get("name") or "").lower()
    native = source_text(TS_NATIVE_BINDING)
    c_api = source_text(ROOT / "crates/ish-core/src/ffi/c_api.rs")
    workflows = source_text(ROOT / "crates/ish-workflows/src/lib.rs")
    if capability == "agent.run" and sdk == "typescript":
        if "streamSync(" in body:  # the synchronous streams share the generated glue loop over the binding
            glue = source_text(ROOT / "sdks/typescript/src/glue/agent.ts")
            # The parameter list destructures an object (`{ request, tools, ... }`), so the body starts after `): JsonObject {`.
            start, head = glue.find("export function streamSync("), "\n): JsonObject {"
            end = glue.find(head, start)
            if start >= 0 and end >= 0:
                body += named_brace_body(glue, glue[start:end + len(head)]) or ""
        if "startAgentRun(" in body:  # the async client streams start the run as Agent does
            index = source_text(ROOT / "sdks/typescript/src/index.ts")
            start, head = index.find("async function startAgentRun("), "\n): Promise<string> {"
            end = index.find(head, start)
            if start >= 0 and end >= 0:
                body += named_brace_body(index, index[start:end + len(head)]) or ""
        for js_name in TS_AGENT_BINDINGS:
            if js_name not in body:
                continue
            return typescript_binding_reaches_agent_entry(native, c_api, js_name)
    if sdk == "typescript":
        # A generated binding run as `loadNativeAgentAddon().<binding>(`: its C ABI entry must be the completion entry
        # point of the mapped Rust feature, and that entry must run the Rust implementation named here.
        for binding, (capabilities, entry, implementation) in TS_FEATURE_BINDINGS.items():
            if (capability in capabilities and f"loadNativeAgentAddon().{binding}(" in body
                    and typescript_binding_entry(native, binding) == entry):
                declared = named_brace_body(c_api, f'pub unsafe extern "C" fn {entry}(')
                return bool(declared and implementation(c_api, workflows, declared))
    if capability in {"workflow.graph.validate", "workflow-graph-validation"} and name.lower() == "run":
        rust_runner = (
            "pub async fn run_spec_json_cancelable(" in workflows
            and "Workflow::run_spec_json_cancelable(" in c_api
        )
        if sdk == "go" and "runWorkflowGraph" in body:
            go_bridge = source_text(ROOT / "sdks/go/ffi.go")
            go_c = source_text(ROOT / "sdks/go/bridge.c")
            fn_body = named_brace_body(c_api, "pub unsafe extern \"C\" fn ish_ffi_workflow_graph_run_cancelable(")
            return (
                "ish_go_workflow_graph_run" in go_bridge
                and "ish_ffi_workflow_graph_run" in go_c
                and fn_body is not None
                and "Workflow::run_spec_json_cancelable(" in fn_body
                and rust_runner
            )
        if sdk == "csharp" and "RunWorkflowGraph" in body:
            sdk_client = source_text(ROOT / "sdks/csharp/IshClient.cs")
            return "ish_ffi_workflow_graph_run" in sdk_client and rust_runner
        if sdk == "java" and "runWorkflowGraph" in body:
            sdk_client = source_text(ROOT / "sdks/java/src/main/java/io/github/ishharness/IshClient.java")
            return "ish_ffi_workflow_graph_run" in sdk_client and rust_runner
    if capability == "workflows-checkpoints-approval-resume" and name == "runhoststep":
        if sdk == "go" and "runWorkflowCallbackStep" in body:
            go_bridge = source_text(ROOT / "sdks/go/ffi.go")
            go_c = source_text(ROOT / "sdks/go/bridge.c")
            return (
                "ish_go_workflow_callback_step_run" in go_bridge
                and "ish_ffi_workflow_callback_step_run" in go_c
                and "ish_workflows::run_durable_step_with_store_cancelable" in c_api
            )
    if capability == "persistence-adapters" and sdk == "typescript":
        if "invokeJsonWithStorageCallback" in body:
            return "kernel().callWithStorage(operation, payloadJson, storageHandle, syncCallback)" in native
    if capability == "persistence-adapters" and sdk == "go":
        if "runTransactionalSideEffect" in body:
            return "ish_ffi_transactional_side_effect_run" in source_text(ROOT / "sdks/go/bridge.c")
    return False


def check_call_path_records(
    inventory: dict,
    records: list[dict],
    operations: set[str],
    capabilities: set[str],
) -> list[str]:
    """Validate a per-declaration source/capability ledger without claiming a callgraph proof."""
    expected = {item["id"]: item for item in callable_rows(inventory)}
    actual = {row.get("id"): row for row in records}
    errors: list[str] = []
    if len(actual) != len(records):
        errors.append("source ownership map contains duplicate declaration ids")
    for missing in sorted(set(expected) - set(actual)):
        errors.append(f"{expected[missing].get('public_path')}: missing call-path record")
    for extra in sorted(set(actual) - set(expected)):
        errors.append(f"source ownership map contains stale/non-portable declaration id {extra}")
    for ident in sorted(set(expected) & set(actual)):
        item, row = expected[ident], actual[ident]
        mapping = item.get("mapping") or {}
        label = item.get("public_path", ident)
        cap = mapping.get("rust_capability")
        if row.get("sdk") != item.get("sdk") or row.get("public_path") != label:
            errors.append(f"{label}: call-path identity does not match declaration inventory")
        if row.get("rust_capability") != cap or cap not in operations | capabilities:
            errors.append(f"{label}: call-path capability is missing, changed, or unknown: {cap!r}")
        sdk_sources = row.get("sdk_sources")
        if not isinstance(sdk_sources, list) or not sdk_sources or any(
            not isinstance(path, str) or not path.startswith("sdks/")
            for path in sdk_sources
        ):
            errors.append(f"{label}: call-path SDK source is not a repository-relative SDK path")
        bridge = row.get("bridge_source")
        bridge_spec = BRIDGES.get(item.get("sdk"))
        if not bridge_spec or bridge != bridge_spec[0]:
            errors.append(f"{label}: unexpected or missing Rust bridge source")
        rust_sources = row.get("rust_sources")
        if not isinstance(rust_sources, list) or not rust_sources or any(
            not isinstance(path, str) or not path.startswith("crates/") or not path.endswith(".rs")
            for path in rust_sources
        ):
            errors.append(f"{label}: call-path record has no Rust implementation source")
        if item.get("sdk") == "python":
            evidence = row.get("call_evidence")
            detail = evidence.get("evidence") if isinstance(evidence, dict) and evidence.get("kind") == "python_source_audit" else None
            if not isinstance(detail, dict):
                errors.append(f"{label}: missing Python method-level implementation evidence")
                continue
            kind = detail.get("kind")
            source = detail.get("source")
            if kind in {"inventory_mapping_issue", "mixed_rust_with_duplicate_validation", "portable_descriptor_builder_with_local_validation", "host_callback_registration_with_local_validation"}:
                errors.append(f"{label}: Python source audit reports unresolved mapping or duplicated local validation ({kind})")
            if not isinstance(source, str) or not (ROOT / source).is_file():
                errors.append(f"{label}: Python evidence source does not exist: {source!r}")
            elif kind == "direct_abi_operation":
                operation, line = detail.get("operation"), detail.get("line")
                if operation not in operations:
                    errors.append(f"{label}: Python direct operation is absent from the ABI manifest: {operation!r}")
                elif operation != cap:
                    errors.append(f"{label}: Python direct operation {operation!r} disagrees with mapped capability {cap!r}")
                else:
                    symbol = detail.get("symbol") or item.get("name")
                    owner = item.get("type")
                    source_paths = list(dict.fromkeys([*(sdk_sources or []), source]))
                    if source.endswith("/context/document.py"):
                        source_paths.append(source.rsplit("/", 1)[0] + "/__init__.py")
                    source_code = [source_text(ROOT / current) for current in source_paths]
                    callable_found = python_inherited_named_callable(
                        source_code, symbol, item.get("name", ""), owner
                    )
                    operation_reachable = python_operation_reachable(
                        source_code, item.get("name", ""), owner, operation
                    )
                    operation_in_callable = bool(
                        callable_found and operation in callable_found[0]
                    )
                    if callable_found is None or not (operation_in_callable or operation_reachable):
                        errors.append(f"{label}: Python operation {operation!r} is absent from its named callable body")
            elif kind == "python_c_abi_method":
                errors.extend(verify_python_c_abi_method(label, item, detail, sdk_sources or [], operations))
            elif kind == "python_c_abi_function":
                errors.extend(verify_python_c_abi_function(label, item, detail, sdk_sources or [], operations))
            elif kind == "generated_c_abi_state_getter":
                errors.extend(verify_generated_state_getter(label, item, detail, sdk_sources or [], operations))
            elif kind == "python_agent_form":
                errors.extend(verify_python_agent_form(label, item, detail, operations))
            elif kind == "python_completion_entry_call":
                errors.extend(verify_python_completion_entry_call(label, item, detail))
            elif kind == "facade_c_abi_entrypoint":
                entry = str(detail.get("entry_point") or "")
                facade = source_text(ROOT / source)
                body = python_named_callable([facade], item.get("name", ""), item.get("name", ""), item.get("type"))
                # The blocking form runs the same entry through _run_entry_blocking -> _blocking -> _kernel.run.
                blocking = f"_run_entry_blocking('{item.get('type')}.{item.get('name')}', '{entry}'"
                helpers = [python_named_callable([facade], name, name, None) for name in ("_run_entry_blocking", "_blocking")]
                runs_blocking = bool(
                    body is not None and blocking in body[0] and all(helpers)
                    and "_blocking(call, entry + \"_completion\"," in helpers[0][0]
                    and "_kernel.run, entry, request, handlers" in helpers[1][0]
                )
                if body is None or not (f"_run_entry('{entry}'" in body[0] or runs_blocking):
                    errors.append(f"{label}: generated facade method does not run the recorded C ABI entry point {entry!r}")
                elif not re.search(rf"pub (?:unsafe )?extern \"C\" fn {re.escape(entry)}\(", source_text(ROOT / C_ABI_ENTRY_SOURCE)):
                    errors.append(f"{label}: {entry!r} is not a C ABI entry point of {C_ABI_ENTRY_SOURCE}")
            elif kind == "python_inherited_method":
                symbol = detail.get("symbol", "")
                operation = detail.get("operation")
                if not symbol or not detail.get("trace") or symbol not in source_text(ROOT / source):
                    errors.append(f"{label}: inherited Python method evidence lacks its actual implementation and delegation trace")
                if operation not in operations or operation != cap or operation not in source_text(ROOT / source):
                    errors.append(f"{label}: inherited Python method does not call its mapped Rust operation {operation!r}")
            elif kind in {"rust_bridge", "rust_bridge_via_persistence", "rust_bridge_with_host_callback_adapter", "rust_runner_with_host_callback_adapter", "rust_state_machine_host_callback_bridge", "rust_callback_bridge", "rust_persistence_adapter", "rust_persistence_adapter_with_local_precondition"}:
                symbol = detail.get("symbol", "")
                if not isinstance(symbol, str) or not symbol or not detail.get("trace"):
                    errors.append(f"{label}: Python manual bridge record lacks a source symbol/trace")
                elif symbol.rsplit(".", 1)[-1] not in source_text(ROOT / source):
                    errors.append(f"{label}: Python bridge symbol {symbol!r} is absent from {source}")
                elif (
                    kind == "rust_bridge_with_host_callback_adapter"
                    and item.get("public_path") == "ish.primitives.workflows.DurableWorkflow.run"
                ):
                    wf_text = source_text(ROOT / source)
                    workflow_body = python_named_callable([wf_text], "run", "run", "DurableWorkflow")
                    graph_body = python_named_callable([wf_text], "_run_graph", "_run_graph", "DurableWorkflow")
                    seq_body = python_named_callable([wf_text], "_run_sequence", "_run_sequence", "DurableWorkflow")
                    body = "\n".join([
                        workflow_body[0] if workflow_body else "",
                        graph_body[0] if (workflow_body and "_run_graph" in workflow_body[0] and graph_body) else "",
                        seq_body[0] if (workflow_body and "_run_sequence" in workflow_body[0] and seq_body) else "",
                    ])
                    if not all(token in body for token in (
                        "_ish_core._workflow_graph_run", "_ish_core._workflow_sequence_run",
                        "_native._run", "dispatch",
                    )):
                        errors.append(f"{label}: workflow run body does not prove Rust execution plus host callback dispatch")
                    # The generated adapters run the C ABI completion entry
                    # points, whose Rust bodies reach the workflow engine.
                    errors.extend(verify_python_completion_path(label, item["public_path"], detail.get("bindings"), operations))
                elif (
                    kind == "rust_runner_with_host_callback_adapter"
                    and item.get("public_path") == "ish.primitives.agent.Agent.run"
                ):
                    agent_source = source_text(ROOT / "sdks/python/src/ish/primitives/agent.py")
                    runner_source = source_text(ROOT / "sdks/python/src/ish/primitives/runner.py")
                    agent_body = python_named_callable([agent_source], "run", "run", "Agent")
                    host_body = python_named_callable([agent_source], "run", "run", "_HostAgent")
                    runner_body = python_named_callable([runner_source], "run", "run", "Runner")
                    if (agent_body is None or "self._client.run(" not in agent_body[0]
                            or host_body is None or "self.runner.run(" not in host_body[0]):
                        errors.append(f"{label}: Agent.run does not delegate execution to Runner.run")
                    errors.extend(_verify_python_client_agent_form(label, "run"))
                    builder_body = python_named_callable([runner_source], "_build_native_runner", "_build_native_runner", "Runner")
                    # Runner.run prepares the agent.run request and builds the NativeRunner in
                    # Runner._prepare_run, then runs that NativeRunner.
                    prepare_body = python_named_callable([runner_source], "_prepare_run", "_prepare_run", "Runner")
                    if (
                        runner_body is None or prepare_body is None
                        or "self._prepare_run," not in runner_body[0]
                        or "self._build_native_runner(" not in prepare_body[0]
                        or "native.run_sync," not in runner_body[0]
                    ):
                        errors.append(f"{label}: Runner.run does not run the generated NativeRunner it builds with _build_native_runner")
                    if builder_body is None or "_ish_core.NativeRunner" not in builder_body[0]:
                        errors.append(f"{label}: Runner._build_native_runner does not construct the generated _ish_core.NativeRunner")
                    # NativeRunner.run_sync runs the agent completion entry
                    # point; its Rust chain reaches CoreRunner.
                    errors.extend(verify_python_completion_path(label, item["public_path"], detail.get("bindings"), operations))
                if kind == "rust_persistence_adapter_with_local_precondition" and not detail.get("trace", "").startswith("Calls persistence"):
                    errors.append(f"{label}: Python persistence adapter has an unreviewed local precondition")
            elif kind not in {"host_callback_protocol", "host_resource_lifecycle", "host_async_stream_adapter", "host_filesystem_adapter", "resource_lifecycle_glue", "host_dto_serialization", "compatibility_noop", "portable_descriptor_builder", "portable_descriptor_alias", "portable_descriptor_builder_with_host_callback"}:
                errors.append(f"{label}: unrecognized Python source-ownership category {kind!r}")
        elif item.get("sdk") in {"go", "typescript"}:
            evidence = row.get("call_evidence")
            detail = evidence.get("evidence") if isinstance(evidence, dict) and evidence.get("kind") == "go_ts_source_audit" else None
            bodies = evidence.get("method_body_evidence") if isinstance(evidence, dict) else None
            if not isinstance(detail, dict) or not isinstance(bodies, list) or not bodies:
                errors.append(f"{label}: missing Go/TypeScript method-level implementation evidence")
                continue
            if detail.get("kind") in {"mapping_mismatch", "unresolved"} or detail.get("mapping_assessment") in {"mapping_mismatch", "unresolved"}:
                errors.append(f"{label}: Go/TypeScript call path is unresolved or disagrees with its mapping")
            callable_bodies: list[str] = []
            callable_owners: list[str | None] = []
            for body in bodies:
                source, excerpt = body.get("source"), body.get("body_excerpt")
                if not isinstance(source, str) or not (ROOT / source).is_file():
                    errors.append(f"{label}: Go/TypeScript method source does not exist: {source!r}")
                elif not isinstance(excerpt, str) or not isinstance(body.get("signature"), str):
                    errors.append(f"{label}: method evidence lacks a callable signature/body excerpt in {source}")
                elif source.endswith((".ts", ".tsx", ".js", ".mjs")):
                    signature = body["signature"]
                    method_name = item.get("name")
                    if method_name in {None, "<call-signature>"}:
                        method_name = "constructor" if signature.lstrip().startswith("constructor") else None
                    candidates = typescript_callable_bodies(str(ROOT / source)).get(method_name or "", [])
                    public_parts = item.get("public_path", "").split(".")
                    expected_type = item.get("type") or (public_parts[-2] if len(public_parts) >= 3 else None)
                    matching = [
                        (header, current_body, owner)
                        for header, current_body, owner in candidates
                        if signature in header and (expected_type is None or owner == expected_type)
                    ]
                    if len(matching) != 1 or matching[0][1].strip() != excerpt.strip():
                        errors.append(f"{label}: recorded excerpt is not the body of its named callable in {source}")
                    elif len(matching) == 1:
                        callable_bodies.append(matching[0][1])
                        callable_owners.append(matching[0][2])
                else:
                    current_body = named_brace_body((ROOT / source).read_text(errors="ignore"), body["signature"])
                    if current_body is None or excerpt.strip() != current_body.strip():
                        errors.append(f"{label}: recorded excerpt is not the body of its named callable in {source}")
                    else:
                        callable_bodies.append(current_body)
                        go_match = next((
                            owner for name, candidate, owner in go_callable_bodies(ROOT / source)
                            if name == item.get("name") and candidate.strip() == current_body.strip()
                        ), None)
                        callable_owners.append(go_match)
            operations_seen = detail.get("actual_operations") or ([detail.get("operation")] if detail.get("operation") else [])
            if cap in operations and operations_seen and cap not in operations_seen:
                errors.append(f"{label}: Rust operation {cap!r} is not present in the audited call path")
            if detail.get("kind") == "direct_operation_call" and cap in operations:
                if not any(names_operation(body, cap) for body in callable_bodies):
                    errors.append(f"{label}: mapped Rust operation {cap!r} is not called in the current SDK callable body")
            if cap in capabilities and detail.get("kind") == "native_ffi_entrypoint":
                verified_native = False
                for entry, body, owner in zip(bodies, callable_bodies, callable_owners):
                    if verify_rust_feature_dispatch(item["sdk"], item, body):
                        verified_native = True
                        break
                    if cap == "agent-execution-model-providers" and trace_go_ts_operation(
                        item["sdk"], body, owner, entry["source"],
                        item.get("name") or "<callable>", "agent.run",
                    ):
                        verified_native = True
                        break
                if not verified_native:
                    verified_native = typescript_agent_call_form(item, callable_bodies)
                if not verified_native:
                    errors.append(f"{label}: no verified native Rust feature-dispatch path for {cap!r}")
            if cap in operations and detail.get("kind") not in {"staged_dto", "direct_operation_call"}:
                verified = (typescript_runs_agent_pump(item, bodies) or typescript_agent_call_form(item, callable_bodies)
                            or typescript_stream_pump_step(item, callable_bodies, cap))
                for entry, current_body, current_owner in zip(bodies, callable_bodies, callable_owners):
                    if verified:
                        break
                    if verify_rust_feature_dispatch(item["sdk"], item, current_body) or trace_go_ts_operation(
                        item["sdk"], current_body, current_owner, entry["source"],
                        item.get("name") or "<callable>", cap,
                    ):
                        verified = True
                        break
                if not verified:
                    errors.append(
                        f"{label}: no verified Go/TypeScript call path reaches Rust operation {cap!r}"
                    )
            if detail.get("kind") == "staged_dto" and cap == "workflow.graph.validate":
                # Declarative graph builders are argument/DTO assembly, not
                # orchestration. Verify that their SDK's DurableWorkflow has
                # a source path into Rust validation or execution.
                workflow_rows = [
                    current for current in callable_rows(inventory)
                    if current.get("sdk") == item.get("sdk")
                    and current.get("type") == "DurableWorkflow"
                    and current.get("name", "").lower() in {"validate", "run"}
                ]
                sinks = False
                for workflow_row in workflow_rows:
                    sink_record = actual.get(workflow_row["id"], {})
                    sink_evidence = sink_record.get("call_evidence", {})
                    if workflow_row.get("name", "").lower() == "validate":
                        operation = workflow_row.get("mapping", {}).get("rust_capability")
                        if operation in operations:
                            sinks |= any(
                                operation in (candidate.get("body_excerpt") or "")
                                for candidate in sink_evidence.get("method_body_evidence", [])
                            )
                    elif workflow_row.get("name", "").lower() == "run":
                        sinks |= any(
                            isinstance(candidate.get("body_excerpt"), str)
                            and verify_rust_feature_dispatch(
                                item["sdk"], workflow_row, candidate["body_excerpt"]
                            )
                            for candidate in sink_evidence.get("method_body_evidence", [])
                        )
                if not sinks:
                    errors.append(f"{label}: staged workflow DTO has no Rust-backed Validate/Run sink")
            for operation, sources in (evidence.get("rust_dispatch_sources") or {}).items():
                if operation not in operations | capabilities or not isinstance(sources, list) or any(not (ROOT / source).is_file() for source in sources):
                    errors.append(f"{label}: Go/TypeScript dispatch source is invalid for {operation!r}")
        if item.get("sdk") in {"csharp", "java"}:
            evidence = row.get("call_evidence")
            if not isinstance(evidence, dict):
                errors.append(f"{label}: missing method-level invocation evidence")
            elif evidence.get("kind") == "host_dto_conversion":
                source = evidence.get("source")
                symbol = evidence.get("symbol")
                if evidence.get("operation") != cap or not isinstance(source, str) or not (ROOT / source).is_file():
                    errors.append(f"{label}: DTO conversion must identify its Rust producer and SDK source")
                elif not isinstance(symbol, str) or not re.search(rf"\brecord\s+{re.escape(symbol)}\b", source_text(ROOT / source)):
                    errors.append(f"{label}: declared DTO record {symbol!r} is absent from {source}")
            elif evidence.get("kind") == "host_transport_adapter":
                source = evidence.get("source")
                protocol_source = evidence.get("protocol_source")
                if evidence.get("operation") != cap or not isinstance(source, str) or not (ROOT / source).is_file():
                    errors.append(f"{label}: transport adapter must identify its Rust operation and source")
                elif not any("serverDispatchRaw" in body for body in method_bodies(ROOT / source, "runStdio")):
                    errors.append(f"{label}: stdio adapter does not route raw requests through Rust protocol dispatch")
                elif not isinstance(protocol_source, str) or not (ROOT / protocol_source).is_file() or not names_operation(source_text(ROOT / protocol_source), "mcp.server.dispatch"):
                    errors.append(f"{label}: stdio adapter lacks a Rust-dispatching MCP protocol helper")
            elif evidence.get("kind") in {"direct_operation", "delegated_operation"}:
                operation = evidence.get("operation")
                source = evidence.get("source")
                symbol = evidence.get("symbol")
                if operation != cap or not isinstance(source, str) or not source.startswith("sdks/"):
                    errors.append(f"{label}: method invocation evidence does not match its Rust operation")
                elif not isinstance(symbol, str) or not symbol:
                    errors.append(f"{label}: method invocation evidence lacks a source symbol")
                else:
                    evidence_path = ROOT / source
                    if not evidence_path.is_file():
                        errors.append(f"{label}: method invocation evidence source does not exist: {source}")
                    elif evidence.get("delegate_chain"):
                        chain = evidence["delegate_chain"]
                        if not isinstance(chain, list) or len(chain) < 2:
                            errors.append(f"{label}: delegated call path must include declaration and Rust-call layers")
                            continue
                        valid_chain = True
                        for index, node in enumerate(chain):
                            node_path = node.get("source") if isinstance(node, dict) else None
                            node_symbol = node.get("symbol") if isinstance(node, dict) else None
                            if not isinstance(node_path, str) or not (ROOT / node_path).is_file() or not isinstance(node_symbol, str):
                                errors.append(f"{label}: invalid delegate-chain node {node!r}")
                                valid_chain = False
                                break
                            signature = node.get("source_signature")
                            if index == 0:
                                declaration = exact_sdk_declaration(
                                    item, node_path, node_symbol,
                                    signature if isinstance(signature, str) else None,
                                )
                                candidates = [declaration] if declaration else []
                            else:
                                candidates = method_declarations(ROOT / node_path, node_symbol)
                                if isinstance(signature, str):
                                    candidates = [candidate for candidate in candidates if candidate.get("signature") == signature]
                                owner = node.get("owner")
                                if isinstance(owner, str):
                                    candidates = [candidate for candidate in candidates if candidate.get("owner") == owner]
                                declaration = candidates[0] if len(candidates) == 1 else None
                            if declaration is None:
                                errors.append(f"{label}: delegate-chain overload {node_symbol} {signature!r} does not resolve uniquely")
                                valid_chain = False
                                break
                            if index + 1 < len(chain):
                                next_symbol = chain[index + 1].get("symbol", "")
                                next_arity = chain[index + 1].get("call_arity", chain[index + 1].get("parameter_count"))
                                is_this_constructor = (
                                    next_symbol == declaration.get("owner")
                                    and node_symbol == declaration.get("owner")
                                )
                                actual_arities = method_call_arities(declaration["body"], "this" if is_this_constructor else next_symbol)
                                call_pattern = r"\bthis\s*\(" if is_this_constructor else rf"\b{re.escape(next_symbol)}\s*\("
                                if (not actual_arities or not re.search(call_pattern, declaration["body"])):
                                    errors.append(f"{label}: {node_symbol} does not call delegated method {next_symbol}")
                                    valid_chain = False
                                    break
                                if isinstance(next_arity, int) and next_arity not in actual_arities:
                                    errors.append(f"{label}: {node_symbol} calls {next_symbol} with arity {sorted(actual_arities)}, not the recorded overload arity {next_arity}")
                                    valid_chain = False
                                    break
                            elif not names_operation(declaration["body"], operation):
                                errors.append(f"{label}: terminal delegate {node_symbol} does not call {operation!r}")
                                valid_chain = False
                                break
                        if not valid_chain:
                            continue
                    elif evidence.get("kind") == "direct_operation":
                        signature = evidence.get("source_signature")
                        declaration = exact_sdk_declaration(item, source, symbol, signature) if isinstance(signature, str) else None
                        if declaration is None:
                            errors.append(f"{label}: direct-operation overload {symbol} lacks a unique exact declaration match")
                        elif not names_operation(declaration["body"], operation):
                            errors.append(f"{label}: exact direct-operation overload {symbol} does not contain {operation!r}")
                    elif not any(names_operation(body, operation) for body in method_bodies(evidence_path, symbol)):
                        errors.append(f"{label}: recorded {evidence.get('kind')} {symbol} does not contain {operation!r}")
                    elif evidence.get("kind") == "direct_operation" and symbol != item.get("name"):
                        errors.append(f"{label}: direct operation evidence names a different SDK member")
            elif evidence.get("kind") == "unresolved":
                errors.append(f"{label}: unresolved method call path; no verified direct Rust operation or named SDK delegate")
            elif evidence.get("kind") == "multi_operation_adapter":
                source = evidence.get("source")
                symbol = evidence.get("symbol")
                signature = evidence.get("source_signature")
                operations_used = evidence.get("operations")
                steps = evidence.get("steps")
                top = exact_sdk_declaration(item, source, symbol, signature) if isinstance(source, str) and isinstance(symbol, str) and isinstance(signature, str) else None
                if evidence.get("operation") != cap or not isinstance(operations_used, list) or cap not in operations_used:
                    errors.append(f"{label}: multi-operation adapter does not identify its mapped Rust capability")
                elif top is None:
                    errors.append(f"{label}: multi-operation adapter does not resolve its exact public overload")
                elif not isinstance(steps, list) or not steps:
                    errors.append(f"{label}: multi-operation adapter lacks Rust call steps")
                else:
                    verified = set()
                    for step in steps:
                        step_source, step_symbol = step.get("source"), step.get("symbol")
                        step_signature, step_operation = step.get("source_signature"), step.get("operation")
                        step_decl = next((decl for decl in method_declarations(ROOT / step_source, step_symbol)
                                          if decl.get("signature") == step_signature), None) if isinstance(step_source, str) and isinstance(step_symbol, str) else None
                        arity = step.get("call_arity")
                        called = isinstance(arity, int) and arity in method_call_arities(top["body"], step_symbol)
                        if not step_decl or not called or not isinstance(step_operation, str) or not names_operation(step_decl["body"], step_operation):
                            errors.append(f"{label}: multi-operation adapter step does not prove its SDK call and Rust operation: {step!r}")
                            continue
                        verified.add(step_operation)
                    if not set(operations_used).issubset(verified):
                        errors.append(f"{label}: multi-operation adapter is missing evidence for {sorted(set(operations_used) - verified)}")
            elif evidence.get("kind") == "rust_feature_dispatch":
                if evidence.get("feature") != cap or not evidence.get("symbol"):
                    errors.append(f"{label}: Rust feature dispatch evidence is incomplete")
                source = evidence.get("source")
                if not isinstance(source, str) or not (ROOT / source).is_file():
                    errors.append(f"{label}: Rust feature dispatch source does not exist: {source!r}")
                elif not verify_csharp_java_feature_dispatch(item, evidence, row.get("rust_sources") or []):
                    errors.append(f"{label}: current SDK body does not reach its mapped Rust feature dispatch")
            else:
                errors.append(f"{label}: unknown method invocation evidence kind")
    return errors


@lru_cache(maxsize=None)
def method_bodies(path: Path, name: str) -> list[str]:
    """Return bodies of public C#/Java methods/constructors with this name.

    This intentionally narrow source scanner is evidence tooling, not a full
    language parser. It recognizes ordinary brace bodies and expression bodies.
    """
    try:
        text = source_text(path)
    except OSError:
        return []
    # Include package-private Java helpers as well as explicitly accessible
    # C#/Java methods. Calls at statement starts are harmless: they have no
    # method body after the closing parenthesis and are discarded below.
    pattern = re.compile(rf"(?m)^\s*(?:(?:public|protected|internal|private)\s+)?[^;{{}}]*?\b{re.escape(name)}\s*\(")
    bodies: list[str] = []
    for match in pattern.finditer(text):
        open_paren = text.rfind("(", match.start(), match.end())
        depth = 0
        close_paren = -1
        for idx in range(open_paren, len(text)):
            if text[idx] == "(":
                depth += 1
            elif text[idx] == ")":
                depth -= 1
                if depth == 0:
                    close_paren = idx
                    break
        if close_paren < 0:
            continue
        cursor = close_paren + 1
        # Java permits a throws clause between the parameter list and body;
        # C# also has return/type syntax there. Find the first body delimiter,
        # while ignoring a terminating semicolon or expression-bodied arrow.
        arrow = text.find("=>", cursor)
        brace = text.find("{", cursor)
        semicolon = text.find(";", cursor)
        if arrow >= 0 and (brace < 0 or arrow < brace) and (semicolon < 0 or arrow < semicolon):
            end = text.find(";", arrow)
            bodies.append(text[cursor:end if end >= 0 else len(text)])
        elif brace >= 0 and (semicolon < 0 or brace < semicolon):
            depth = 1
            end = brace + 1
            while end < len(text) and depth:
                if text[end] == "{":
                    depth += 1
                elif text[end] == "}":
                    depth -= 1
                end += 1
            bodies.append(text[brace:end])
    return bodies


def split_parameters(parameters: str) -> list[str]:
    """Split a C#/Java parameter list without splitting generic type commas."""
    parts: list[str] = []
    start = 0
    angles = brackets = parens = braces = 0
    for index, char in enumerate(parameters):
        if char == "<": angles += 1
        elif char == ">": angles = max(0, angles - 1)
        elif char == "[": brackets += 1
        elif char == "]": brackets = max(0, brackets - 1)
        elif char == "(": parens += 1
        elif char == ")": parens = max(0, parens - 1)
        elif char == "{": braces += 1
        elif char == "}": braces = max(0, braces - 1)
        elif char == "," and angles == brackets == parens == braces == 0:
            parts.append(parameters[start:index].strip())
            start = index + 1
    tail = parameters[start:].strip()
    if tail:
        parts.append(tail)
    return parts


@lru_cache(maxsize=None)
def method_declarations(path: Path, name: str) -> list[dict]:
    """Return method bodies with their exact source parameter names and types."""
    try:
        text = source_text(path)
    except OSError:
        return []
    pattern = re.compile(rf"(?m)^\s*(?:(?:public|protected|internal|private)\s+)?[^;{{}}]*?\b{re.escape(name)}\s*\(")
    class_ranges = []
    for class_match in re.finditer(r"\b(?:class|interface|record|struct)\s+([A-Za-z_]\w*)", text):
        opening = text.find("{", class_match.end())
        semicolon = text.find(";", class_match.end(), opening if opening >= 0 else len(text))
        if opening < 0 or semicolon >= 0:
            continue
        depth = 1
        end = opening + 1
        while end < len(text) and depth:
            if text[end] == "{": depth += 1
            elif text[end] == "}": depth -= 1
            end += 1
        if depth == 0:
            class_ranges.append((opening, end, class_match.group(1)))
    declarations = []
    for match in pattern.finditer(text):
        open_paren = text.rfind("(", match.start(), match.end())
        name_start = text.rfind(name, match.start(), open_paren)
        line_start = text.rfind("\n", 0, name_start) + 1
        declaration_head = text[line_start:open_paren]
        code_head = re.sub(r"/\*[\s\S]*?\*/|//[^\n]*", " ", declaration_head)
        if re.search(r"\b(?:return|await|throw|new|if|while|switch)\b|=", code_head):
            continue
        if not code_head.strip() or code_head.rstrip().endswith("."):
            continue
        depth = 0
        close_paren = -1
        for idx in range(open_paren, len(text)):
            if text[idx] == "(": depth += 1
            elif text[idx] == ")":
                depth -= 1
                if depth == 0:
                    close_paren = idx
                    break
        if close_paren < 0:
            continue
        cursor = close_paren + 1
        arrow = text.find("=>", cursor)
        brace = text.find("{", cursor)
        semicolon = text.find(";", cursor)
        if arrow >= 0 and (brace < 0 or arrow < brace) and (semicolon < 0 or arrow < semicolon):
            end = text.find(";", arrow)
            body = text[cursor:end if end >= 0 else len(text)]
        elif brace >= 0 and (semicolon < 0 or brace < semicolon):
            depth = 1
            end = brace + 1
            while end < len(text) and depth:
                if text[end] == "{": depth += 1
                elif text[end] == "}": depth -= 1
                end += 1
            body = text[close_paren + 1:brace] + text[brace:end]
        else:
            continue
        raw_parameters = text[open_paren + 1:close_paren]
        parameters = []
        required_count = 0
        for raw in split_parameters(raw_parameters):
            declaration = re.sub(r"^\s*\[[^\]]+\]\s*", "", raw.split("=", 1)[0]).strip()
            if "=" not in raw:
                required_count += 1
            tokens = declaration.split()
            if not tokens:
                continue
            parameter_name = tokens[-1].lstrip("@").rstrip(",")
            parameter_type = " ".join(tokens[:-1]).strip()
            parameters.append({"name": parameter_name, "type": parameter_type})
        declarations.append({
            "signature": text[match.start():close_paren + 1].strip(),
            "parameters": parameters,
            "required_count": required_count,
            "body": body,
            "owner": min(
                (owner for start, end, owner in class_ranges if start < match.start() < end),
                key=lambda owner: next(end - start for start, end, candidate in class_ranges if candidate == owner and start < match.start() < end),
                default=None,
            ),
        })
    return declarations


def method_call_arities(body: str, name: str) -> set[int]:
    """Return argument counts for calls to a named C#/Java method helper."""
    arities = set()
    for match in re.finditer(rf"\b{re.escape(name)}\s*\(", body):
        opening = body.find("(", match.start(), match.end())
        depth = 0
        closing = -1
        for index in range(opening, len(body)):
            if body[index] == "(": depth += 1
            elif body[index] == ")":
                depth -= 1
                if depth == 0:
                    closing = index
                    break
        if closing < 0:
            continue
        args = body[opening + 1:closing].strip()
        arities.add(len(split_parameters(args)) if args else 0)
    return arities


@lru_cache(maxsize=8)
def sdk_symbol_paths(sdk: str) -> dict[str, tuple[Path, ...]]:
    """Index files containing callable spellings, avoiding full-tree scans per edge."""
    index: dict[str, list[Path]] = {}
    for path in source_files(ROOT / "sdks" / sdk):
        if any(part.lower() in {"test", "tests"} for part in path.parts):
            continue
        text = source_text(path)
        names = {match.group(1) for match in re.finditer(r"\b([A-Za-z_]\w*)\s*\(", text)}
        for name in names:
            index.setdefault(name, []).append(path)
    return {name: tuple(paths) for name, paths in index.items()}


def normalized_type_tokens(type_name: str) -> tuple[str, ...]:
    aliases = {
        "string": "String", "bool": "Boolean", "byte": "Byte", "sbyte": "SByte",
        "short": "Int16", "ushort": "UInt16", "int": "Int32", "uint": "UInt32",
        "long": "Int64", "ulong": "UInt64", "float": "Single", "double": "Double",
        "decimal": "Decimal", "object": "Object",
    }
    type_name = type_name.replace("$", ".").replace("+", ".")
    matches = list(re.finditer(r"[A-Za-z_]\w*", type_name))
    ignored = {"Nullable", "Task", "CompletionStage"}
    tokens = []
    for match in matches:
        token = match.group(0)
        suffix = type_name[match.end():]
        # Discard namespace components and CLR generic arity markers; retain
        # leaf generic names so overloads such as EvaluateCase(EvalCase) and
        # EvaluateCase(JsonElement) remain distinct.
        if suffix.startswith((".", "+")) or token in ignored or token in {"extends", "super"}:
            continue
        tokens.append(aliases.get(token.lower(), token))
    containers = {
        "Func", "Action", "Task", "ValueTask", "CompletionStage", "IEnumerable",
        "IReadOnlyList", "IReadOnlyCollection", "IReadOnlyDictionary", "List",
        "Collection", "ArrayList", "Map", "Optional", "ValueTuple", "KeyValuePair",
    }
    normalized = [token for token in tokens if token not in containers]
    return tuple(normalized)


def declaration_matches_parameters(item: dict, declaration: dict) -> bool:
    """Match a source overload to the public inventory's parameter names/types."""
    expected_type = item.get("type")
    if expected_type and declaration.get("owner"):
        if expected_type.rsplit(".", 1)[-1] != declaration["owner"].rsplit(".", 1)[-1]:
            return False
    expected = item.get("parameters") or []
    actual = declaration.get("parameters") or []
    if len(expected) != len(actual):
        return False
    for public, source in zip(expected, actual):
        if public.get("name") and source.get("name") and public["name"].lstrip("@") != source["name"].lstrip("@"):
            return False
        public_type = normalized_type_tokens(public.get("type", ""))
        source_raw_type = re.sub(
            r"\b([A-Za-z_]\w*)\s+([A-Z][A-Za-z_]\w*)(?=\s*[,)>])",
            r"\1",
            source.get("type", ""),
        )
        source_type = normalized_type_tokens(source_raw_type)
        if public_type and source_type and public_type != source_type:
            return False
    return True


def exact_sdk_declaration(item: dict, source: str, symbol: str, signature: str | None) -> dict | None:
    """Resolve one C#/Java overload using owner, public parameters and source signature."""
    declarations = method_declarations(ROOT / source, symbol)
    matches = [declaration for declaration in declarations if declaration_matches_parameters(item, declaration)]
    if signature is not None:
        matches = [declaration for declaration in matches if declaration.get("signature") == signature]
    return matches[0] if len(matches) == 1 else None


def verify_csharp_java_feature_dispatch(item: dict, evidence: dict, rust_sources: list[str]) -> bool:
    """Verify non-JSON Rust entry points or mapped feature calls for C#/Java."""
    sdk = item.get("sdk")
    source = evidence.get("source")
    symbol = evidence.get("symbol", "").split(".")[-1]
    if sdk not in {"csharp", "java"} or not isinstance(source, str) or not isinstance(symbol, str):
        return False
    sdk_path = ROOT / source
    bodies = method_bodies(sdk_path, symbol)
    if not bodies:
        return False
    rust_text = "\n".join(source_text(ROOT / path) for path in rust_sources)
    rust_dispatch = "\n".join(
        source_text(ROOT / path) for path in (
            "crates/ish-core/src/ffi/context_memory.rs",
            "crates/ish-core/src/ffi/async_jobs.rs",
            "crates/ish-core/src/ffi/persistence.rs",
            "crates/ish-core/src/ffi/workflow.rs",
            "crates/ish-core/src/ffi/c_api.rs",
        )
    )
    cap = item.get("mapping", {}).get("rust_capability")
    c_api = source_text(ROOT / "crates/ish-core/src/ffi/c_api.rs")
    sdk_client = source_text(ROOT / ("sdks/csharp/IshClient.cs" if sdk == "csharp" else "sdks/java/src/main/java/io/github/ishharness/IshClient.java"))
    joined = "\n".join(bodies)
    if cap == "workflow-graph-validation":
        return (
            ("RunWorkflowGraph" in joined or "runWorkflowGraph" in joined)
            and "ish_ffi_workflow_graph_run" in sdk_client
            and "Workflow::run_spec_json(" in c_api
            and "pub async fn run_spec_json(" in rust_text
        )
    if cap == "workflows-checkpoints-approval-resume":
        if sdk == "java" and symbol == "runHostStepSync":
            workflow_path = ROOT / "sdks/java/src/main/java/io/github/ishharness/DurableWorkflow.java"
            delegates = method_bodies(workflow_path, "runHostStep")
            return (
                "runHostStep(" in joined
                and any("runWorkflowCallbackStep(" in body for body in delegates)
                and "ish_ffi_workflow_callback_step_run" in sdk_client
                and "run_durable_step_with_store_cancelable" in c_api
            )
        call = "RunWorkflowCallbackStepAsync" if sdk == "csharp" else "runWorkflowCallbackStep"
        return (
            call in joined
            and "ish_ffi_workflow_callback_step_run" in sdk_client
            and "run_durable_step_with_store_cancelable" in c_api
        )
    if cap == "persistence-adapters":
        call = "OpenStorageConnector" if sdk == "csharp" else "openStorageConnector"
        return (
            call in joined
            and "ish_ffi_persistence_open_connector" in sdk_client
            and "SqliteWalLogger::from_connector" in c_api
        )
    if cap == "async-delegation" and sdk == "java":
        method = symbol
        operation = {"get": "async_jobs.get", "list": "async_jobs.list", "update": "async_jobs.update"}.get(method)
        store = source_text(ROOT / "sdks/java/src/main/java/io/github/ishharness/AsyncJobStore.java")
        return bool(
            operation
            and re.search(rf"\bjobs\s*\.\s*{re.escape(method)}\s*\(", joined)
            and any(names_operation(body, operation) for body in method_bodies(
                ROOT / "sdks/java/src/main/java/io/github/ishharness/AsyncJobStore.java", method
            ))
            and names_operation(store, operation)
            and operation in (rust_text + rust_dispatch)
        )
    if cap == "skills-progressive-activation":
        operations = [op for body in bodies for op in operations_named(body, "skills.")]
        return bool(operations and any(operation in (rust_text + rust_dispatch) for operation in operations))
    return False


def method_call_evidence(item: dict, sdk_paths: list[Path], all_sources: dict[str, list[Path]], operations: set[str]) -> dict:
    """Find direct or bounded named SDK delegation evidence for C#/Java rows."""
    cap = (item.get("mapping") or {}).get("rust_capability")
    if cap not in operations:
        return {"kind": "rust_feature_dispatch", "feature": cap,
                "source": sdk_paths[0].relative_to(ROOT).as_posix(), "symbol": item.get("public_path", "")}
    sdk = item["sdk"]
    name = item.get("name", "")
    public_path = item.get("public_path", "")
    if item.get("kind") == "constructor" and name in {"PlanStep", "EnvironmentFingerprint"}:
        source = next((path for path in sdk_paths if path.is_file()), None)
        if source is not None:
            return {"kind": "host_dto_conversion", "operation": cap,
                    "source": source.relative_to(ROOT).as_posix(), "symbol": name}
    if sdk == "java" and item.get("type") == "McpServer" and name == "runStdio":
        source = ROOT / "sdks/java/src/main/java/io/github/ishharness/McpServer.java"
        protocol_source = ROOT / "sdks/java/src/main/java/io/github/ishharness/McpProtocol.java"
        return {"kind": "host_transport_adapter", "operation": cap,
                "source": source.relative_to(ROOT).as_posix(),
                "protocol_source": protocol_source.relative_to(ROOT).as_posix()}
    direct: list[tuple[Path, str]] = []
    declarations = [
        (path, declaration)
        for path in sdk_paths
        for declaration in method_declarations(path, name)
        if declaration_matches_parameters(item, declaration)
    ]
    bodies = [(path, declaration["body"]) for path, declaration in declarations]
    for path, body in bodies:
        if names_operation(body, cap):
            direct.append((path, name))
    if direct:
        path, symbol = direct[0]
        declaration = next((decl for source, decl in declarations if source == path), None)
        return {"kind": "direct_operation", "operation": cap,
                "source": path.relative_to(ROOT).as_posix(), "symbol": symbol,
                "source_signature": declaration.get("signature") if declaration else None,
                "parameter_count": len(declaration.get("parameters", [])) if declaration else None}

    # Walk named helpers across SDK source files. A fixed one-hop search missed
    # ordinary wrappers such as ValidateBind -> ValidateBindOptions ->
    # ValidateBindPlan -> server.validate_bind.
    queue = []
    for path, declaration in declarations:
        queue.append((path, name, declaration["signature"], declaration["body"], [{
            "source": path.relative_to(ROOT).as_posix(),
            "symbol": name,
            "owner": declaration.get("owner"),
            "source_signature": declaration["signature"],
            "parameter_count": len(declaration["parameters"]),
        }]))
    seen = {
        (node["source"], node["symbol"], node.get("source_signature"), node.get("owner"))
        for _, _, _, _, chain in queue for node in chain
    }
    while queue:
        current_path, current_symbol, current_signature, body, chain = queue.pop(0)
        if len(chain) >= 5:
            continue
        helpers = []
        for call in re.finditer(r"\b([A-Za-z_]\w*)\s*\(", body):
            helper = call.group(1)
            # Same-named delegation across SDK types is common (for example
            # Agent.Run -> IshClient.Run and Evaluate.FormatScoreboard ->
            # EvaluationClient.FormatScoreboard). Only exclude recursion in
            # the same source method.
            helpers.append(current_symbol if helper == "this" else helper)
        for helper in dict.fromkeys(helpers):
            current_declaration = next((decl for decl in method_declarations(current_path, current_symbol)
                                        if decl.get("signature") == current_signature), None)
            is_this_constructor = bool(
                current_declaration
                and current_symbol == current_declaration.get("owner") == helper
            )
            arities = method_call_arities(body, "this" if is_this_constructor else helper)
            for path in sdk_symbol_paths(sdk).get(helper, ()):
                helper_declarations = [
                    declaration
                    for declaration in method_declarations(path, helper)
                    if not arities or any(
                        declaration.get("required_count", len(declaration["parameters"])) <= arity <= len(declaration["parameters"])
                        for arity in arities
                    )
                ]
                for declaration in helper_declarations:
                    if path == current_path and helper == current_symbol and declaration["signature"] == current_signature:
                        continue
                    matching_arities = sorted(
                        arity for arity in arities
                        if declaration.get("required_count", len(declaration["parameters"])) <= arity <= len(declaration["parameters"])
                    )
                    key = (str(path), helper, declaration["signature"], declaration.get("owner"))
                    if key in seen:
                        continue
                    seen.add(key)
                    next_chain = [*chain, {
                        "source": path.relative_to(ROOT).as_posix(),
                        "symbol": helper,
                        "owner": declaration.get("owner"),
                        "source_signature": declaration["signature"],
                        "parameter_count": len(declaration["parameters"]),
                        "call_arity": matching_arities[0] if matching_arities else len(declaration["parameters"]),
                    }]
                    candidate = declaration["body"]
                    if names_operation(candidate, cap):
                        return {"kind": "delegated_operation", "operation": cap,
                                "source": path.relative_to(ROOT).as_posix(), "symbol": helper,
                                "delegate_chain": next_chain,
                                "source_signature": chain[0].get("source_signature")}
                    queue.append((path, helper, declaration["signature"], candidate, next_chain))
    return {"kind": "unresolved", "operation": cap,
            "source": sdk_paths[0].relative_to(ROOT).as_posix() if sdk_paths else "", "symbol": name}


def source_files(directory: Path) -> list[Path]:
    excluded = {"node_modules", "target", "bin", "obj", "dist", ".venv", "build"}
    return [
        path for path in directory.rglob("*")
        if path.is_file() and path.suffix in SOURCE_SUFFIXES
        and not excluded.intersection(path.parts)
    ]


@lru_cache(maxsize=None)
def source_text(path: Path) -> str:
    try:
        return path.read_text(errors="ignore")
    except OSError:
        return ""


def sdk_sources(item: dict, all_sources: dict[str, list[Path]]) -> list[Path]:
    sdk = item["sdk"]
    if sdk == "python":
        module = item.get("module", "")
        if module == "ish.export":
            target = item.get("target", "")
            module = target.rsplit(".", 1)[0] if "." in target else "ish"
        relative = Path("sdks/python/src") / Path(*module.split("."))
        candidates = [ROOT / relative.with_suffix(".py"), ROOT / relative / "__init__.py"]
        return [path for path in candidates if path.is_file()]
    if sdk == "typescript":
        path = ROOT / "sdks/typescript/src/index.ts"
        return [path] if path.is_file() else []

    candidates = all_sources[sdk]
    public_path = item.get("public_path", "")
    type_name = item.get("type") or item.get("name")
    if sdk == "java":
        qualified = public_path.split(".")
        package = qualified[:4] if qualified[:3] == ["io", "github", "ishharness"] else []
        # Java SDK public implementation classes follow the package/file convention.
        class_name = type_name or ""
        direct = ROOT / "sdks/java/src/main/java/io/github/ishharness" / f"{class_name}.java"
        if direct.is_file():
            return [direct]
    needle = type_name or ""
    if not needle:
        return []
    # Type-to-file lookup is exact when names follow the SDK's public type
    # convention; retain all exact declaration hits for partial classes.
    # C# public delegates are host callback types. Their generated Invoke
    # members have no hand-written body, but the delegate declaration is the
    # concrete SDK source and must resolve just like a class declaration.
    declaration_kinds = r"class|interface|struct|record|enum|type"
    pattern = re.compile(rf"\b(?:{declaration_kinds})\s+{re.escape(needle)}\b")
    if sdk == "csharp":
        delegate_pattern = re.compile(
            rf"\bdelegate\s+[\w?.<>]+\s+{re.escape(needle)}\s*\("
        )
    else:
        delegate_pattern = None
    hits = []
    for path in candidates:
        try:
            text = path.read_text(errors="ignore")
            if pattern.search(text) or (delegate_pattern and delegate_pattern.search(text)):
                hits.append(path)
        except OSError:
            pass
    if hits:
        return hits
    # A declaration may be a function or interface member rather than a type.
    name = item.get("name", "")
    if name:
        symbol = re.compile(rf"\b{re.escape(name)}\b")
        return [p for p in candidates if symbol.search(p.read_text(errors="ignore"))]
    return []


def rust_sources(item: dict, capabilities: dict, operations: set[str]) -> list[Path]:
    mapping = item["mapping"]
    cap = mapping.get("rust_capability")
    features = capabilities["feature_inventory"]
    contracts = mapping.get("contract_ids", [])
    candidates: list[str] = []
    if cap in operations:
        # ABI operations are implemented in the Rust dispatcher modules. Resolve
        # the literal operation arm rather than relying on a README/map label.
        token = f'"{cap}"'
        for path in (ROOT / "crates/ish-core/src").rglob("*.rs"):
            try:
                if token in path.read_text(errors="ignore"):
                    candidates.append(path.relative_to(ROOT).as_posix())
            except OSError:
                pass
    else:
        for feature in features:
            if feature.get("id") == cap or set(contracts).intersection(feature.get("contract_ids", [])):
                candidates.extend(feature.get("source_files", []))
                # Older feature records have a prose source field rather than
                # source_files; resolve Rust paths from that field as evidence.
                candidates.extend(re.findall(r"crates/[A-Za-z0-9_./-]+\.rs", feature.get("source", "")))
    found = []
    for raw in dict.fromkeys(candidates):
        path = ROOT / raw
        if path.is_file() and path.relative_to(ROOT).as_posix().startswith("crates/"):
            found.append(path)
    return found


def main() -> int:
    inventory = json.loads(INVENTORY.read_text())
    capabilities = json.loads(CAPABILITIES.read_text())
    operations = set(json.loads(MANIFEST.read_text())["operations"])
    call_path_doc = json.loads(CALL_PATHS.read_text())
    rust_surface = json.loads((ROOT / "sdks/conformance/rust-public-api-surface.json").read_text())
    rust_map = json.loads((ROOT / "sdks/conformance/rust-public-api-map.json").read_text())["items"]
    feature_by_id = {feature["id"]: feature for feature in capabilities["feature_inventory"]}
    feature_ids = set(feature_by_id)
    # Go, C# and Java are generated (sdks/generator): no declaration-by-declaration ownership evidence is kept for them.
    # Every file is generated except the budgeted kernel, so ownership holds by construction and is asserted below.
    all_sources = {
        sdk: source_files(ROOT / "sdks" / sdk)
        for sdk in ("python", "typescript")
    }
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import generated_sdks
    generated_problems = generated_sdks.verify()
    issues: list[str] = []
    evidence_rows = 0
    ownership_counts = Counter()
    unresolved_sdk = Counter()
    unresolved_rust = Counter()

    for item in inventory["api_items"]:
        mapping = item.get("mapping") or {}
        classification = mapping.get("classification")
        label = f"{item['sdk']}:{item.get('public_path', item.get('name'))}"
        ownership_counts[(item["sdk"], classification)] += 1
        sdk_paths = sdk_sources(item, all_sources)
        # BeginInvoke/EndInvoke are compiler-generated CLR delegate methods,
        # not SDK implementations. The callback delegate itself is the
        # permitted host-runtime surface.
        generated_delegate_member = (
            item["sdk"] == "csharp"
            and item.get("name") in {"BeginInvoke", "EndInvoke"}
            and any(token in item.get("type_identity", "") for token in ("LifecycleHook", "AsyncLifecycleHook", "HostModelProvider"))
        )
        if generated_delegate_member:
            evidence_rows += 1
            continue
        if not sdk_paths:
            unresolved_sdk[item["sdk"]] += 1
            issues.append(f"{label}: no SDK implementation source resolved")
            continue
        evidence_rows += 1
        if classification == "portable":
            rust_paths = rust_sources(item, capabilities, operations)
            if not rust_paths:
                unresolved_rust[item["sdk"]] += 1
                issues.append(f"{label}: no Rust implementation source resolved for {mapping.get('rust_capability')!r}")
        elif classification == "host-specific":
            host_contracts = set(mapping.get("host_contract_ids", []))
            known = set(feature_by_id)
            if not host_contracts or not host_contracts.issubset(known):
                issues.append(f"{label}: host behavior lacks a declared permitted adapter contract")
            else:
                for contract in host_contracts:
                    for raw in feature_by_id[contract].get("source_files", []):
                        if not (ROOT / raw).is_file():
                            issues.append(f"{label}: adapter evidence source does not exist: {raw}")
        else:
            issues.append(f"{label}: missing ownership classification")

    if len(inventory["api_items"]) != inventory["api_item_count"]:
        issues.append("inventory declaration count does not match api_items")
    if inventory.get("unmapped_api_item_count") or inventory.get("unclassified_item_count"):
        issues.append("public API inventory still has unmapped or unclassified declarations")

    rust_source_rows = 0
    for item in rust_surface.get("items", []):
        path = ROOT / item.get("source", "")
        if not path.is_file():
            issues.append(f"Rust:{item.get('crate')}::{item.get('name')}: source file missing: {item.get('source')}")
            continue
        lines = path.read_text(errors="ignore").splitlines()
        line = item.get("line")
        if not isinstance(line, int) or line < 1 or line > len(lines):
            issues.append(f"Rust:{item.get('crate')}::{item.get('name')}: invalid rustdoc source line")
        elif item.get("id") not in rust_map:
            issues.append(f"Rust:{item.get('crate')}::{item.get('name')}: declaration lacks ownership classification")
        else:
            rust_source_rows += 1

    bridge_markers = {
        "python": ("ish_invoke_json_py", "NativeRunner", "NativeSqliteWalLogger"),
        "typescript": ("invokeRustOperation", "class IshClient", "this.client.invoke"),
    }
    for sdk, markers in bridge_markers.items():
        text = "\n".join(path.read_text(errors="ignore") for path in all_sources[sdk])
        if not any(marker in text for marker in markers):
            issues.append(f"{sdk}: no Rust bridge implementation marker found")

    issues.extend(check_call_path_records(
        inventory,
        call_path_doc.get("call_paths", []),
        operations,
        feature_ids,
    ))
    for row in call_path_doc.get("call_paths", []):
        label = f"{row.get('sdk')}:{row.get('public_path')}"
        for raw in [*(row.get("sdk_sources") or []), row.get("bridge_source"), *(row.get("rust_sources") or [])]:
            if not raw or not (ROOT / raw).is_file():
                issues.append(f"{label}: call-path source does not exist: {raw}")
        bridge = BRIDGES.get(row.get("sdk"))
        if bridge:
            bridge_path = ROOT / bridge[0]
            bridge_text = bridge_path.read_text(errors="ignore") if bridge_path.is_file() else ""
            if not any(re.search(marker, bridge_text) for marker in bridge[1]):
                issues.append(f"{label}: declared Rust bridge has no expected invocation symbol")

    print(f"Owner-source links: {evidence_rows}/{len(inventory['api_items'])} SDK declarations; {rust_source_rows}/{len(rust_surface.get('items', []))} Rust declarations")
    for sdk in all_sources:
        sdk_rows = sum(n for (row_sdk, _), n in ownership_counts.items() if row_sdk == sdk)
        print(f"  {sdk}: {sdk_rows} declarations; unresolved SDK source={unresolved_sdk[sdk]}, Rust source={unresolved_rust[sdk]}")
    issues.extend(f"generated SDK coverage: {problem}" for problem in generated_problems)
    if issues:
        print(f"FAIL: {len(issues)} source ownership issues", file=sys.stderr)
        for issue in issues[:100]:
            print(f"  - {issue}", file=sys.stderr)
        if len(issues) > 100:
            print(f"  ... {len(issues) - 100} more", file=sys.stderr)
        return 1
    print(generated_sdks.SUMMARY)
    print(f"PASS: {len(call_path_doc.get('call_paths', []))} portable callable declarations have explicit SDK → bridge → Rust source records")
    print("LIMIT: verified call paths are static and bounded; this check does not model every conditional branch, dynamic dispatch target, or arbitrary runtime behavior.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
