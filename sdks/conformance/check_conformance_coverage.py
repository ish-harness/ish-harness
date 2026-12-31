#!/usr/bin/env python3
"""Static gate over the conformance suite itself: the suite must be able to prove the six SDKs identical.

run.py proves behaviour dynamically (every case in every SDK, Rust's own trace of what each SDK sent). This gate proves
the suite is not hollow, from the committed files, so it can run before (and without) the long dynamic run:

  1. level/scope  every case declares its `level` (`sdk` or `rust`). A `sdk` case runs in all six SDKs (python, typescript, go, csharp,
                  java, rust): `sdks`, when it is written, lists all six. A `rust` case is a `rust_tests` case (Rust acceptance tests of an
                  engine or tools semantic with no SDK-visible surface) and lists `sdks: ["rust"]` and nothing else; no other kind may be
                  level `rust`. A case in Rust alone that does not say
                  `level: "rust"` is a finding, like a case that declares no level;
  1a. rust tests  a `rust_tests` case (level `rust`) names Rust acceptance tests by package, test target and exact name; every name must be a
                  test function of that crate and `expected.passed` lists them all (run.py runs each by its exact name and requires it to pass);
                  a suite's `platforms` names exactly the systems its tests are compiled for, and on any other system run.py requires them
                  to be absent from the test binary's `--list` (rust_test_platforms.py);
  1b. items       every change of the release (sdks/conformance/release-items.json: the A-F items of the plan's acceptance index that are
                  gates) is proved by at least one case, which names it in its `items` list; a case may only name items that exist;
  2. error codes  every code of crates/ish-core/schemas/error-codes.json is asserted by a `sdk` level case (a `code` / `*_code`
                  value inside the `expected` of a case the six SDKs run), so a message or class that drifts in one SDK fails somewhere;
                  the `codes` of a `rust_tests` case do not count;
  3. capabilities every feature family declares its `scope` and `differential_status`; a family is `covered` only if it names
                  cases, and every case it names exists;
  4. operations   operation_exposure.json carries no `untested` or per-SDK exception entries, a `rust_internal` reason names
                  the Rust function that calls the operation (never a line number), and the committed
                  operation-conformance.json shows every non-internal operation reached by all six SDKs;
  5. requests     operation-differential.json is empty: for every case and operation all SDKs sent Rust the same
                  requests (run.py enforces this on every run);
  6. inventory    public-api-surface.json inventories the public surface of all six SDKs (Go, C#, Java and Rust included), not
                  just Python and TypeScript, and the inventory is current with the API locks;

There is no allowlist. Usage: check_conformance_coverage.py [--root DIR]
"""

from __future__ import annotations

import hashlib
import json
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import rust_test_platforms as rtp  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
HOSTS = ("python", "typescript", "go", "csharp", "java", "rust")  # Rust is the sixth SDK (crate ish-harness)
FAMILY_SCOPES = ("portable", "host", "host-specific", "transport-boundary")  # the `scope` of a capabilities.json feature family
LEVELS = ("sdk", "rust")  # the level a case is proved at: the six SDKs through the shared core, or the Rust conformance suite alone


def code_values(node, out: set, key: str = "") -> None:
    """Every string a `code` / `*_code` / `*_codes` key holds anywhere inside `node`."""
    if isinstance(node, dict):
        for k, v in node.items():
            code_values(v, out, k)
    elif isinstance(node, list):
        for v in node:
            code_values(v, out, key)
    elif isinstance(node, str) and re.search(r"(^|_)codes?$", key):
        out.add(node)


