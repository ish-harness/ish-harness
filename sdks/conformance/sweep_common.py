"""What the fault-injection and mutation sweeps share: the SDKs they run, the sample of ``--limit N`` and the
reading of a run's ABI trace."""

from __future__ import annotations

import os
import random

# Every SDK that calls Rust through the C ABI, Rust's own SDK included (its runner links ish-core in process).
HOST_SDKS = ("python", "typescript", "go", "csharp", "java", "rust")
# Rust's answer to every call of the operation is replaced by an error carrying this text (crates/ish-core/src/ffi.rs).
FAULT_MESSAGE = "fault injected into operation '{op}' by ISH_ABI_FAULT_INJECT"
# A poisoned string reads this way; poisoned numbers move by 7919 and booleans flip (crates/ish-core/src/ffi.rs).
POISON_MARK = "~MUTATED"


def option(argv: list[str], name: str) -> str | None:
    """The value after ``name`` in ``argv``, or None when the flag is absent."""
    if name not in argv:
        return None
    index = argv.index(name)
    if index + 1 >= len(argv):
        raise SystemExit(f"{name} needs a value")
    return argv[index + 1]


def seed(argv: list[str]) -> int:
    """The seed of the ``--limit`` sample: ``--seed N``, else the CI run id (``GITHUB_RUN_ID``), else a random one.
    Each run samples other pairs; the printed seed repeats a run."""
    given = option(argv, "--seed")
    if given is not None:
        return int(given)
    run_id = os.environ.get("GITHUB_RUN_ID", "").strip()
    if run_id.isdigit():
        return int(run_id)
    return random.SystemRandom().randrange(2**32)


def sample(items: list, limit: int | None, chosen_seed: int) -> list:
    """``limit`` items drawn with ``chosen_seed`` (all of them without a limit), in sorted order."""
    items = sorted(items)
    if not limit:
        return items
    random.Random(chosen_seed).shuffle(items)
    return sorted(items[:limit])


def only_unchanged(names: list[str], op: str) -> bool:
    """True when Rust's answer had nothing to poison in every host call of ``op`` in one run: the run wrote a
    ``~nochange:<op>`` row for each ``<op>`` row. One call with poisoned data makes the run count."""
    calls = sum(1 for name in names if name == op)
    unchanged = sum(1 for name in names if name == f"~nochange:{op}")
    return unchanged > 0 and unchanged >= calls
