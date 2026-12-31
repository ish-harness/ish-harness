"""The deprecated/second-name gate: a planted name of each kind fails in each language, ordinary code passes. A text that would be a marker
here is written in pieces, because the gate reads this file too."""

import importlib.util
import re
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "check_no_deprecated_names.py"
SPEC = importlib.util.spec_from_file_location("check_no_deprecated_names", SCRIPT)
gate = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = gate
SPEC.loader.exec_module(gate)

CORE = "crates/ish-core/src/lib.rs"
CRATE = "crates/ish-harness/src/lib.rs"
PYTHON = "sdks/python/src/ish/api.py"
INIT = "sdks/python/src/ish/__init__.py"
TYPESCRIPT = "sdks/typescript/src/index.ts"
GO = "sdks/go/ish/top.go"
CSHARP = "sdks/csharp/ish/Types.g.cs"
JAVA = "sdks/java/src/main/java/io/github/ishharness/Agent.java"
HEADER = "sdks/c/include/ish.h"
GO_HEAD = 'package ish\nimport "example.com/ish/types"\nimport "time"\n'

# A clean file per language: same-name re-exports, aliases that are no second name, and every marker in a string or an ordinary comment.
CLEAN = {
    CORE: '''// #[deprecated] pub use a::X as Y;
/* @''' '''deprecated */
pub mod engine { pub struct Runner; }
pub use engine::Runner;
pub use engine::{self, Runner as _};
pub(crate) use engine::Runner as Inner;
pub mod memory { pub use crate::context::memory::*; }
pub mod prelude { pub use crate::a::*; pub use crate::b::*; }
#[doc(alias = "old")]
#[allow(deprecated)]
pub fn run() -> &'static str { "#[deprecated] pub use a::X as Y;" }
pub type StepId = String;
pub type Json = serde_json::Value;
pub type Shared = std::sync::Arc<Runner>;
pub type Pair = (Runner, Runner);
pub type Hook = fn(Runner) -> Runner;
#[cfg_attr(feature = "x", doc(deprecated))]
pub type Row = Vec<u8>;
use std::collections::*;
pub type Table = HashMap;
type Local = Runner;
pub const LIMIT: u32 = 1;
pub const DEFAULT: u32 = LIMIT;
#[cfg(test)]
mod tests { #[deprecated] pub struct Old; pub use super::Runner as Second; }
''',
    "crates/ish-core/src/store.rs": "#[cfg(test)]\nmod helpers;\n#[cfg(test)]\n#[path = \"elsewhere.rs\"]\nmod other;\n",
    "crates/ish-core/src/elsewhere.rs": "pub use crate::Runner as Second;\n",
    "crates/ish-core/src/store/helpers.rs": "pub use crate::Runner as Second;\n",
    "crates/ish-core/tests/old.rs": "#[deprecated] pub struct Old;\n",
    "crates/ish-engine/src/lib.rs": "pub struct A;\n",
    CRATE: "pub use ish_core::Runner;\n",
    PYTHON: '''"""Says Deprecation''' '''Warning and `B = A` in words."""
# Deprecation''' '''Warning, warnings.deprecated, Old = Agent
import ctypes as C
import os
from typing import Literal, Union
from . import types
class Agent:
    def close(self): return "Deprecation''' '''Warning"
class Mode: FAST = 1
Kind = Literal["a", "b"]
Either = Union[Agent, Mode]
Many = list[Agent]
Text = str
Where = os.PathLike
DEFAULT = Mode.FAST
StreamEvent = types.StreamEvent
_hidden = Agent
''',
    "sdks/python/src/ish/_kernel.py": "from .api import Agent as Other\nThing = Other\n",
    INIT: 'from .api import Agent, Mode as _Mode\n__all__ = ["Agent"]\n',
    TYPESCRIPT: '''// @''' '''deprecated export { A as B }
/* @''' '''deprecated */
/** Explains what `@''' '''deprecated` means. */
import { Agent, Raw as Tool } from "./classes.js";
import { Foreign } from "elsewhere";
export { Agent } from "./classes.js";
export { default as Main } from "./main.js";
export * as types from "./api-types.js";
export type Either = Agent | string;
export type List = Array<Agent>;
export type Swapped<A, B> = Pair<B, A>;
export type Routable = object;
export type Text = string;
export type Outside = Foreign;
export const text = "/** @''' '''deprecated */ export { A as B }";
export const mode = Agent.FAST;
export const made = Agent();
const local = Agent;
''',
    GO: GO_HEAD + '''// Tool says Deprecated: in the middle of a line.
// Deprecated: not at the start of a paragraph.
type Tool = types.Tool

// Deprecated: a comment that belongs to no declaration.

type Future[T any] = types.Future[T]
type Tools = []types.Tool
type Strings = types.List[string]
type Text = string
type Span = time.Duration
type local = types.Tool
const Text2 = "Deprecated: type B = A"
const Default = types.ModeFast
var Mode = types.New()
func run() {
	// Deprecated: in a body
	x := types.Tool{}
	_ = x
}
''',
    CSHARP: '''// [Obsolete] global using B = A;
global using System;
using Local = Ish.Types.Agent;
global using Map = System.Collections.Generic.Dictionary<string, string>;
global using Tool = Ish.Types.Tool;
namespace Ish;
/// <summary>[Obsolete]</summary>
public class Agent { [Serializable] public string S = "[Obsolete]"; }
''',
    JAVA: '''package io.github.ishharness;
// @Deprecated
/* @''' '''deprecated */
/** Explains {@code @''' '''deprecated} in a sentence, @''' '''deprecated included. */
public class Agent { @Override public String toString() { return "@Deprecated"; } }
''',
    HEADER: '''/* @''' '''deprecated in an ordinary comment */
#ifndef ISH_H
#define ISH_H
#define ISH_VERSION 6u
#ifdef __cplusplus
extern "C" {
#endif
typedef struct ish_thing ish_thing;
typedef void (*ish_callback)(const char *deprecated_text);
#ifdef __cplusplus
}
#endif
#endif
''',
}

