"""The platforms' observations are compared without what only the run or the system makes differ."""

from __future__ import annotations

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import compare_platform_reports as compare  # noqa: E402

ROOT = "ish-conformance-context-12-0a1b"


def test_a_path_under_a_case_root_reads_the_same_on_every_system():
    linux = f"read them: /tmp/{ROOT}/work/b.txt, /tmp/{ROOT}/work/kept.txt]go on"
    windows = f"read them: C:\\Users\\r\\AppData\\Local\\Temp\\{ROOT}\\work\\b.txt, C:\\Users\\r\\Temp\\{ROOT}\\work\\kept.txt]go on"
    macos = f"read them: /private/var/folders/ab/cd/T/{ROOT}/work/b.txt, /var/folders/ab/cd/T/{ROOT}/work/kept.txt]go on"
    expected = "read them: <TMP>/ish-conformance-context/work/b.txt, <TMP>/ish-conformance-context/work/kept.txt]go on"
    for text in (linux, windows, macos):
        assert compare.normalize_temporary_paths({"content": [text]}) == {"content": [expected]}


def test_a_path_in_json_text_reads_the_same_on_every_system():
    paths = (f"/tmp/{ROOT}/work/note.txt", f"C:\\Users\\r\\Temp\\{ROOT}\\work\\note.txt")
    read = {compare.normalize_temporary_paths(json.dumps({"path": path, "output": "Written"})) for path in paths}
    assert read == {json.dumps({"path": "<TMP>/ish-conformance-context/work/note.txt", "output": "Written"})}


def test_a_separator_outside_a_case_root_still_differs():
    for text in ("work\\b.txt", f"/tmp/{ROOT}/work then a\\b", "C:\\work\\b.txt"):
        assert compare.normalize_temporary_paths(text).count("\\") == text.count("\\")


def test_the_names_under_a_case_root_still_differ():
    assert compare.normalize_temporary_paths(f"/tmp/{ROOT}/work/a.txt") != compare.normalize_temporary_paths(f"/tmp/{ROOT}/work/b.txt")
