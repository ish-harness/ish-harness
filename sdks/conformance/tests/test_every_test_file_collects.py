"""Every test file of this directory must collect at least one test: a file whose tests are skipped silently (a runner that only collects
unittest cases finds 0 in a pytest-style file) is a gate that checks nothing."""

import ast
from pathlib import Path

HERE = Path(__file__).resolve().parent


def collected(path: Path) -> int:
    """Tests a runner finds in `path`: top-level `test_*` functions (pytest) and `test_*` methods of classes (pytest `Test*` classes and unittest cases)."""
    count = 0
    for node in ast.parse(path.read_text(encoding="utf-8")).body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name.startswith("test_"):
            count += 1
        elif isinstance(node, ast.ClassDef):
            count += sum(1 for item in node.body if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)) and item.name.startswith("test_"))
    return count


def test_every_test_file_collects_at_least_one_test():
    files = sorted(HERE.glob("test_*.py"))
    assert files, "no test files found"
    empty = [f.name for f in files if collected(f) == 0]
    assert not empty, f"test files that collect 0 tests: {empty}"