DEPRECATED = [
    (CORE, "#[deprecated]\npub fn old() {}\n", 1),
    (CORE, 'pub struct S { #[deprecated(note = "x")] pub old: u8 }\n', 1),
    (CORE, '\n#[cfg_attr(feature = "x", deprecated)]\npub struct Old;\n', 2),
    (CORE, '\n#[cfg_attr(feature = "x", cfg_attr(feature = "y", deprecated))]\npub struct Old;\n', 2),
    (CRATE, "impl Agent {\n    #[deprecated]\n    pub fn old(&self) {}\n}\n", 2),
    (CSHARP, "public class A {\n    [Obsolete(\"x\")] public void Old() {}\n}\n", 2),
    (CSHARP, "[Serializable, System.ObsoleteAttribute]\npublic class A {}\n", 1),
    (JAVA, "class A {\n  @Deprecated void old() {}\n}\n", 2),
    (JAVA, "class A {\n  @Deprecated(since = \"1\") void old() {}\n}\n", 2),
    (JAVA, "/**\n * Old.\n * @" "deprecated use B\n */\nclass A {}\n", 3),
    (TYPESCRIPT, "/** @" "deprecated */\nexport const old = 1;\n", 1),
    (TYPESCRIPT, "export class A {\n  /**\n   * Old.\n   * @" "deprecated use b\n   */\n  a() {}\n}\n", 4),
    (GO, "package ish\n\n// Old runs.\n//\n// Deprecated: use New.\nfunc Old() {}\n", 5),
    (GO, "package ish\n\ntype T struct {\n\tOld int // Deprecated: use New.\n}\n", 4),
    (GO, "package ish\n\n/*\nDeprecated: use New.\n*/\nvar Old = 1\n", 4),
    (PYTHON, "import warnings\ndef old():\n    warnings.warn('x', Deprecation" "Warning)\n", 3),
    ("sdks/python/src/ish/_kernel.py", "import builtins\nX = builtins.PendingDeprecation" "Warning\n", 2),
    (PYTHON, "import warnings\n@" "warnings.deprecated('x')\ndef old(): ...\n", 2),
    (PYTHON, "from typing_extensions import deprecated\n", 1),
    (PYTHON, 'def old():\n    """Old.\n\n    .. deprecated:: 1\n    """\n', 4),
    (HEADER, "/** @" "deprecated use b */\nvoid a(void);\n", 1),
    (HEADER, "__attribute__((deprecated)) void a(void);\n", 1),
]

