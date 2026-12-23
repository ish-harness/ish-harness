"""Which files the generator counts as SDK source (sdks/generator/generate.py): exactly those a package would compile or ship."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path, PurePosixPath

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "sdks" / "generator"))
import generate  # noqa: E402


class SdkSourceFolders(unittest.TestCase):
    def source(self, sdk: str, path: str) -> bool:
        return generate.is_sdk_source(sdk, PurePosixPath(path))

    def test_a_folder_the_package_compiles_is_source_whatever_its_name(self) -> None:
        for sdk, path in (("csharp", "cmd/X.cs"), ("csharp", "ish/tests/X.cs"), ("csharp", "test/X.cs"), ("go", "ish/examples/x.go"),
                          ("java", "src/main/java/io/test/X.java"), ("python", "src/ish/examples/x.py"), ("rust", "src/cmd/x.rs")):
            self.assertTrue(self.source(sdk, path), f"{sdk}: {path}")

    def test_the_folders_a_package_leaves_out_are_not_source(self) -> None:
        for sdk, path in (("csharp", "tests/Program.cs"), ("csharp", "conformance/Bridge.cs"), ("go", "cmd/conformance/main.go"),
                          ("java", "src/test/java/io/X.java"), ("python", "tests/test_sdk.py"), ("typescript", "test/api.test.mjs"),
                          ("rust", "src/tests/mod.rs"), ("typescript", "node_modules/x/index.js"), ("csharp", "obj/X.cs")):
            self.assertFalse(self.source(sdk, path), f"{sdk}: {path}")


if __name__ == "__main__":
    unittest.main()
