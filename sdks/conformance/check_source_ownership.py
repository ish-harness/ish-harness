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


def python_named_callable(source: str | list[str], symbol: str, public_name: str, expected_owner: str | None):
    """Resolve a named function/lambda in its declaring class or inherited base."""
    sources = [source] if isinstance(source, str) else source
    classes: dict[str, list[str]] = {}
    aliases: dict[str, str] = {}
    candidates: list[tuple[str, ast.AST, str | None]] = []
    for text in sources:
        try:
            tree = ast.parse(text)
        except SyntaxError:
            continue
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
                if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)) and child.name == public_name:
                    candidates.append((text, child, owner))
                if isinstance(child, ast.Lambda):
                    parent = parents.get(child)
                    if isinstance(parent, ast.Call) and isinstance(parent.func, ast.Name) and parent.func.id == "staticmethod":
                        parent = parents.get(parent)
                    if isinstance(parent, (ast.Assign, ast.AnnAssign)):
                        targets = parent.targets if isinstance(parent, ast.Assign) else [parent.target]
                        names = [target.id for target in targets if isinstance(target, ast.Name)]
                        if public_name in names:
                            candidates.append((text, child, owner))
                visit(child, child_owner)

        visit(tree)
    if expected_owner is not None:
        actual_expected = aliases.get(expected_owner, expected_owner)
        class_graph = python_project_class_graph()
        class_graph.update(classes)
        candidates = [
            candidate for candidate in candidates
            if candidate[2] is not None and (
                candidate[2] == actual_expected
                or python_class_inherits(class_graph, actual_expected, candidate[2])
            )
        ]
    else:
        candidates = [candidate for candidate in candidates if candidate[2] is None]
    if len(candidates) != 1:
        return None
    text, node, _ = candidates[0]
    body = ast.get_source_segment(text, node)
    if body is None:
        return None
    return body, classes


def python_callable_invokes(body: str, callee: str) -> bool:
    """Check that a callable body actually invokes a named helper."""
    try:
        tree = ast.parse(body)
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
def python_project_class_graph() -> dict[str, list[str]]:
    """Collect class base names across the Python SDK for inherited API methods."""
    graph: dict[str, list[str]] = {}
    for path in (ROOT / "sdks/python/src/ish").rglob("*.py"):
        try:
            tree = ast.parse(path.read_text(errors="ignore"))
        except (OSError, SyntaxError):
            continue
        for node in ast.walk(tree):
            if isinstance(node, ast.ClassDef):
                graph[node.name] = [
                    base.id if isinstance(base, ast.Name) else base.attr
                    for base in node.bases
                    if isinstance(base, (ast.Name, ast.Attribute))
                ]
    return graph


def python_operation_reachable(
    source: str | list[str], public_name: str, expected_owner: str | None, operation: str
) -> bool:
    """Check an operation literal in the declared callable or its named local delegates.

    The walk follows `self.method()` calls and unique module-level helper calls in
    the same file. For chained host objects (for example `_require_open().read()`),
    it follows a uniquely named method only when no same-class target exists.
    """
    sources = [source] if isinstance(source, str) else source
    declarations: dict[tuple[str | None, str], list[ast.AST]] = {}
    globals_by_name: dict[str, list[ast.AST]] = {}
    classes: dict[str, list[str]] = {}

    def add(owner: str | None, name: str, node: ast.AST) -> None:
        declarations.setdefault((owner, name), []).append(node)
        if owner is None:
            globals_by_name.setdefault(name, []).append(node)

    def visit_scope(node: ast.AST, owner: str | None = None) -> None:
        for child in ast.iter_child_nodes(node):
            if isinstance(child, ast.ClassDef):
                classes[child.name] = [
                    base.id if isinstance(base, ast.Name) else base.attr
                    for base in child.bases
                    if isinstance(base, (ast.Name, ast.Attribute))
                ]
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
        if any(isinstance(part, ast.Constant) and part.value == operation for part in ast.walk(node)):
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
                indexed.setdefault(name, []).append((body, owner or "", str(path.relative_to(ROOT))))
        else:
            for name, declarations in typescript_callable_bodies(str(path)).items():
                for header, body, owner in declarations:
                    indexed.setdefault(name, []).append((body, owner or "", str(path.relative_to(ROOT))))
    return indexed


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
        if f'"{operation}"' in current or f'`{operation}`' in current:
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