SECOND = [
    (CORE, "pub use a::X as Y;\n", 1, "Y"),
    (CORE, "pub use a::{\n    X,\n    b::{self as c, Z},\n};\n", 3, "c"),
    (CORE, "pub use ish_engine as engine;\n", 1, "engine"),
    (CORE, "pub extern crate ish_engine as engine;\n", 1, "engine"),
    (CORE, "pub struct A;\npub type B = A;\n", 2, "B"),
    (CORE, "use ish_engine::A;\npub type B = A;\n", 2, "B"),
    (CORE, "pub type B = crate::a::A;\n", 1, "B"),
    (CORE, "use ish_engine::*;\npub type B = A;\n", 2, "B"),
    (CORE, "pub mod a {\n    pub struct A;\n}\npub use crate::a::*;\npub type B = A;\n", 5, "B"),
    (CORE, "pub struct A<T>(T);\npub type B<T> = A<T>;\n", 2, "B"),
    (CORE, "pub mod runner {\n    pub use crate::engine::*;\n}\n", 1, "runner"),
    (CORE, "pub mod wal2 {\n    pub use crate::wal::*;\n    pub use crate::storage::Store;\n}\n", 1, "wal2"),
    (CRATE, "pub use ish_core::Runner as Agent;\n", 1, "Agent"),
    (PYTHON, "class A: ...\nB = A\n", 2, "B"),
    (PYTHON, "from typing import TypeAlias\nclass A: ...\nB: TypeAlias = A\n", 3, "B"),
    (PYTHON, "from .values import A\nB = A\n", 2, "B"),
    (PYTHON, "from . import values\nB = values.A\n", 2, "B"),
    (PYTHON, "class A:\n    def close(self): ...\n    shutdown = close\n", 3, "shutdown"),
    (INIT, 'from .api import (\n    Agent as Runner,\n)\n__all__ = ["Runner"]\n', 2, "Runner"),
    (INIT, 'import json as codec\n__all__ = ["codec"]\n', 1, "codec"),
    (INIT, "from .api import Agent as Runner\n", 1, "Runner"),
    (TYPESCRIPT, 'export { A as B } from "./a.js";\n', 1, "B"),
    (TYPESCRIPT, 'export type {\n  A as B,\n} from "./a.js";\n', 2, "B"),
    (TYPESCRIPT, "class A {}\nexport { A as B };\n", 2, "B"),
    (TYPESCRIPT, 'import { A as B } from "./a.js";\nexport { B };\n', 2, "B"),
    (TYPESCRIPT, "export class A {}\nexport const B = A;\n", 2, "B"),
    (TYPESCRIPT, "export function a() {}\nexport const b = a as typeof a;\n", 2, "b"),
    (TYPESCRIPT, "export interface A {}\nexport type B = A;\n", 2, "B"),
    (TYPESCRIPT, "export interface A<T> { t: T }\nexport type B<T> = A<T>;\n", 2, "B"),
    (TYPESCRIPT, 'import * as wire from "./types.js";\nexport type B = wire.A;\n', 2, "B"),
    (GO, GO_HEAD + "type B = types.A\n", 4, "B"),
    (GO, GO_HEAD + "type B[T any] = types.A[T]\n", 4, "B"),
    (GO, "package ish\ntype A struct{}\ntype (\n\tB = A\n)\n", 4, "B"),
    (GO, GO_HEAD + "var B = types.A\n", 4, "B"),
    (GO, "package ish\nfunc A() {}\nvar (\n\tB = A\n)\n", 4, "B"),
    (CSHARP, "global using B = Ish.Types.A;\n", 1, "B"),
    (HEADER, "typedef struct a a;\ntypedef a b;\n", 2, "b"),
    (HEADER, "#define ish_old ish_new\n", 1, "ish_old"),
]


