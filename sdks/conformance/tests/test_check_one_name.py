"""A second exported name for one thing fails the check, in the way each language makes one."""

import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import check_one_name as con  # noqa: E402


@pytest.mark.parametrize(("language", "text"), [
    ("go", "type ish.Workspace = types.Sandbox"),
    ("go", "type ish.Later[T any] = core.Future[T]"),
    ("go", "const ish.OpenAI = types.ProviderKindOpenaiChat"),
    ("python", "ish: name Workspace = Sandbox"),
    ("python", "ish: name Workspace: TypeAlias = facades.Sandbox"),
    ("python", "from .facades import Agent, Sandbox as Workspace"),
    ("python", "from .facades import (\n    Agent,\n    Sandbox as Workspace,\n)"),
    ("typescript", "index: export type Workspace = Sandbox;"),
    ("typescript", "index: export declare const Workspace: typeof Sandbox;"),
    ("typescript", "index: export { Agent, Sandbox as Workspace }"),
    ("rust", "pub type Workspace = crate::classes::Sandbox;"),
    ("rust", "pub use classes::{Agent, Sandbox as Workspace};"),
])
def test_an_alias_is_a_second_name(language, text):
    assert len(con.aliases(language, text)) == 1


@pytest.mark.parametrize(("language", "text"), [
    ("go", "type ish.Tool = types.Tool\ntype ish.Future[T any] = core.Future[T]\nconst types.StatusDone Status = \"done\""),
    ("python", "ish.types: name Status = Literal['done']\nish: name __version__ = None\nfrom .facades import Agent"),
    ("typescript", "index: export type Status = \"done\" | \"open\";\nindex: export type Handler = (value: Json) => void;"),
    ("rust", "pub use classes::{Agent, Sandbox};\npub type Handler = Box<dyn Fn() + Send>;"),
])
def test_one_name_in_two_places_and_a_type_of_its_own_are_no_second_name(language, text):
    assert con.aliases(language, text) == []


def test_two_methods_that_are_one_call_are_reported():
    method = {"name": "add", "call": {"op": "memory.add"}, "params": [{"key": "text"}], "options": {}}
    other = {**method, "name": "add_text", "params": [{"key": "text"}, {"key": "tags"}]}
    assert con.twin_methods({"Memory": {"methods": [method, other]}}) == []
    assert con.twin_methods({"Memory": {"methods": [method, other, {**method, "name": "remember"}]}}) == ["Memory: add and remember are one method"]


def test_a_second_name_in_a_lock_fails_the_check(tmp_path, monkeypatch, capsys):
    for lock in con.LOCKS.glob("*.txt"):
        text = lock.read_text(encoding="utf-8")
        (tmp_path / lock.name).write_text(text + ("type ish.Workspace = types.Tool\n" if lock.stem == "go" else ""), encoding="utf-8")
    monkeypatch.setattr(con, "LOCKS", tmp_path)
    assert con.main() == 1
    assert "go: Workspace = Tool" in capsys.readouterr().out


def test_every_thing_of_the_sdks_has_one_name():
    assert con.main() == 0
    assert json.loads(con.API.read_text(encoding="utf-8"))["classes"]