def verify_rust_feature_dispatch(sdk: str, item: dict, body: str) -> bool:
    """Verify known Rust-native dispatch families that do not use JSON operations."""
    public_path = item.get("public_path", "")
    capability = (item.get("mapping") or {}).get("rust_capability")
    name = (item.get("name") or "").lower()
    node = source_text(ROOT / "crates/ish-node/src/lib.rs")
    c_api = source_text(ROOT / "crates/ish-core/src/ffi/c_api.rs")
    workflows = source_text(ROOT / "crates/ish-workflows/src/lib.rs")
    if capability == "agent.run" and sdk == "typescript":
        entries = {
            "runAgentJson": ("run_agent_json", "execute_run"),
            "runAgentJsonWithCallbacks": ("run_agent_json_with_callbacks", "execute_run"),
            "runAgentJsonWithModelCallback": ("run_agent_json_with_model_callback", "execute_run"),
            "streamAgentJson": ("stream_agent_json", "execute_run"),
            "streamAgentJsonWithCallbacks": ("stream_agent_json_with_callbacks", "execute_run"),
            "streamAgentJsonWithModelCallback": ("stream_agent_json_with_model_callback", "execute_run"),
            "streamAgentSyncJson": ("stream_agent_sync_json", "stream_agent_sync_inner"),
            "streamAgentSyncCancelableJson": ("stream_agent_sync_cancelable_json", "stream_agent_sync_inner"),
        }
        for js_name, (rust_name, delegated) in entries.items():
            if js_name not in body:
                continue
            fn_body = named_brace_body(node, f"pub fn {rust_name}(")
            delegated_body = named_brace_body(node, f"async fn {delegated}(") or named_brace_body(node, f"fn {delegated}(")
            if not fn_body or not delegated_body:
                return False
            if delegated == "execute_run":
                return "prepare_run" in fn_body and "execute_run(" in fn_body and "run_with_history_events_typed" in delegated_body
            return delegated in fn_body and "run_with_history_events_typed" in delegated_body
    if capability in {"workflow.graph.validate", "workflow-graph-validation"} and name.lower() == "run":
        rust_runner = (
            "pub async fn run_spec_json(" in workflows
            and "Workflow::run_spec_json(" in c_api
        )
        if sdk == "typescript" and "runWorkflowGraphJson" in body:
            fn_body = named_brace_body(node, "pub fn run_workflow_graph_json(")
            return bool(fn_body and "Workflow::run_spec_json(" in fn_body and rust_runner)
        if sdk == "go" and "runWorkflowGraph" in body:
            go_bridge = source_text(ROOT / "sdks/go/ffi.go")
            go_c = source_text(ROOT / "sdks/go/bridge.c")
            fn_body = named_brace_body(c_api, "pub unsafe extern \"C\" fn ish_ffi_workflow_graph_run(")
            return (
                "ish_go_workflow_graph_run" in go_bridge
                and "ish_ffi_workflow_graph_run" in go_c
                and fn_body is not None
                and "Workflow::run_spec_json(" in fn_body
                and rust_runner
            )
        if sdk == "csharp" and "RunWorkflowGraph" in body:
            sdk_client = source_text(ROOT / "sdks/csharp/IshClient.cs")
            return "ish_ffi_workflow_graph_run" in sdk_client and rust_runner
        if sdk == "java" and "runWorkflowGraph" in body:
            sdk_client = source_text(ROOT / "sdks/java/src/main/java/io/github/ishharness/IshClient.java")
            return "ish_ffi_workflow_graph_run" in sdk_client and rust_runner
    if capability == "workflows-checkpoints-approval-resume" and name == "runhoststep":
        if sdk == "typescript" and "runWorkflowCallbackStepJson" in body:
            return "run_durable_step_with_store_cancelable" in node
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
            return "ish_core::ffi::ish_invoke_json" in node
        if "runTransactionalSideEffectJson" in body:
            return "ish_ffi_transactional_side_effect_run" in node and "run_transactional_side_effect_json" in node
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
                    callable_found = python_named_callable(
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
            elif kind in {"pyo3_to_rust_method", "python_pyo3_class_method"}:
                binding = detail.get("binding")
                if not isinstance(binding, dict) or not isinstance(binding.get("source"), str) or not (ROOT / binding["source"]).is_file():
                    errors.append(f"{label}: Python evidence lacks a valid Rust binding source")
                else:
                    bridge = source_text(ROOT / binding["source"])
                    rust_symbol = binding.get("symbol")
                    if not isinstance(rust_symbol, str) or "::" not in rust_symbol:
                        errors.append(f"{label}: Python Rust binding evidence has no qualified method: {rust_symbol!r}")
                    else:
                        impl_type, method = rust_symbol.rsplit("::", 1)
                        binding_body = rust_impl_method_body(bridge, impl_type, method)
                        if binding_body is None:
                            errors.append(f"{label}: recorded PyO3 method {rust_symbol!r} was not found in its impl block")
                        for core_call in binding.get("core_calls") or []:
                            if not isinstance(core_call, str):
                                continue
                            parts = re.split(r"::|\.", core_call)
                            leaf = parts[-1]
                            # The audit evidence also records types, enum variants,
                            # and constants in `core_calls`. Only verify callable
                            # expressions here; uppercase terminal identifiers are
                            # data references, not function calls.
                            if not leaf or leaf[0].isupper() or leaf.isupper():
                                continue
                            if len(parts) < 2:
                                call_pattern = rf"\b{re.escape(leaf)}\s*\("
                            elif "::" in core_call:
                                call_pattern = rf"\b{re.escape(parts[-2])}\s*::\s*{re.escape(leaf)}\s*\("
                            else:
                                call_pattern = rf"\b{re.escape(parts[-2])}\s*\.\s*{re.escape(leaf)}\s*\("
                            if binding_body is None or not re.search(call_pattern, binding_body):
                                errors.append(f"{label}: recorded Rust core call {core_call!r} is absent from {rust_symbol} body")
                        if kind == "python_pyo3_class_method":
                            py_symbol = detail.get("python_symbol")
                            py_owner = detail.get("python_owner")
                            py_name = item.get("name", "")
                            py_sources = [source_text(ROOT / current) for current in (sdk_sources or [])]
                            py_callable = python_named_callable(py_sources, py_name, py_name, py_owner)
                            if py_callable is None:
                                errors.append(f"{label}: Python class method {py_owner}.{py_name} is absent or ambiguous")
                            elif py_symbol == "NativeMetrics" and not re.search(r"\bNativeMetrics\s*\(", py_callable[0]):
                                errors.append(f"{label}: Python wrapper does not construct the recorded PyO3 class")
                            elif py_symbol != "NativeMetrics" and not re.search(rf"\b(?:self\.)?_native\.{re.escape(str(py_symbol))}\s*\(", py_callable[0]):
                                errors.append(f"{label}: Python wrapper does not call the recorded PyO3 method {py_symbol!r}")
            elif kind == "pyo3_free_function":
                binding = detail.get("binding")
                if not isinstance(binding, dict):
                    errors.append(f"{label}: Python free-function evidence has no PyO3 binding")
                    continue
                binding_source = binding.get("source")
                rust_symbol = binding.get("symbol")
                source = detail.get("source")
                python_symbol = detail.get("symbol")
                if not isinstance(binding_source, str) or not (ROOT / binding_source).is_file():
                    errors.append(f"{label}: Python free-function binding source is missing")
                    continue
                binding_body = rust_free_function_body(source_text(ROOT / binding_source), str(rust_symbol))
                if binding_body is None:
                    errors.append(f"{label}: PyO3 free function {rust_symbol!r} was not found in Rust source")
                py_body = python_named_callable([source_text(ROOT / str(source))], str(python_symbol), str(python_symbol), None)
                if py_body is None or not re.search(rf"_ish_core\.{re.escape(str(rust_symbol))}\s*\(", py_body[0]):
                    errors.append(f"{label}: Python helper does not call the recorded PyO3 free function {rust_symbol!r}")
            elif kind == "pyo3_class_method":
                binding = detail.get("binding")
                if not isinstance(binding, dict):
                    errors.append(f"{label}: Python direct PyO3 class evidence has no binding record")
                    continue
                binding_source = binding.get("source")
                rust_symbol = binding.get("symbol")
                if not isinstance(binding_source, str) or not (ROOT / binding_source).is_file():
                    errors.append(f"{label}: Python PyO3 class binding source does not exist: {binding_source!r}")
                    continue
                if not isinstance(rust_symbol, str) or "::" not in rust_symbol:
                    errors.append(f"{label}: Python PyO3 class evidence has no qualified Rust binding method")
                    continue
                impl_type, method = rust_symbol.rsplit("::", 1)
                expected_method = "new" if item.get("kind") == "constructor" else item.get("name")
                if method != expected_method:
                    errors.append(f"{label}: PyO3 method {method!r} does not match the public declaration {expected_method!r}")
                binding_text = source_text(ROOT / binding_source)
                class_name = item.get("type") or item.get("name")
                class_pattern = rf"#\[pyclass\s*\(\s*name\s*=\s*\"{re.escape(str(class_name))}\"\s*\)\][\s\S]{{0,300}}?pub\s+struct\s+{re.escape(impl_type)}\b"
                if not re.search(class_pattern, binding_text):
                    errors.append(f"{label}: Rust PyO3 class {impl_type!r} is not exported with the public Python name {class_name!r}")
                binding_body = rust_impl_method_body(binding_text, impl_type, method)
                if binding_body is None:
                    errors.append(f"{label}: PyO3 class method {rust_symbol!r} is absent from its impl block")
                module_source = ROOT / "crates/ish-py/src/lib.rs"
                if not module_source.is_file() or not re.search(
                    rf"add_class\s*::\s*<\s*{re.escape(impl_type)}\s*>\s*\(\s*\)",
                    source_text(module_source),
                ):
                    errors.append(f"{label}: PyO3 class {impl_type!r} is not registered in the extension module")
                for core_call in binding.get("core_calls") or []:
                    if not isinstance(core_call, str):
                        continue
                    parts = re.split(r"::|\.", core_call)
                    leaf = parts[-1]
                    if "::" in core_call and len(parts) >= 2:
                        pattern = rf"\b{re.escape(parts[-2])}\s*::\s*{re.escape(leaf)}\s*\("
                    elif "." in core_call and len(parts) >= 2:
                        pattern = rf"\b{re.escape(parts[-2])}\s*\.\s*{re.escape(leaf)}\s*\("
                    else:
                        pattern = rf"\b{re.escape(leaf)}\s*\("
                    if binding_body is None or not re.search(pattern, binding_body):
                        errors.append(f"{label}: Rust core call {core_call!r} is absent from {rust_symbol}")
            elif kind == "direct_pyo3_binding":
                if not isinstance(detail.get("symbol"), str) or not detail.get("symbol"):
                    errors.append(f"{label}: Python bridge evidence lacks its implementation symbol")
                symbol = detail.get("symbol", "").rsplit(".", 1)[-1]
                source_paths = list(dict.fromkeys([*(sdk_sources or []), source]))
                source_code = [source_text(ROOT / current) for current in source_paths]
                callable_found = python_named_callable(
                    source_code, symbol, item.get("name", ""), item.get("type")
                )
                body = callable_found[0] if callable_found else None
                call_path = detail.get("path") or []
                if call_path and call_path[0] != label:
                    errors.append(f"{label}: Python PyO3 trace does not start at the declared callable")
                for helper in call_path[1:]:
                    helper_name = helper.rsplit(".", 1)[-1]
                    helper_owner = helper.rsplit(".", 1)[0].rsplit(".", 1)[-1] if "." in helper else None
                    if not body or not python_callable_invokes(body, helper_name):
                        errors.append(f"{label}: declared Python call-path hop {helper!r} is not called by its predecessor")
                        body = None
                        break
                    helper_body = python_unique_callable_by_name(
                        source_text(ROOT / source), helper_name, helper_owner
                    )
                    if helper_body is None:
                        errors.append(f"{label}: declared Python call-path helper {helper!r} is ambiguous or absent")
                        body = None
                        break
                    body = helper_body
                if not body or not re.search(rf"\b{re.escape(symbol)}\s*\(", body):
                    errors.append(f"{label}: exact declared Python callable/helper path does not invoke PyO3 symbol {symbol!r}")
                py_sources = list((ROOT / "crates/ish-py/src").rglob("*.rs"))
                pyfunction_body = None
                for path in py_sources:
                    rust_source = source_text(path)
                    body_candidate = rust_free_function_body(rust_source, symbol)
                    if body_candidate is None:
                        continue
                    declaration = re.search(rf"\bfn\s+{re.escape(symbol)}\b", rust_source)
                    prefix = rust_source[max(0, declaration.start() - 180):declaration.start()] if declaration else ""
                    if "#[pyfunction" in prefix:
                        pyfunction_body = body_candidate
                        break
                if pyfunction_body is None:
                    errors.append(f"{label}: PyO3 function {symbol!r} is absent from crates/ish-py")
                for core_call in detail.get("core_calls") or []:
                    if not isinstance(core_call, str):
                        continue
                    leaf = core_call.rsplit("::", 1)[-1].rsplit(".", 1)[-1]
                    if not pyfunction_body or not re.search(rf"\b{re.escape(leaf)}\s*\(", pyfunction_body):
                        errors.append(f"{label}: recorded core call {core_call!r} is absent from the exact PyO3 function body")
                operation = detail.get("operation")
                if operation and (not pyfunction_body or json.dumps(operation)[1:-1] not in pyfunction_body):
                    errors.append(f"{label}: mapped Rust ABI operation {operation!r} is absent from the exact PyO3 function body")
            elif kind == "python_inherited_method":
                symbol = detail.get("symbol", "")
                operation = detail.get("operation")
                if not symbol or not detail.get("trace") or symbol not in source_text(ROOT / source):
                    errors.append(f"{label}: inherited Python method evidence lacks its actual implementation and delegation trace")
                if operation not in operations or operation != cap or operation not in source_text(ROOT / source):
                    errors.append(f"{label}: inherited Python method does not call its mapped Rust operation {operation!r}")
            elif kind in {"rust_bridge", "rust_bridge_via_persistence", "rust_bridge_with_host_callback_adapter", "rust_state_machine_host_callback_bridge", "rust_callback_bridge", "rust_persistence_adapter", "rust_persistence_adapter_with_local_precondition"}:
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
                    adapter_source = source_text(ROOT / "crates/ish-py/src/persistence_bindings.rs")
                    if not all(token in body for token in (
                        "workflow_graph_run_py", "workflow_sequence_run_py",
                        "run_sync", "dispatch",
                    )):
                        errors.append(f"{label}: workflow run body does not prove Rust execution plus host callback dispatch")
                    if not all(token in adapter_source for token in (
                        "ish_workflows::run_sequence_cancelable",
                        "Workflow::run_spec_json",
                    )):
                        errors.append(f"{label}: PyO3 workflow adapter does not reach the Rust workflow engine")
                elif (
                    kind == "rust_runner_with_host_callback_adapter"
                    and item.get("public_path") == "ish.primitives.agent.Agent.run"
                ):
                    agent_source = source_text(ROOT / "sdks/python/src/ish/primitives/agent.py")
                    runner_source = source_text(ROOT / "sdks/python/src/ish/primitives/runner.py")
                    binding_source = source_text(ROOT / "crates/ish-py/src/runner_bindings.rs")
                    agent_body = python_named_callable([agent_source], "run", "run", "Agent")
                    runner_body = python_named_callable([runner_source], "run", "run", "Runner")
                    if agent_body is None or "self.runner.run(" not in agent_body[0]:
                        errors.append(f"{label}: Agent.run does not delegate execution to Runner.run")
                    if runner_body is None or "_build_native_runner(" not in runner_body[0] or "nr.run_sync(" not in runner_body[0]:
                        errors.append(f"{label}: Runner.run does not reach the PyO3 NativeRunner")
                    if "CoreRunner::with_config" not in binding_source or "run_with_history_events_typed(" not in binding_source:
                        errors.append(f"{label}: PyO3 NativeRunner does not dispatch through Rust CoreRunner")
                if kind == "rust_persistence_adapter_with_local_precondition" and not detail.get("trace", "").startswith("Calls persistence"):
                    errors.append(f"{label}: Python persistence adapter has an unreviewed local precondition")
            elif kind not in {"host_callback_protocol", "host_resource_lifecycle", "host_async_stream_adapter", "host_filesystem_adapter", "resource_lifecycle_glue", "host_dto_serialization", "compatibility_noop", "portable_descriptor_builder", "portable_descriptor_alias", "portable_descriptor_builder_with_host_callback", "rust_runner_with_host_callback_adapter"}:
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
                if not any(f'"{cap}"' in body or f"`{cap}`" in body for body in callable_bodies):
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
                if not verified_native and item.get("sdk") == "typescript" and item.get("public_path") in {
                    "ish.Agent.run", "ish.Agent.stream"
                }:
                    source_path = ROOT / "sdks/typescript/src/index.ts"
                    source_text_ts = source_text(source_path)
                    method_name = item.get("name")
                    methods = typescript_callable_bodies(str(source_path)).get(method_name or "", [])
                    ts_agent_methods = [
                        body for _signature, body, owner in methods if owner == "Agent"
                    ]
                    planner_body = named_brace_body(source_text_ts, "function planAgentRequest(")
                    node_source = source_text(ROOT / "crates/ish-node/src/lib.rs")
                    addon_name = "runAgentJson" if method_name == "run" else "streamAgentJson"
                    verified_native = bool(
                        len(ts_agent_methods) == 1
                        and "planAgentRequest(" in ts_agent_methods[0]
                        and addon_name in ts_agent_methods[0]
                        and planner_body
                        and '"agent.request.plan"' in planner_body
                        and "fn prepare_run_with_model(" in node_source
                        and "fn execute_run(" in node_source
                        and "run_with_history_events_typed(" in node_source
                    )
                if not verified_native:
                    errors.append(f"{label}: no verified native Rust feature-dispatch path for {cap!r}")
            if cap in operations and detail.get("kind") not in {"staged_dto", "direct_operation_call"}:
                verified = bool(
                    cap in capabilities
                    and detail.get("kind") == "native_ffi_entrypoint"
                    and item.get("sdk") == "typescript"
                    and item.get("public_path") in {"ish.Agent.run", "ish.Agent.stream"}
                )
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
                elif not isinstance(protocol_source, str) or not (ROOT / protocol_source).is_file() or '"mcp.server.dispatch"' not in source_text(ROOT / protocol_source):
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
                            elif f'"{operation}"' not in declaration["body"]:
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
                        elif f'"{operation}"' not in declaration["body"]:
                            errors.append(f"{label}: exact direct-operation overload {symbol} does not contain {operation!r}")
                    elif not any(f'"{operation}"' in body for body in method_bodies(evidence_path, symbol)):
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
                        if not step_decl or not called or not isinstance(step_operation, str) or f'"{step_operation}"' not in step_decl["body"]:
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
            and any(operation in body for body in method_bodies(
                ROOT / "sdks/java/src/main/java/io/github/ishharness/AsyncJobStore.java", method
            ))
            and operation in store
            and operation in (rust_text + rust_dispatch)
        )
    if cap == "skills-progressive-activation":
        operations = [match.group(1) for body in bodies for match in re.finditer(r'"(skills\.[a-z0-9_.]+)"', body)]
        return bool(operations and any(operation in (rust_text + rust_dispatch) for operation in operations))
    return False