def check_rust_tests(root: Path, case: dict) -> list[str]:
    """A `rust_tests` case names Rust acceptance tests: each must be a test function of the package it names (so a renamed or deleted
    test fails here), the case lists them all as `expected.passed`, and every code in `expected.codes` appears as a string literal in
    the source file of a named test."""
    problems: list[str] = []
    name = case["id"]
    if case.get("level") != "rust":
        problems.append(f"case {name} is a `rust_tests` case and must be level `rust`")
    suites = case.get("suites")
    if not suites:
        return problems + [f"case {name} names no suites"]
    listed: list[str] = []
    files: list[Path] = []
    for suite in suites:
        package, target = suite.get("package"), suite.get("target")
        declared, declaration_problems = rtp.suite_platforms(suite)
        problems.extend(f"case {name}: suite {package}/{target or 'lib'}: {problem}" for problem in declaration_problems)
        base = root / "crates" / str(package)
        if not (base / "Cargo.toml").is_file():
            problems.append(f"case {name}: crate '{package}' does not exist")
            continue
        sources = [base / "tests" / f"{target}.rs"] if target else sorted((base / "src").rglob("*.rs"))
        if target and sources[0].is_file():  # the modules an integration test keeps in files of their own
            sources += [base / "tests" / module for module in re.findall(r'#\[path = "([^"]+)"\]', sources[0].read_text(encoding="utf-8"))]
        texts = {path: path.read_text(encoding="utf-8", errors="replace") for path in sources if path.is_file()}
        if not texts:
            problems.append(f"case {name}: {package}/{target} has no source")
            continue
        if not suite.get("tests"):
            problems.append(f"case {name}: suite {package}/{target or 'lib'} names no tests")
        for test in suite.get("tests", []):
            listed.append(f"{package}/{target or 'lib'}::{test}")
            short = test.split("::")[-1]
            holders = [path for path, text in texts.items() if re.search(r"#\[(?:tokio::)?test[^\n]*\]\s*(?:#\[[^\n]*\]\s*)*(?:async\s+)?fn\s+" + re.escape(short) + r"\b", text)]
            if not holders:
                problems.append(f"case {name}: {package}/{target or 'lib'}::{test} is not a test function of the crate")
            # A test the source compiles for some systems only (#[cfg(unix)], #[cfg(target_os = ...)], on the function, an enclosing module or
            # the file) sits in a suite whose `platforms` names exactly those systems: nothing is listed for fewer systems than it runs on,
            # which would hide a failure, or for more.
            compiled: set = set()
            for path in holders:
                gate_sets = rtp.gates_of_function(texts[path], short) or []
                inherited = rtp.declaration_gates(path, base / "src") if not target else []
                for gates in gate_sets:
                    try:
                        compiled |= rtp.platforms_where(gates + inherited)
                    except ValueError as error:
                        problems.append(f"case {name}: {package}/{target or 'lib'}::{test}: {error}")
            if holders and compiled != declared:
                problems.append(f"case {name}: {package}/{target or 'lib'}::{test} is compiled for {sorted(compiled) or 'no system'} but its suite says platforms={sorted(declared)}")
            files.extend(holders)
    if len(listed) != len(set(listed)):
        problems.append(f"case {name} lists a test twice")
    expected = case.get("expected", {})
    if expected.get("passed") != listed:
        problems.append(f"case {name}: expected.passed differs from the tests of its suites")
    for code in expected.get("codes", []):
        if not any(f'"{code}"' in path.read_text(encoding="utf-8", errors="replace") for path in files):
            problems.append(f"case {name}: error code '{code}' is not a string literal in the source file of any of its tests")
    return problems


