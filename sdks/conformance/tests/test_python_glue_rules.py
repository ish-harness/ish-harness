"""The Python glue rules (sdks/generator/targets/python_rules.py) that apply to every generated module, glue included."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "generator" / "targets"))

import python_rules  # noqa: E402


def _kinds(code: str) -> set[str]:
    return {what for what, _ in python_rules.always_banned_hits(code)}


def test_error_message_text_classification_is_banned_everywhere():
    for code in (
        "if 'not found' in str(error):\n    return None",
        "if str(error) == 'Blob reference not found':\n    return None",
        "raise ValueError if 'non-negative integer' in str(exc) else RuntimeError(str(exc))",
        "cls = TypeError if text.startswith('TypeError:') else ValueError",
        "if str(e).lower().find('denied') >= 0:\n    raise PermissionError(e)",
    ):
        assert "error-message text classification" in _kinds(code), code


def test_error_codes_and_message_formatting_are_allowed():
    for code in (
        "raise _ERROR_CODES.get(error.code, err)(str(error)) from None",
        "raise RuntimeError(f'{type(error).__name__}: {error}') from error",
        "message = str(error)\nraise err(message)",
    ):
        assert "error-message text classification" not in _kinds(code), code
