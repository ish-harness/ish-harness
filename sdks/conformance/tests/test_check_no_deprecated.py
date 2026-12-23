"""A deprecated marker of any language fails the check; the word in prose or data does not."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import check_no_deprecated as cnd  # noqa: E402


@pytest.mark.parametrize(("name", "text"), [
    ("a.rs", "#[deprecated]\npub fn old() {}"),
    ("a.rs", '#[deprecated(since = "0.2.1", note = "use new")]'),
    ("a.rs", '#[cfg_attr(feature = "x", deprecated)]'),
    ("a.py", '@typing_extensions.deprecated("use new")\ndef old(): ...'),
    ("a.py", 'warnings.warn("old", DeprecationWarning)'),
    ("a.ts", "/** @deprecated use next() */"),
    ("a.go", "// Old is the old one.\n//\n// Deprecated: use New.\nfunc Old() {}"),
    ("a.go", "/*\nDeprecated: use New.\n*/"),
    ("a.cs", '[Obsolete("use New")] public void Old() {}'),
    ("a.cs", '[Serializable, Obsolete] public class Old {}'),
    ("a.cs", '[Conditional("A]"),\n Obsolete("use New")] public void Old() {}'),
    ("a.pyi", "@deprecated\ndef old(): ..."),
    ("a.cjs", "/** @deprecated */"),
    ("a.cts", "/** @deprecated */"),
    ("a.tsx", "/** @deprecated */"),
    ("a.c", "__attribute__((deprecated)) void old(void) {}"),
    ("a.hpp", '[[deprecated("use new")]] void old();'),
    ("a.toml", 'deprecated = "use new"'),
    ("a.toml", '[badges]\nmaintenance = { status = "deprecated" }'),
    ("a.java", "@Deprecated(since = \"0.2.1\") public void old() {}"),
    ("a.java", "/** @deprecated use next() */"),
    ("a.json", '{"properties": {"old": {"deprecated": true}}}'),
    ("a.h", "__attribute__((deprecated)) void old(void);"),
])
def test_a_marker_fails(tmp_path, capsys, name, text):
    (tmp_path / name).write_text("\n" + text, encoding="utf-8")
    assert cnd.main([str(tmp_path)]) == 1
    assert f"{name}:" in capsys.readouterr().out


def test_the_line_of_the_marker_is_named(tmp_path, capsys):
    (tmp_path / "a.go").write_text("package a\n\n// Deprecated: use New.\nfunc Old() {}\n", encoding="utf-8")
    assert cnd.main([str(tmp_path)]) == 1
    assert "a.go:3: // Deprecated: use New." in capsys.readouterr().out


def test_the_word_in_prose_or_data_is_no_marker(tmp_path):
    (tmp_path / "a.rs").write_text('// Claude Mythos Preview (deprecated)\nconst KEYS: [&str; 1] = ["deprecated"];', encoding="utf-8")
    (tmp_path / "a.cs").write_text('var x = list[0]; // Obsolete, but only in words\nint Obsolete = 1;', encoding="utf-8")
    (tmp_path / "a.json").write_text('{"deprecated": false, "note": "deprecated"}', encoding="utf-8")
    (tmp_path / "a.go").write_text("// The deprecated relay range.\n", encoding="utf-8")
    assert cnd.main([str(tmp_path)]) == 0


def test_a_missing_folder_proves_nothing(tmp_path):
    assert cnd.main([str(tmp_path / "none")]) == 2


def test_a_marker_of_another_language_counts_in_the_generator(tmp_path, monkeypatch):
    monkeypatch.setattr(cnd, "GENERATOR", tmp_path)
    (tmp_path / "emit.py").write_text('LINE = "// Deprecated: use New."\nATTRIBUTE = "[Obsolete]"', encoding="utf-8")
    assert len(cnd.markers(tmp_path / "emit.py")) >= 1


def test_the_sources_and_the_generated_sdks_have_no_marker():
    assert cnd.main([]) == 0