def check(root: Path = ROOT) -> list[str]:
    conf = root / "sdks/conformance"
    problems: list[str] = []
    cases = json.loads((conf / "cases.json").read_text(encoding="utf-8"))["cases"]
    if not cases:
        problems.append("cases.json contains no cases")
    ids = [c["id"] for c in cases]
    if len(ids) != len(set(ids)):
        problems.append("cases.json has duplicate case ids")

    for case in cases:  # 1
        scope = case.get("sdks")
        level = case.get("level")
        if level not in LEVELS:
            problems.append(f"case {case['id']} declares no level (`level` is one of {', '.join(LEVELS)}; found {level!r})")
        elif level == "rust":
            if case.get("kind") != "rust_tests":
                problems.append(f"case {case['id']} is level `rust` but is a `{case.get('kind')}` case: only a `rust_tests` case runs in Rust alone")
            if scope != ["rust"]:
                problems.append(f"case {case['id']} is level `rust` and must list `sdks: [\"rust\"]` (lists {scope!r})")
        elif scope is not None and set(HOSTS) != set(scope):
            problems.append(f"case {case['id']} skips {sorted(set(HOSTS) - set(scope))} (runs in {sorted(scope)}); every `sdk` case runs in all six SDKs")

    for case in cases:  # 1a
        if case.get("kind") == "rust_tests":
            problems.extend(check_rust_tests(root, case))

    release_items = root / "sdks/conformance/release-items.json"  # 1b
    if not release_items.is_file():
        problems.append("sdks/conformance/release-items.json is missing: the release's A-F items and the cases that prove them")
    else:
        items = json.loads(release_items.read_text(encoding="utf-8"))["items"]
        item_ids = [item["id"] for item in items]
        if len(item_ids) != len(set(item_ids)):
            problems.append("release-items.json has duplicate item ids")
        proved: dict = {}
        for case in cases:
            for item in case.get("items", []):
                proved.setdefault(item, []).append(case["id"])
                if item not in item_ids:
                    problems.append(f"case {case['id']} names unknown release item '{item}'")
        for item in items:
            if item["id"] not in proved:
                problems.append(f"release item {item['id']} ({item['title']}) has no case: a case names it in `items`")

    codes = json.loads((root / "crates/ish-core/schemas/error-codes.json").read_text(encoding="utf-8"))["codes"]  # 2
    asserted: set = set()
    for case in cases:
        # Only a case the six SDKs run proves a code: run.py compares its `expected` with what each SDK observed. The `codes` of a
        # `rust_tests` case are only string literals in a Rust source file, which shows no SDK decoding the code into its typed error.
        if case.get("level") == "sdk" and case.get("kind") != "rust_tests":
            code_values(case.get("expected", {}), asserted)
    for code in sorted(set(codes) - asserted):
        problems.append(f"error code '{code}' is not asserted by any `sdk` level case (no `code` value in the expected of a case the six SDKs run)")

    caps = json.loads((conf / "capabilities.json").read_text(encoding="utf-8"))  # 3
    known = set(ids)
    for family in caps["feature_inventory"]:
        named = family.get("cases") or []
        # a family without a scope or a status is skipped by every reader of this file (here and run.py), so it would prove nothing
        if family.get("scope") not in FAMILY_SCOPES:
            problems.append(f"feature family '{family['id']}' declares no scope (`scope` is one of {', '.join(FAMILY_SCOPES)}; found {family.get('scope')!r})")
        if not isinstance(family.get("differential_status"), str) or not family["differential_status"]:
            problems.append(f"feature family '{family['id']}' declares no `differential_status`")
        if family.get("differential_status") == "covered" and not named:
            problems.append(f"feature family '{family['id']}' is 'covered' but names no cases")
        for cid in named:
            if cid not in known:
                problems.append(f"feature family '{family['id']}' names unknown case '{cid}'")

    exposure = json.loads((conf / "operation_exposure.json").read_text(encoding="utf-8"))  # 4
    for sdk, entries in exposure.get("untested", {}).items():
        for op in entries:
            problems.append(f"operation_exposure untested.{sdk} lists '{op}'")
    for sdk, entries in exposure.get("exceptions", {}).items():
        for op in entries:
            problems.append(f"operation_exposure exceptions.{sdk} lists '{op}'")
    internal = set(exposure.get("rust_internal", {}))
    for op, reason in sorted(exposure.get("rust_internal", {}).items()):
        if re.search(r"\.rs:\d", reason):
            problems.append(f"operation_exposure rust_internal.{op} cites a source line ({reason}); name the function instead, a line number goes stale")
    matrix = json.loads((conf / "operation-conformance.json").read_text(encoding="utf-8"))["operations"]
    if not matrix:
        problems.append("operation-conformance.json contains no operations")
    for op, sdks in sorted(matrix.items()):
        if op not in internal and set(sdks) != set(HOSTS):
            problems.append(f"operation '{op}' is reached only by {sorted(sdks) or 'no SDK'} in conformance (needs all six)")

    differential = json.loads((conf / "operation-differential.json").read_text(encoding="utf-8"))  # 5
    for case, ops in sorted(differential.items()):
        for op in sorted(ops):
            problems.append(f"operation-differential.json: SDKs sent different requests for {case}/{op}")

    surface = json.loads((conf / "public-api-surface.json").read_text(encoding="utf-8"))  # 6
    locks = surface.get("sdk_locks", {})
    for sdk in HOSTS:
        entry = locks.get(sdk)
        lock = root / "sdks/generator/api" / f"{sdk}.txt"
        if not entry or not entry.get("declarations"):
            problems.append(f"public-api-surface.json does not inventory {sdk}; every SDK is inventoried (run public_api_inventory.py)")
            continue
        text = lock.read_text(encoding="utf-8")
        if hashlib.sha256(text.encode("utf-8")).hexdigest() != entry.get("sha256"):
            problems.append(f"public-api-surface.json inventories a stale {sdk} surface; run public_api_inventory.py")

    return problems


def main(argv: list[str]) -> int:
    root = Path(argv[argv.index("--root") + 1]) if "--root" in argv else ROOT
    problems = check(root)
    if problems:
        print(f"Conformance coverage check failed: {len(problems)} problems", file=sys.stderr)
        for p in problems[:60]:
            print(f"- {p}", file=sys.stderr)
        if len(problems) > 60:
            print(f"- ... and {len(problems) - 60} more", file=sys.stderr)
        return 1
    print("Conformance coverage check passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
