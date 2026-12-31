"""The TypeScript emitter registers every function of a class of named functions as Rust selects it, whatever the member's place."""

import copy
import json
import sys
from pathlib import Path

GENERATOR = Path(__file__).resolve().parents[2] / "generator"


def test_a_positional_host_function_is_registered_as_rust_selects_it(monkeypatch):
    monkeypatch.syspath_prepend(str(GENERATOR))
    monkeypatch.syspath_prepend(str(GENERATOR / "emit"))  # the emitter imports its own modules by name, as generate.py lets it
    monkeypatch.setattr(sys, "dont_write_bytecode", True)
    from emit.typescript import Emitter

    description = json.loads((GENERATOR / "describe" / "api.json").read_text(encoding="utf-8"))
    backend = copy.deepcopy(description["classes"]["SandboxBackend"])
    next(member for member in backend["members"] if member["name"] == "execute")["positional"] = True
    emitted = Emitter(description).entry_create(backend)
    assert 'serveGiven(handlers, "execute", this.m.execute' in emitted
    assert 'handlers["execute"]' not in emitted