def method_call_evidence(item: dict, sdk_paths: list[Path], all_sources: dict[str, list[Path]], operations: set[str]) -> dict:
    """Find direct or bounded named SDK delegation evidence for C#/Java rows."""
    cap = (item.get("mapping") or {}).get("rust_capability")
    if cap not in operations:
        return {"kind": "rust_feature_dispatch", "feature": cap,
                "source": str(sdk_paths[0].relative_to(ROOT)), "symbol": item.get("public_path", "")}
    sdk = item["sdk"]
    name = item.get("name", "")
    public_path = item.get("public_path", "")
    if item.get("kind") == "constructor" and name in {"PlanStep", "EnvironmentFingerprint"}:
        source = next((path for path in sdk_paths if path.is_file()), None)
        if source is not None:
            return {"kind": "host_dto_conversion", "operation": cap,
                    "source": str(source.relative_to(ROOT)), "symbol": name}
    if sdk == "java" and item.get("type") == "McpServer" and name == "runStdio":
        source = ROOT / "sdks/java/src/main/java/io/github/ishharness/McpServer.java"
        protocol_source = ROOT / "sdks/java/src/main/java/io/github/ishharness/McpProtocol.java"
        return {"kind": "host_transport_adapter", "operation": cap,
                "source": str(source.relative_to(ROOT)),
                "protocol_source": str(protocol_source.relative_to(ROOT))}
    direct: list[tuple[Path, str]] = []
    declarations = [
        (path, declaration)
        for path in sdk_paths
        for declaration in method_declarations(path, name)
        if declaration_matches_parameters(item, declaration)
    ]
    bodies = [(path, declaration["body"]) for path, declaration in declarations]
    operation_token = f'"{cap}"'
    for path, body in bodies:
        if operation_token in body:
            direct.append((path, name))
    if direct:
        path, symbol = direct[0]
        declaration = next((decl for source, decl in declarations if source == path), None)
        return {"kind": "direct_operation", "operation": cap,
                "source": str(path.relative_to(ROOT)), "symbol": symbol,
                "source_signature": declaration.get("signature") if declaration else None,
                "parameter_count": len(declaration.get("parameters", [])) if declaration else None}

    # Walk named helpers across SDK source files. A fixed one-hop search missed
    # ordinary wrappers such as ValidateBind -> ValidateBindOptions ->
    # ValidateBindPlan -> server.validate_bind.
    queue = []
    for path, declaration in declarations:
        queue.append((path, name, declaration["signature"], declaration["body"], [{
            "source": str(path.relative_to(ROOT)),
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
                        "source": str(path.relative_to(ROOT)),
                        "symbol": helper,
                        "owner": declaration.get("owner"),
                        "source_signature": declaration["signature"],
                        "parameter_count": len(declaration["parameters"]),
                        "call_arity": matching_arities[0] if matching_arities else len(declaration["parameters"]),
                    }]
                    candidate = declaration["body"]
                    if operation_token in candidate:
                        return {"kind": "delegated_operation", "operation": cap,
                                "source": str(path.relative_to(ROOT)), "symbol": helper,
                                "delegate_chain": next_chain,
                                "source_signature": chain[0].get("source_signature")}
                    queue.append((path, helper, declaration["signature"], candidate, next_chain))
    return {"kind": "unresolved", "operation": cap,
            "source": str(sdk_paths[0].relative_to(ROOT)) if sdk_paths else "", "symbol": name}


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
                    candidates.append(str(path.relative_to(ROOT)))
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
        if path.is_file() and str(path.relative_to(ROOT)).startswith("crates/"):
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
    all_sources = {
        sdk: source_files(ROOT / "sdks" / sdk)
        for sdk in ("python", "typescript", "go", "csharp", "java")
    }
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
        "go": ("Invoke(", "func invoke", "ish_ffi_call"),
        "csharp": ("Call(string operation", "ish_ffi_call", "IshClient"),
        "java": ("JsonNode invoke", "ish_ffi_call", "class IshClient"),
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
    if issues:
        print(f"FAIL: {len(issues)} source ownership issues", file=sys.stderr)
        for issue in issues[:100]:
            print(f"  - {issue}", file=sys.stderr)
        if len(issues) > 100:
            print(f"  ... {len(issues) - 100} more", file=sys.stderr)
        return 1
    print(f"PASS: {len(call_path_doc.get('call_paths', []))} portable callable declarations have explicit SDK → bridge → Rust source records")
    print("LIMIT: verified call paths are static and bounded; this check does not model every conditional branch, dynamic dispatch target, or arbitrary runtime behavior.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
