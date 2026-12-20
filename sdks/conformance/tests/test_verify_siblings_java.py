"""Java program renaming in the sibling documentation check."""

import importlib.util
from pathlib import Path


def test_java_program_renames_identifier_references() -> None:
    path = Path(__file__).resolve().parents[1] / "verify_siblings.py"
    spec = importlib.util.spec_from_file_location("verify_siblings", path)
    assert spec is not None and spec.loader is not None
    gate = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(gate)
    block = gate.Block(Path("example.md"), 1, "java", """public class Main {
    Main() {}
    static String method() { return "Main"; }
    public static void main(String[] args) {
        java.util.function.Supplier<String> f = Main::method;
        Main value = new Main();
        // Main::method
        /* new Main() */
        String MainExtra = "new Main()";
    }
}""", "run")
    block.id = 42
    source = gate.java_source(block)
    assert source.startswith("PROGRAM")
    renamed = gate.rename_java_program(source[7:], "Prog42")
    assert "public class Prog42" in renamed
    assert "Prog42() {}" in renamed
    assert "Prog42::method" in renamed
    assert "Prog42 value = new Prog42()" in renamed
    assert 'return "Main"' in renamed
    assert "// Main::method" in renamed
    assert "/* new Main() */" in renamed
    assert 'String MainExtra = "new Main()"' in renamed
