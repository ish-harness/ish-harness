#!/usr/bin/env python3
"""Require host SDKs to expose the shared portable ABI families.

This is a drift guard, not proof of runtime reachability. The source ownership
and behavioral conformance gates separately verify implementations and call
paths. Tests and documentation are excluded so only shipping SDK source counts.
"""

from __future__ import annotations

import sys
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

try:
    from tree_sitter_language_pack import get_parser
except ImportError:  # pragma: no cover - local bootstrap path
    import subprocess

    raise SystemExit(
        subprocess.call(
            [
                "uv",
                "run",
                "--directory",
                str(ROOT / "sdks/python"),
                "--extra",
                "dev",
                "python",
                str(Path(__file__).resolve()),
                *sys.argv[1:],
            ]
        )
    )

SDK_ROOTS = {
    "python": ROOT / "sdks/python/src/ish",
    "typescript": ROOT / "sdks/typescript/src",
    "go": ROOT / "sdks/go",
    "csharp": ROOT / "sdks/csharp",
    "java": ROOT / "sdks/java/src/main/java",
}
SUFFIXES = {".py", ".ts", ".go", ".cs", ".java"}
EXCLUDED_PARTS = {"test", "tests", "target", "bin", "obj", "node_modules"}

REQUIRED_OPERATIONS = (
    "a2a.create",
    "a2a.clear",
    "a2a.endpoint.register",
    "a2a.endpoint.unregister",
    "a2a.history",
    "a2a.message.create",
    "a2a.message.append",
    "a2a.message.route",
    "acp.create",
    "acp.handle_rpc",
    "acp.session_status",
    "acp.complete_turn",
    "context.compact_messages",
    "context.offload_output",
    "context.agent_tools",
    "approval.resume.history",
    "approval.resume.inspect",
    "approval.resume.settle",
    "server.validate_bind",
    "server.validate_request",
    "server.route",
    "server.response_plan",
    "server.stream_plan",
    "server.stream_record",
    "server.notify_webhook",
)


def sdk_source(root: Path):
    for path in sorted(root.rglob("*")):
        if path.suffix not in SUFFIXES or EXCLUDED_PARTS.intersection(path.parts):
            continue
        yield path


def without_comments(sdk: str, source: str) -> str:
    """Keep operation string literals while excluding comment-only claims."""
    raw = source.encode("utf-8")
    tree = get_parser(sdk).parse(raw)
    spans = []
    pending = [tree.root_node]
    while pending:
        node = pending.pop()
        pending.extend(node.named_children)
        if node.type == "comment":
            spans.append((node.start_byte, node.end_byte))
    for start, end in spans:
        raw = raw[:start] + b" " * (end - start) + raw[end:]
    return raw.decode("utf-8", "replace")


def operation_reaches_binding(sdk: str, root: Path, operation: str) -> bool:
    """Require each operation literal and a native bridge call in one callable.

    A package-wide string search can be satisfied by a dead constant or an
    unrelated method. Keep the drift check tied to an executable wrapper body.
    The ownership inventory separately traces that callable to the shared Rust
    implementation.
    """
    callable_nodes = {
        "python": {"function_definition"},
        "typescript": {"function_declaration", "method_definition"},
        "go": {"function_declaration", "method_declaration"},
        "csharp": {"method_declaration", "constructor_declaration"},
        "java": {"method_declaration", "constructor_declaration"},
    }[sdk]
    bridge_markers = {
        "python": ("_ish_core.", "_rust_operation(", "_invoke("),
        "typescript": (".invoke", "invoke("),
        "go": (".Invoke(", "Invoke(", ".InvokeRaw("),
        # Generic C# helper calls appear as ``Call<T>(...)`` in source.
        "csharp": (".Call(", "Call(", "Call<", ".Invoke("),
        "java": (".invoke(", "invoke("),
    }[sdk]
    quoted = (f'"{operation}"', f"'{operation}'")
    bridged_helpers: set[str] = set()
    callable_rows: list[tuple[str, str]] = []
    for source in sdk_source(root):
        raw = source.read_bytes()
        tree = get_parser(sdk).parse(raw)
        if tree.root_node.has_error:
            continue
        pending = [tree.root_node]
        while pending:
            node = pending.pop()
            pending.extend(node.named_children)
            if node.type not in callable_nodes:
                continue
            body = node.child_by_field_name("body")
            if body is None:
                continue
            text = without_comments(sdk, body.text.decode("utf-8", "replace"))
            name = node.child_by_field_name("name")
            callable_rows.append((name.text.decode("utf-8", "replace") if name else "", text))
            if any(marker in text for marker in bridge_markers):
                bridged_helpers.add(name.text.decode("utf-8", "replace") if name else "")
    for name, text in callable_rows:
        has_operation = any(literal in text for literal in quoted)
        calls_bridge = any(marker in text for marker in bridge_markers)
        calls_one_hop_helper = any(
            helper and re.search(rf"\b{re.escape(helper)}\s*\(", text)
            for helper in bridged_helpers
        )
        if has_operation and (calls_bridge or calls_one_hop_helper):
            return True
    return False


def main() -> int:
    failures = []
    for sdk, root in SDK_ROOTS.items():
        for operation in REQUIRED_OPERATIONS:
            if not operation_reaches_binding(sdk, root, operation):
                failures.append(
                    f"{sdk}: {operation} is not in a callable that reaches its native binding"
                )
    if failures:
        print("Portable ABI parity check failed:", file=sys.stderr)
        print("\n".join(f"- {failure}" for failure in failures), file=sys.stderr)
        return 1
    print(
        f"Portable ABI parity check passed: {len(REQUIRED_OPERATIONS)} operations across "
        f"{len(SDK_ROOTS)} host SDKs."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
