"""A method named like a final method of `java.lang.Object` cannot be called as written in Java (`wait()` and `wait(5)` resolve to
`Object.wait`): the emitter gives it the Java name of emit/java_members.txt, and the Cancellation template takes its wait from the same
rule, with a no-argument overload."""

import re
import sys
from pathlib import Path

EMIT = Path(__file__).resolve().parents[2] / "generator" / "emit"
sys.path.insert(0, str(EMIT))

import java_util  # noqa: E402


def test_wait_has_its_own_java_name_and_other_methods_keep_theirs():
    assert java_util.method_ident("wait") == "await"
    assert java_util.method_ident("run") == "run"
    assert java_util.method_ident("run_graph") == "runGraph"
    # a reserved word is still suffixed, as for every identifier
    assert java_util.method_ident("default") == "default_"


def test_no_runtime_template_declares_a_method_java_reserves():
    declared = re.compile(r"^\s*(?:public|protected|private)?\s*(?:static\s+)?[\w<>\[\], ?]+\s+(\w+)\s*\(", re.MULTILINE)
    for template in sorted((EMIT / "java").glob("*.java")):
        names = set(declared.findall(template.read_text(encoding="utf-8")))
        assert not names & set(java_util.RESERVED_METHODS), f"{template.name} declares {sorted(names & set(java_util.RESERVED_METHODS))}"


def test_the_cancellation_template_takes_its_wait_from_the_rule_with_a_no_argument_overload():
    text = (EMIT / "java" / "Cancellation.java").read_text(encoding="utf-8")
    assert "public boolean %%WAIT%%(Double timeout)" in text
    assert "public boolean %%WAIT%%()" in text
    generated = Path(__file__).resolve().parents[2] / "java" / "src" / "main" / "java" / "io" / "github" / "ishharness" / "Cancellation.java"
    if generated.exists():
        emitted = generated.read_text(encoding="utf-8")
        assert "public boolean await(Double timeout)" in emitted and "public boolean await()" in emitted
        assert "%%WAIT%%" not in emitted and not re.search(r"\bwait\s*\(", emitted.replace("Object.wait", ""))
