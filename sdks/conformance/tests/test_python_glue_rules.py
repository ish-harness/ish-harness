"""The Python glue rules (sdks/generator/targets/python_rules.py) that apply to every generated module, glue included."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "generator"))

from targets import python_rules  # noqa: E402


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


def _kernel_problems(source: str) -> list[str]:
    """What the gate reports for a hand-written `_kernel.py` holding `source` (a fixture tree with no other module)."""
    import tempfile

    import check_glue

    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        kernel = root / check_glue.LOADER_FILES["python"]
        kernel.parent.mkdir(parents=True)
        kernel.write_text(source, encoding="utf-8")
        original, check_glue.ROOT = check_glue.ROOT, root
        try:
            problems: list[str] = []
            check_glue.check_python({}, False, problems)
            return problems
        finally:
            check_glue.ROOT = original


sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "generator"))


def test_the_hand_written_kernel_is_held_to_the_banned_primitives():
    assert any("time.sleep" in problem for problem in _kernel_problems("import time\n\n\ndef pause():\n    time.sleep(1)\n"))
    assert any("os.path" in problem for problem in _kernel_problems("import os\n\n\ndef helper():\n    return os.path.isfile('x')\n"))
    assert _kernel_problems("def plain():\n    return 1\n") == []


def test_the_loader_primitives_are_allowed_only_inside_the_lookup_functions_of_the_kernel():
    assert _kernel_problems("import os\n\n\ndef load_native():\n    return os.path.isfile('x')\n") == []
    assert _kernel_problems("import os\n\n\ndef helper():\n    return os.path.isfile('x')\n") != []
