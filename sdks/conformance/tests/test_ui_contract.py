"""``docs/ui-contract.md`` is what the core has, and something new in the core that it lacks is an error."""

import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import ui_contract  # noqa: E402

EVENTS = "crates/ish-data-plane/src/events.rs"
ROUTES = "crates/ish-engine/src/http_api/routes.rs"
FIXED = "crates/ish-engine/src/http_api/mod.rs"
METHODS = "crates/ish-data-plane/src/acp/mod.rs"
REQUESTS = "crates/ish-engine/src/acp/ext.rs"
CAPABILITIES = "crates/ish-data-plane/src/acp/client.rs"
OPERATIONS = "sdks/conformance/operation-conformance.json"


def test_the_page_is_up_to_date():
    assert ui_contract.PAGE.read_text(encoding="utf-8") == ui_contract.page()


@pytest.mark.parametrize(
    ("path", "old", "new", "says"),
    [
        (EVENTS, "pub mod kind {", 'pub mod kind {\n    pub const NEW: &str = "brand_new";', "brand_new"),
        (ROUTES, "= &[\n", '= &[\n    route("GET", &["new"], "session.brand_new", Input::Nothing),\n', "brand_new"),
        (FIXED, '([], "POST") =>', '([id, "new"], "PUT") => {}\n            ([], "POST") =>', "PUT /api/sessions/{id}/new"),
        (METHODS, "pub mod method {", 'pub mod method {\n    pub const NEW: &str = "_ish/brand_new";', "_ish/brand_new"),
        (METHODS, "pub mod method {", 'pub mod method {\n    pub const NEW: &str = "session/brand_new";', "neither"),
        (REQUESTS, "Some(match name {", 'Some(match name {\n        method::INITIALIZE => "session.brand_new",', "brand_new"),
        (CAPABILITIES, "Self {\n            fs", 'has("/brand/new");\n        Self {\n            fs', "/brand/new"),
        (OPERATIONS, '"session.info"', '"session.brand_new": [], "session.info"', "session.brand_new"),
    ],
)
def test_something_new_in_the_core_is_refused_until_the_page_has_it(monkeypatch, path, old, new, says):
    read = ui_contract.read

    def changed(name: str) -> str:
        text = read(name)
        if name != path:
            return text
        assert old in text, f"{path} has no {old!r}: adapt this test"
        return text.replace(old, new, 1)

    monkeypatch.setattr(ui_contract, "read", changed)
    with pytest.raises(ui_contract.ContractError, match=says.replace("{", r"\{")):
        ui_contract.page()
