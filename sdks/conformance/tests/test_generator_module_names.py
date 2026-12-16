"""Generator module names are unambiguous: a target (targets/csharp.py) and its emitter (emit/csharp.py) share a bare name, so
no generator file may put the targets directory on sys.path; targets are imported as the `targets` package. The import
order of the path entries then never decides which module a name means."""

import re
import subprocess
import sys
import unittest
from pathlib import Path

SDKS = Path(__file__).resolve().parents[2]
GENERATOR = SDKS / "generator"
TARGETS_ON_PATH = re.compile(r"sys\.path\.[a-z]+\([^\n]*[\"'/ ]targets[\"']")


def targets_on_path(text: str) -> bool:
    return TARGETS_ON_PATH.search(text) is not None


class ModuleNameTests(unittest.TestCase):
    def test_no_file_puts_the_targets_directory_on_the_path(self):
        found = [str(p.relative_to(SDKS)) for p in sorted(SDKS.rglob("*.py"))
                 if ".venv" not in p.parts and "node_modules" not in p.parts and p.name != Path(__file__).name
                 and targets_on_path(p.read_text(encoding="utf-8"))]
        self.assertEqual(found, [])

    def test_the_scan_finds_a_targets_path_entry(self):
        self.assertTrue(targets_on_path('sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "targets"))'))
        self.assertTrue(targets_on_path("sys.path.append(str(HERE.parent / 'targets'))"))
        self.assertFalse(targets_on_path("from targets import native_library"))
        self.assertFalse(targets_on_path('sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "emit"))'))

    def test_the_description_builder_imports_under_any_path_order(self):
        probe = (
            "import sys\n"
            f"for entry in {[str(GENERATOR / 'emit'), str(GENERATOR / 'describe'), str(GENERATOR)]!r}[::{{order}}]: sys.path.insert(0, entry)\n"
            "import build, csharp\n"
            "assert build.native_library.__name__ == 'targets.native_library'\n"
            "assert csharp.__file__.endswith('emit/csharp.py'), csharp.__file__\n"
        )
        for order in (1, -1):
            result = subprocess.run([sys.executable, "-I", "-c", probe.replace("{order}", str(order))], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_targets_first_path_would_shadow_the_emitter(self):
        probe = (f"import sys\nsys.path.insert(0, {str(GENERATOR / 'emit')!r})\nsys.path.insert(0, {str(GENERATOR / 'targets')!r})\n"
                 "import csharp\nprint(csharp.__file__)\n")
        result = subprocess.run([sys.executable, "-I", "-c", probe], capture_output=True, text=True)
        self.assertTrue(result.stdout.strip().endswith("targets/csharp.py"), result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
