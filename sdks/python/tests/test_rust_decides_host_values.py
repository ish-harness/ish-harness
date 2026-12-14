"""Rules about a host value are Rust's: the SDK reports a fact about the value and raises the error Rust answers."""

import pytest

from ish import filesystem_tools
from ish._ish_core import NativeDataPlanePolicy, NativeSkillCatalog, _require_callable
from ish.errors import InvalidArgumentError, IshError


def test_a_payload_that_is_not_text_is_refused_by_rust():
    with pytest.raises(IshError, match="payload must be a string"):
        NativeDataPlanePolicy([]).sanitize(5)


def test_a_missing_skill_reference_is_the_content_rust_answers_with():
    assert NativeSkillCatalog().get_reference("missing", "references/a.md") is None


def test_a_sandbox_that_is_not_one_is_refused_by_rust():
    with pytest.raises(InvalidArgumentError, match="sandboxOrPath must be a sandbox or a path string"):
        filesystem_tools(42)


def test_a_lifecycle_that_is_not_callable_is_refused_by_rust():
    with pytest.raises(InvalidArgumentError, match="lifecycle must be callable"):
        _require_callable(5, "lifecycle")
    _require_callable(None, "lifecycle")
    _require_callable(lambda: None, "lifecycle")
