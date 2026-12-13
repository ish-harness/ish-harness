"""Library lookup, the same in every ISH SDK (ish/_native.py, generated)."""

import os
import re
import shutil

import pytest

from ish import _native


def test_lookup_uses_an_explicit_path_then_an_existing_environment_file_then_the_file_name(monkeypatch, tmp_path):
    assert _native.ENV == "ISH_NATIVE_LIBRARY"
    assert _native.locate(" /explicit/libish_core.so ") == "/explicit/libish_core.so"
    missing = str(tmp_path / "missing" / _native.FILE)
    monkeypatch.setenv(_native.ENV, missing)
    with pytest.raises(RuntimeError, match=re.escape(f"ISH_NATIVE_LIBRARY={missing} is not a file")):
        _native.locate()
    monkeypatch.delenv(_native.ENV)
    assert _native.locate().endswith(_native.FILE)


def test_one_library_per_process(tmp_path):
    loaded = os.environ.get(_native.ENV)
    if not loaded:
        pytest.skip("ISH_NATIVE_LIBRARY is not set")
    assert _native.load() is _native.load(loaded)
    copy = tmp_path / _native.FILE
    shutil.copyfile(loaded, copy)
    with pytest.raises(RuntimeError, match="libish_core is already loaded from"):
        _native.load(str(copy))
