#!/usr/bin/env python3
"""Cap and ratchet the amount of hand-written code each host SDK may contain.

Every behaviour lives in Rust. The hard cap is HAND_WRITTEN_CAP (sdks/generator/check_generated.py, the same for every
SDK, 0 counted lines); the budget file can only sit at or below it and ratchets down. Every SDK is counted the same
way: its hand-written kernel plus its declared glue
(sdks/generator/glue.json, counted as sdks/generator/check_glue.py counts it), both by the one counting rule of
check_glue.py (non-blank lines that are not comments or documentation). The check fails when a count exceeds the
committed budget in ``sdk_size_budget.json``.

A generated SDK file is not hand-written, but the text it is generated FROM is: the runtime templates under
``sdks/generator/emit/<sdk>/`` are copied into the SDK almost verbatim, and the emitter modules ``sdks/generator/emit/*.py``
hold the SDK code they write. Counting only the files the generator does not write therefore measures nothing (every count is
0). The second budget (``hand_written``) counts those lines, by the same counting rule, per SDK:

  templates   the source files under ``sdks/generator/emit/<sdk>/`` (the runtime, the loader, the build scripts), counted in
              their own language;
  emitters    the emitter modules of the SDK (``emit/<sdk>*.py``), under ``shared`` the emitter modules that write for more than
              one SDK, and under ``tests`` every module that writes tests (``emit/*_tests.py``), counted as Python.

It is a ratchet: a count above the recorded number fails, and ``--update`` only ever lowers a number. A template or an emitter
that grows needs the number raised by hand in ``sdk_size_budget.json``, in the same reviewed change.

Raising a budget is a deliberate, reviewed change (CODEOWNERS covers the file); lowering it after a deletion is
encouraged. ``--update`` rewrites the file with the current counts and only ever lowers a value.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BUDGET = Path(__file__).with_name("sdk_size_budget.json")
sys.path.insert(0, str(ROOT / "sdks/generator"))
import generate  # noqa: E402
from check_generated import HAND_WRITTEN_CAP, KERNEL_FILES, KERNELS, hand_written, render_all  # noqa: E402
from check_glue import code_lines, counted  # noqa: E402

EMIT = ROOT / "sdks/generator/emit"

UNIT = "non-blank non-comment, non-documentation lines of hand-written SDK source"
HAND_WRITTEN_NOTE = ("The text the SDKs are generated from, counted under sdks/generator/emit: `templates` are the source files of "
                     "emit/<sdk>/, `emitters` the modules emit/<sdk>*.py (`shared`: the modules that write for several SDKs, `tests`: every *_tests.py). A ratchet: "
                     "--update only lowers a number; a higher count needs the number raised here in a reviewed change.")
NOTE = ("Every SDK is counted the same way: kernel lines (check_generated.py, one KERNEL_CAP for all) plus declared glue "
        "lines (glue.json, as check_glue.py counts them).")


def measure() -> dict[str, dict]:
    """What each SDK's count is a count OF, derived from the generator's own output list (never from a list of names kept here).

    scanned     the SDK source files under the target's SOURCE_ROOT (the files `generate.py --check` holds to "written by the generator")
    generated   how many of them the generator writes
    kernel      the generated kernel files (check_generated.KERNEL_FILES: native loader, FFI binding, runtime) and their counted lines
    lines       the hand-written counted lines: scanned files the generator does not write, plus declared glue (0 for every SDK)
    A count of 0 is only a result when `scanned` is positive and the kernel files exist among the generated ones: an empty scan or a kernel
    path that no longer matches (a renamed kernel) would make the budget measure nothing, and fails below instead of passing silently.
    """
    out = {}
    for sdk, (target, files) in render_all().items():
        root = target.SOURCE_ROOT
        written = {(target.OUT / rel).resolve() for rel in files}
        scanned = [p for p in sorted(root.rglob("*")) if p.is_file() and p.suffix in generate.SOURCE_SUFFIXES
                   and generate.is_sdk_source(target.NAME, p.relative_to(root))]
        kernel = [k for k in sorted(ROOT.glob(KERNEL_FILES[sdk])) if k.resolve() in written]
        out[sdk] = {"scanned": len(scanned), "generated": sum(p.resolve() in written for p in scanned), "kernel_files": len(kernel),
                    "kernel_lines": sum(len(code_lines(k, sdk)) if sdk != "rust" else len([ln for ln in k.read_text(encoding="utf-8").splitlines()
                                                                                              if ln.strip() and not ln.strip().startswith("//")]) for k in kernel),
                    "lines": hand_written(sdk, target, files)[1]}
    return out


def template_language(sdk: str, path: Path) -> "str | None":
    """The counting language of a template file under emit/<sdk>/ (its name without a `.txt` suffix decides), None for a file that is
    not source text (a README, a project file)."""
    name = path.name.removesuffix(".txt")
    suffix = Path(name).suffix
    if suffix not in generate.SOURCE_SUFFIXES:
        return None
    return {".py": "python", ".ts": "typescript", ".mts": "typescript", ".js": "typescript", ".mjs": "typescript", ".cjs": "typescript",
            ".go": "go", ".c": "go-c", ".h": "go-c", ".cs": "csharp", ".java": "java", ".rs": "rust"}[suffix]


def hand_written_emit(emit: Path = EMIT) -> dict[str, dict[str, int]]:
    """{"templates": {sdk: lines}, "emitters": {sdk or "shared": lines}}: the counted hand-written lines under sdks/generator/emit.
    Every file there is counted once: a source file in emit/<sdk>/ as a template of that SDK, a module emit/<sdk>*.py as an emitter of
    that SDK, a module *_tests.py under `tests` whatever SDK it writes for, any other module as a shared emitter. Nothing is left out by name."""
    templates = {sdk: 0 for sdk in (*KERNELS, "rust")}
    emitters = {**{sdk: 0 for sdk in templates}, "shared": 0, "tests": 0}
    for sdk in templates:
        for path in sorted((emit / sdk).rglob("*")) if (emit / sdk).is_dir() else []:
            language = template_language(sdk, path) if path.is_file() else None
            if language is not None:
                templates[sdk] += len(counted(path.read_text(encoding="utf-8"), language))
    for path in sorted(emit.glob("*.py")):
        owner = "tests" if path.name.endswith("_tests.py") else next((sdk for sdk in templates if path.name.startswith(sdk)), "shared")
        emitters[owner] += len(counted(path.read_text(encoding="utf-8"), "python"))
    return {"templates": templates, "emitters": emitters}


def ratchet_failures(current: dict[str, dict[str, int]], recorded: dict) -> list[str]:
    """What the hand-written ratchet refuses: a count above its recorded number, a count with no number, and a count of nothing."""
    failures = []
    for kind, counts in current.items():
        for owner, lines in counts.items():
            limit = recorded.get(kind, {}).get(owner)
            if lines == 0:
                failures.append(f"{owner}: no hand-written {kind} lines were found under sdks/generator/emit: the budget measures nothing")
            elif limit is None:
                failures.append(f"{owner}: no hand-written {kind} budget recorded; run check_sdk_size_budget.py --update")
            elif lines > limit:
                failures.append(f"{owner}: {lines} hand-written {kind} lines under sdks/generator/emit exceed the recorded {limit}: move the "
                                "behaviour into Rust, or raise the number in sdk_size_budget.json in the same reviewed change")
    return failures


def lowered(current: dict[str, dict[str, int]], recorded: dict) -> dict[str, dict[str, int]]:
    """The ratchet after --update: each number is the current count, never above the number already recorded."""
    return {kind: {owner: min(lines, recorded.get(kind, {}).get(owner, lines)) for owner, lines in counts.items()} for kind, counts in current.items()}


def count(sdk: str) -> int:
    return measure()[sdk]["lines"]


def main(argv: list[str]) -> int:
    measured = measure()
    current = {sdk: measured[sdk]["lines"] for sdk in (*KERNELS, "rust")}
    document = json.loads(BUDGET.read_text()) if BUDGET.exists() else {}
    budget = document.get("budget", {})
    emit = hand_written_emit(EMIT)
    if "--update" in argv:
        merged = {sdk: min(HAND_WRITTEN_CAP, current[sdk] if sdk not in budget else min(budget[sdk], current[sdk]))
                  for sdk in current}
        ratchet = lowered(emit, document.get("hand_written", {}))
        BUDGET.write_text(json.dumps({"schema_version": 3, "unit": UNIT, "budget": merged, "note": NOTE, "hand_written": ratchet,
                                      "hand_written_note": HAND_WRITTEN_NOTE,
                                      **{key: document[key] for key in ("hand_written_raised",) if key in document}}, indent=2) + "\n")
        print(f"Wrote {BUDGET.name}: {merged}; hand-written under sdks/generator/emit: {ratchet}")
        return 0
    failures = ratchet_failures(emit, document.get("hand_written", {}))
    for sdk, m in measured.items():
        if m["scanned"] == 0 or m["generated"] == 0:
            failures.append(f"{sdk}: the scan found {m['scanned']} source files ({m['generated']} generated): the budget measures nothing")
        if m["kernel_files"] == 0:
            failures.append(f"{sdk}: check_generated.KERNEL_FILES[{sdk!r}] matches no file the generator writes: the kernel is not measured")
    for sdk, lines in current.items():
        if lines > HAND_WRITTEN_CAP:
            failures.append(f"{sdk}: {lines} hand-written lines exceed the hard cap of {HAND_WRITTEN_CAP} "
                            "(check_generated.py HAND_WRITTEN_CAP); a budget cannot raise it")
        if sdk in budget and budget[sdk] > HAND_WRITTEN_CAP:
            failures.append(f"{sdk}: the recorded budget {budget[sdk]} is above the hard cap {HAND_WRITTEN_CAP}")
        if sdk not in budget:
            failures.append(f"{sdk}: no budget recorded; run check_sdk_size_budget.py --update")
        elif lines > budget[sdk]:
            failures.append(f"{sdk}: {lines} hand-written lines exceed the budget of {budget[sdk]}; "
                            "move the behaviour into Rust, or raise the budget in a reviewed change")
    if failures:
        print("SDK size budget check failed:", file=sys.stderr)
        print("\n".join(f"- {f}" for f in failures), file=sys.stderr)
        return 1
    print("SDK size budget check passed (hand-written kernel + glue lines / budget): " + ", ".join(f"{s} {n}/{budget[s]}" for s, n in current.items()))
    for sdk, m in measured.items():
        print(f"  {sdk}: {m['scanned']} source files scanned, {m['generated']} written by the generator, {m['kernel_files']} kernel files "
              f"({m['kernel_lines']} generated kernel lines), {m['lines']} hand-written lines")
    recorded = document["hand_written"]
    for kind, counts in emit.items():
        print(f"  hand-written {kind} under sdks/generator/emit (lines / recorded): "
              + ", ".join(f"{owner} {lines}/{recorded[kind][owner]}" for owner, lines in counts.items())
              + f"; total {sum(counts.values())}/{sum(recorded[kind][owner] for owner in counts)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