@pytest.fixture
def tree(tmp_path):
    """A repository tree with one clean file per language; a test overwrites the file it is about."""
    write(tmp_path, "sdks/go/go.mod", "module example.com/ish\n")
    for name, text in CLEAN.items():
        write(tmp_path, name, text)
    return tmp_path


def write(root, name, text):
    path = root / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def test_clean_sources_pass(tree):
    assert gate.scan(tree) == []


@pytest.mark.parametrize("name, text, line", DEPRECATED)
def test_a_deprecated_marker_is_found(tree, name, text, line):
    write(tree, name, text)
    findings = gate.scan(tree)
    assert findings and all(f.startswith(f"{name}:{line}: deprecated: ") for f in findings), findings


@pytest.mark.parametrize("name, text, line, new", SECOND)
def test_a_second_name_is_found(tree, name, text, line, new):
    write(tree, name, text)
    findings = gate.scan(tree)
    assert len(findings) == 1 and findings[0].startswith(f"{name}:{line}: second name: `{new}` is "), findings


@pytest.mark.skipif(sys.version_info < (3, 12), reason="the `type` statement is Python 3.12 syntax")
def test_a_python_type_statement_is_a_second_name(tree):
    write(tree, PYTHON, "class A: ...\ntype B = A\n")
    assert len(gate.scan(tree)) == 1


def test_a_file_that_does_not_parse_is_a_finding(tree):
    write(tree, GO, "package ish\nfunc {{{\n")
    findings = gate.scan(tree)
    assert any(f.startswith(GO) and "does not parse" in f for f in findings), findings


@pytest.mark.parametrize("name", [CORE, CRATE, TYPESCRIPT, GO, CSHARP, JAVA, HEADER, "python"])
def test_a_language_without_sources_is_an_error(tree, name):
    group = {"python": "sdks/python/", CORE: "crates/"}.get(name, name)  # CORE stands for every crate but the generated one
    for path in CLEAN:
        if path.startswith(group) and (path != CRATE or name == CRATE):
            (tree / path).unlink()
    with pytest.raises(ValueError, match="no (SDK )?source files"):
        gate.scan(tree)


def run_cli(root):
    return subprocess.run([sys.executable, str(SCRIPT), "--root", str(root)], capture_output=True, text=True)


def test_the_command_exits_with_the_verdict(tree, tmp_path_factory):
    # The clean files spell markers in comments and strings: no finding of the parsed rules, but one of the text rule.
    spelled = run_cli(tree)
    assert spelled.returncode == 1 and f"{CORE}:1: " in spelled.stdout and "second name" not in spelled.stderr
    for name, text in CLEAN.items():
        write(tree, name, re.sub("(?i)deprecat|obsolete", "gone", text))
    assert run_cli(tree).returncode == 0
    write(tree, GO, GO_HEAD + "type B = types.A\n")
    planted = run_cli(tree)
    assert planted.returncode == 1 and f"{GO}:4: second name: `B`" in planted.stderr
    assert run_cli(tmp_path_factory.mktemp("empty")).returncode == 2  # no crates/ and no sdks/: nothing is proved


# ---- markers as text, anywhere under crates/ and sdks/ -----------------------------------------------------------------


@pytest.mark.parametrize(("name", "text"), [
    ("a.rs", "#[deprecated]\npub fn old() {}"),
    ("a.rs", '#[deprecated(since = "0.2.1", note = "use new")]'),
    ("a.rs", '#[cfg_attr(feature = "x", deprecated)]'),
    ("a.py", '@' 'typing_extensions.deprecated("use new")\ndef old(): ...'),
    ("a.py", 'warnings.warn("old", Deprecation' 'Warning)'),
    ("a.ts", "/** @" "deprecated use next() */"),
    ("a.go", "// Old is the old one.\n//\n// Deprecated: use New.\nfunc Old() {}"),
    ("a.go", "/*\nDeprecated: use New.\n*/"),
    ("a.cs", '[Obsolete("use New")] public void Old() {}'),
    ("a.cs", '[Serializable, Obsolete] public class Old {}'),
    ("a.cs", '[Conditional("A]"),\n Obsolete("use New")] public void Old() {}'),
    ("a.pyi", "@" "deprecated\ndef old(): ..."),
    ("a.cjs", "/** @" "deprecated */"),
    ("a.cts", "/** @" "deprecated */"),
    ("a.tsx", "/** @" "deprecated */"),
    ("a.c", "__attribute__((deprecated)) void old(void) {}"),
    ("a.hpp", '[[deprecated("use new")]] void old();'),
    ("a.toml", 'deprecated = "use new"'),
    ("a.toml", '[badges]\nmaintenance = { status = "deprecated" }'),
    ("a.java", "@Deprecated(since = \"0.2.1\") public void old() {}"),
    ("a.java", "/** @" "deprecated use next() */"),
    ("a.json", '{"properties": {"old": {"deprecated": true}}}'),
    ("a.h", "__attribute__((deprecated)) void old(void);"),
])
def test_a_text_marker_fails(tmp_path, capsys, name, text):
    (tmp_path / name).write_text("\n" + text, encoding="utf-8")
    assert gate.main([str(tmp_path)]) == 1
    assert f"{name}:" in capsys.readouterr().out


def test_the_line_of_the_marker_is_named(tmp_path, capsys):
    (tmp_path / "a.go").write_text("package a\n\n// Deprecated: use New.\nfunc Old() {}\n", encoding="utf-8")
    assert gate.main([str(tmp_path)]) == 1
    assert "a.go:3: // Deprecated: use New." in capsys.readouterr().out


def test_the_word_in_prose_or_data_is_no_marker(tmp_path):
    (tmp_path / "a.rs").write_text('// Claude Mythos Preview (deprecated)\nconst KEYS: [&str; 1] = ["deprecated"];', encoding="utf-8")
    (tmp_path / "a.cs").write_text('var x = list[0]; // Obsolete, but only in words\nint Obsolete = 1;', encoding="utf-8")
    (tmp_path / "a.json").write_text('{"deprecated": false, "note": "deprecated"}', encoding="utf-8")
    (tmp_path / "a.go").write_text("// The deprecated relay range.\n", encoding="utf-8")
    assert gate.main([str(tmp_path)]) == 0


def test_a_missing_folder_proves_nothing(tmp_path):
    assert gate.main([str(tmp_path / "none")]) == 2


def test_a_marker_of_another_language_counts_in_the_generator(tmp_path, monkeypatch):
    monkeypatch.setattr(gate, "GENERATOR", tmp_path)
    (tmp_path / "emit.py").write_text('LINE = "// Deprecated: use New."\nATTRIBUTE = "[Obsolete]"', encoding="utf-8")
    assert len(gate.markers(tmp_path / "emit.py")) >= 1


def test_the_sources_and_the_generated_sdks_have_no_marker():
    assert gate.main([]) == 0


@pytest.mark.parametrize(("name", "text"), [
    ("crates/ish-core/tests/old.rs", "#[deprecated]\nfn old() {}"),
    ("crates/ish-core/benches/old.rs", "#[deprecated]\nfn old() {}"),
    ("crates/ish-core/examples/old.rs", "#[deprecated]\nfn old() {}"),
    ("crates/ish-core/Cargo.toml", 'deprecated = "x"'),
    ("sdks/conformance/old.json", '{"deprecated": true}'),
    ("sdks/generator/emit.py", 'LINE = "[Obsolete]"'),
    ("sdks/go/cmd/conformance/old.go", "package main\n\n// Deprecated: use New.\nfunc Old() {}"),
])
def test_the_command_reads_what_the_parsed_rules_leave_out(tree, name, text):
    for path, clean in CLEAN.items():
        write(tree, path, re.sub("(?i)deprecat|obsolete", "gone", clean))
    write(tree, name, text)
    if "generator" in name:
        # the generator's rule is the repository's own folder; its markers are those of every language
        assert gate.text_markers([tree / "sdks"]) == 0
        gate_generator, gate.GENERATOR = gate.GENERATOR, tree / "sdks/generator"
        try:
            assert gate.text_markers([tree / "sdks"]) == 1
        finally:
            gate.GENERATOR = gate_generator
        return
    assert gate.scan(tree) == []
    planted = run_cli(tree)
    assert planted.returncode == 1 and f"{name}:" in planted.stdout
