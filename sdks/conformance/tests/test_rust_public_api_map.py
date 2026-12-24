"""The Rust public API map is a classification, not a rubber stamp.

Every public Rust declaration is portable (linked to the described API entry it implements, which conformance must
exercise) or rust-specific (an approved reason tied to crates, item kinds and modules).  These tests mutate the committed
map and rules and require each kind of cheat to be rejected: a blanket or unapproved reason, a reason used outside the
crates/kinds/modules it was approved for, a link that does not resolve, a link to another declaration's entry, a
declaration that is not classified, and portable coverage that no SDK exercised.
"""

import copy
import json
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))

import rust_api_links as links  # noqa: E402
import rust_public_api_inventory as inventory  # noqa: E402

BLANKET = ("This declaration is part of the native Rust crate API shape (module path, type, field, variant, trait, or "
           "Rust method signature). Shared runtime behavior is exposed through the versioned JSON ABI and the language "
           "SDK bindings; this Rust declaration does not define a separate host-language behavior.")


@pytest.fixture(scope="module")
def world():
    api = links.load_api()
    rules = links.load_rules()
    rows = json.loads((HERE / "rust-public-api-surface.json").read_text())["items"]
    mapping = json.loads((HERE / "rust-public-api-map.json").read_text())["items"]
    codes = links.case_codes(json.loads((HERE / "cases.json").read_text()))
    reached = inventory.reached_by_all_sdks()
    return api, rules, rows, mapping, codes, reached


def evaluate(world, mapping=None, rules=None, reached=None, codes=None):
    api, base_rules, rows, base_map, base_codes, base_reached = world
    return inventory.evaluate(rows, base_map if mapping is None else mapping, api, base_rules if rules is None else rules,
                              base_reached if reached is None else reached, base_codes if codes is None else codes)


def first_row(world, **match):
    for row in world[2]:
        if all(row.get(k) == v for k, v in match.items()):
            return row
    raise AssertionError(f"no row {match}")


def mutated(world, row, entry):
    mapping = copy.deepcopy(world[3])
    mapping[row["id"]] = entry
    return mapping


def test_committed_map_is_fully_classified_linked_and_exercised(world):
    problems, unexercised, by_crate, bad = evaluate(world)
    assert problems == [] and unexercised == [] and not bad
    # the generated SDK crate and the native crates really are classified portable, not classified away
    assert by_crate["ish_harness"]["portable"] > 10000
    for crate in ("ish_core", "ish_engine", "ish_models", "ish_caps", "ish_data_plane", "ish_storage", "ish_workflows"):
        assert by_crate[crate].get("portable", 0) > 0, crate


def test_no_blanket_reason_anywhere(world):
    mapping = world[3]
    reasons = {e["reason"] for e in mapping.values() if e["classification"] == "rust-specific"}
    assert reasons <= set(world[1]["reasons"])
    assert all(len(r) < 40 for r in reasons), "map carries reason ids, not prose"
    assert BLANKET not in json.dumps(mapping)


def test_rejects_blanket_free_text_reason(world):
    row = first_row(world, crate="ish_core", kind="use")
    problems, _, _, bad = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": BLANKET}))
    assert row["id"] in bad and any("not an approved reason" in p for p in problems)


def test_rejects_empty_reason(world):
    row = first_row(world, crate="ish_core", kind="use")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": ""}))
    assert any("not an approved reason" in p for p in problems)


def test_rejects_reason_for_another_crate(world):
    row = first_row(world, crate="ish_core", kind="use")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": "test-support-crate"}))
    assert any("not approved for crate ish_core" in p for p in problems)


def test_rejects_reason_for_another_item_kind(world):
    row = first_row(world, crate="ish_core", kind="use")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": "native-constant"}))
    assert any("not approved for item kind use" in p for p in problems)


def test_rejects_reason_outside_its_module(world):
    api, rules, rows, mapping, *_ = world
    row = next(r for r in rows if r["crate"] == "ish_data_plane" and r["kind"] == "function" and links.crate_source(r) != "paths.rs")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": "platform-path-normalization"}))
    assert any("not approved for module" in p for p in problems)


def test_rejects_rust_specific_on_a_declaration_that_implements_an_operation(world):
    # A generated SDK method is portable: it cannot be waved through as rust-specific, even with a real reason id.
    row = next(r for r in world[2] if r["crate"] == "ish_harness" and r["kind"] == "function" and r.get("parent") == "Agent")
    for reason in world[1]["reasons"]:
        problems, *_ = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": reason}))
        assert problems, reason


def test_rejects_internal_operation_reason_for_an_exercised_type(world):
    row = next(r for r in world[2] if r["crate"] == "ish_harness" and r["kind"] == "struct" and r["name"] == "AgentRunResponse")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": "internal-operation-type"}))
    assert any("Rust-internal operations" in p for p in problems)


def test_rejects_host_binding_reason_for_a_core_error(world):
    row = next(r for r in world[2] if r["crate"] == "ish_harness" and r["kind"] == "struct" and r["name"] == "ApprovalRequiredError")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "rust-specific", "reason": "host-binding-error"}))
    assert any("errors.host" in p for p in problems)


def test_rejects_portable_link_that_does_not_resolve(world):
    row = first_row(world, crate="ish_harness", kind="struct", name="A2aRouter")
    for link in ({"kind": "operation", "id": "no.such.operation"}, {"kind": "class", "id": "NoSuchClass"},
                 {"kind": "type", "id": "NoSuchType"}, {"kind": "member", "id": "A2aRouter.no_such_member"},
                 {"kind": "error", "id": "NoSuchError"}, {"kind": "operation_group", "id": "no_such_prefix."},
                 {"kind": "operation", "id": "approval.snapshot.prepare"},  # internal: exposed by no SDK
                 {"kind": "nonsense", "id": "x"}, {"kind": "class"}, "A2aRouter"):
        problems, _, _, bad = evaluate(world, mutated(world, row, {"classification": "portable", "link": link}))
        assert row["id"] in bad and problems, link


def test_a_class_taken_by_a_constructor_as_an_open_object_is_reached_through_it(world):
    api = world[0]
    assert api.class_own_ops("SandboxBackend") == set()
    assert api.class_ops("SandboxBackend") == api.class_ops("Sandbox") != set()


def test_rejects_portable_entry_without_a_link(world):
    row = first_row(world, crate="ish_harness", kind="struct", name="A2aRouter")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "portable"}))
    assert problems


def test_rejects_link_to_another_declarations_entry(world):
    # The link resolves, but it is not the entry this declaration implements.
    row = first_row(world, crate="ish_harness", kind="struct", name="A2aRouter")
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "portable", "link": {"kind": "class", "id": "Agent"}}))
    assert any("not the one this declaration implements" in p for p in problems)
    native = next(r for r in world[2] if r["crate"] == "ish_storage" and links.crate_source(r) == "mailbox.rs" and r["kind"] == "function")
    problems, *_ = evaluate(world, mutated(world, native, {"classification": "portable", "link": {"kind": "operation_group", "id": "mcp."}}))
    assert any("not the one this declaration implements" in p or "rule gives" in p for p in problems)


def test_rejects_unclassified_unknown_and_stale_entries(world):
    row = first_row(world, crate="ish_harness", kind="struct", name="A2aRouter")
    mapping = copy.deepcopy(world[3])
    del mapping[row["id"]]
    problems, _, _, bad = evaluate(world, mapping)
    assert row["id"] in bad and any("not classified" in p for p in problems)
    problems, *_ = evaluate(world, mutated(world, row, {"classification": "unknown"}))
    assert any("neither portable nor rust-specific" in p for p in problems)
    mapping = copy.deepcopy(world[3])
    mapping["0" * 64] = {"classification": "rust-specific", "reason": "native-constant"}
    problems, *_ = evaluate(world, mapping)
    assert any("not a current public declaration" in p for p in problems)


def test_rejects_extra_keys(world):
    row = first_row(world, crate="ish_harness", kind="struct", name="A2aRouter")
    entry = copy.deepcopy(world[3][row["id"]])
    entry["contract_ids"] = ["abi.generic-operation-invoke"]
    problems, *_ = evaluate(world, mutated(world, row, entry))
    assert any("unexpected" in p for p in problems)


def test_portable_entry_is_not_coverage_until_its_operations_are_exercised(world):
    row = first_row(world, crate="ish_harness", kind="struct", name="A2aRouter")
    entry = world[3][row["id"]]
    assert entry["classification"] == "portable"
    _, unexercised, _, bad = evaluate(world, reached=set())
    assert row["id"] in unexercised and not bad
    needed = set(world[0].resolve(entry["link"])["ops"])
    _, unexercised, *_ = evaluate(world, reached=set(world[5]) - needed)
    assert row["id"] in unexercised
    # error links need their codes asserted by a case
    err = next(r for r in world[2] if r["crate"] == "ish_harness" and r["name"] == "ApprovalRequiredError" and r["kind"] == "struct")
    _, unexercised, *_ = evaluate(world, codes=set())
    assert err["id"] in unexercised


def test_run_coverage_counts_portable_complete_only_when_linked_and_exercised(world):
    api, rules, rows, mapping, codes, reached = world
    row = first_row(world, crate="ish_harness", kind="struct", name="A2aRouter")
    entry = mapping[row["id"]]

    def cover(entry=entry, reached=reached, matrix=True):
        return links.coverage_row(row, entry, api, rules, reached, codes, matrix)

    assert cover()["complete"] and cover()["contract_ids"]
    assert not cover(reached=set())["complete"]
    assert not cover(matrix=False)["complete"]
    assert not cover(entry=None)["complete"]
    assert not cover(entry={"classification": "portable", "link": {"kind": "class", "id": "Agent"}})["complete"]
    assert not cover(entry={"classification": "rust-specific", "reason": BLANKET})["complete"]
    assert not cover(entry={"classification": "rust-specific", "reason": "native-constant"})["complete"]
    native = next(r for r in rows if r["crate"] == "ish_core" and r["kind"] == "use")
    assert links.coverage_row(native, mapping[native["id"]], api, rules, set(), codes, True)["complete"]  # reviewed native-only
    assert not links.coverage_row(native, {"classification": "rust-specific", "reason": BLANKET}, api, rules, reached, codes, True)["complete"]


def test_rejects_unapproved_or_unresolved_rules(world):
    api, rules = world[0], world[1]
    assert links.check_rules(api, rules) == []
    bad = copy.deepcopy(rules)
    bad["native"][0]["reason"] = BLANKET
    assert any("unapproved reason" in p for p in links.check_rules(api, bad))
    bad = copy.deepcopy(rules)
    bad["reasons"]["rust-module-path"]["text"] = "native"
    assert any("reviewable explanation" in p for p in links.check_rules(api, bad))
    bad = copy.deepcopy(rules)
    bad["native"].insert(0, {"crate": "ish_core", "source": "lib.rs", "link": {"kind": "operation_group", "id": "no_such_prefix."}})
    assert any("does not resolve" in p for p in links.check_rules(api, bad))
    bad = copy.deepcopy(rules)
    bad["native"].append({"crate": "ish_harness", "link": {"kind": "namespace", "id": "top"}})
    assert any("generated crate" in p for p in links.check_rules(api, bad))
    bad = copy.deepcopy(rules)
    bad["type_links"]["AgentRunResponse"] = {"kind": "namespace", "id": "top"}
    assert any("reaches operations by itself" in p for p in links.check_rules(api, bad))
    bad = copy.deepcopy(rules)
    bad["type_links"]["NoSuchType"] = {"kind": "namespace", "id": "top"}
    assert any("not a described type" in p for p in links.check_rules(api, bad))


def test_a_declaration_no_rule_covers_is_rejected(world):
    api, rules, rows, mapping, codes, reached = world
    no_rules = copy.deepcopy(rules)
    no_rules["native"] = [r for r in no_rules["native"] if r["crate"] != "ish_eval"]
    row = next(r for r in rows if r["crate"] == "ish_eval" and r["kind"] == "function")
    problems, _ = links.check_entry(row, mapping[row["id"]], api, no_rules)
    assert any("no classification rule" in p for p in problems)


def test_unmapped_native_crate_declarations_cannot_hide_behind_a_crate_wide_reason(world):
    # Every approved reason is tied to specific item kinds or modules; none is approved for functions and structs of an
    # engine crate, so a portable operation implemented there must be linked.
    api, rules, rows, mapping, *_ = world
    for crate in ("ish_core", "ish_engine", "ish_models", "ish_caps", "ish_data_plane", "ish_storage", "ish_workflows",
                  "ish_context", "ish_server", "ish_eval"):
        for row in rows:
            if row["crate"] == crate and row["kind"] == "function" and mapping[row["id"]]["classification"] == "rust-specific":
                assert mapping[row["id"]]["reason"] in ("platform-path-normalization", "model-http-transport"), (crate, row["name"])


def test_help_and_unknown_arguments_write_nothing(monkeypatch):
    ran = []
    monkeypatch.setattr(inventory, "generate", lambda: ran.append("generate") or 0)
    monkeypatch.setattr(inventory, "check", lambda: ran.append("check") or 0)
    for argv, status in ((["--help"], 0), (["--chekc"], 2), (["surface.json"], 2), (["--check", "extra"], 2)):
        with pytest.raises(SystemExit) as stopped:
            inventory.main(argv)
        assert stopped.value.code == status, argv
    assert ran == []
    assert inventory.main(["--check"]) == 0 and inventory.main([]) == 0
    assert ran == ["check", "generate"]


def committed_files():
    return tuple(json.loads(path.read_text()) for path in (inventory.OUTPUT, inventory.MAPPING, inventory.CAPABILITIES))


def moved(files):
    """The files as rustdoc writes them after a line was added above every declaration and its items were renumbered, by a version
    that writes one more null member."""
    surface, mapping, capabilities = copy.deepcopy(files)

    def renumber(value):
        if isinstance(value, list):
            return [item + 1000 if type(item) is int else renumber(item) for item in value]
        return {key: renumber(item) for key, item in value.items()} if isinstance(value, dict) else value

    entries = mapping["items"]
    mapping["items"] = {}
    for row in surface["items"]:
        old = row["id"]
        row.update(id=f"moved-{old}", line=(row["line"] or 0) + 1, signature={**renumber(row["signature"]), "added": None})
        mapping["items"][row["id"]] = entries[old]
    capabilities["rust_public_api_inventory"]["surface_fingerprint"] = "moved"
    return surface, mapping, capabilities


def test_a_moved_line_is_no_difference_and_a_changed_declaration_is_named():
    files = committed_files()
    assert inventory.differences(files, moved(files)) == []

    surface, mapping, capabilities = moved(files)
    row = next(r for r in surface["items"] if r["kind"] == "struct" and r["crate"] == "ish_caps")
    row["name"] = "RenamedForTheTest"
    old_name = next(r["name"] for r in files[0]["items"] if f"moved-{r['id']}" == row["id"])
    # The struct under both names, and each trait it implements with it.
    assert row["trait_impls"]
    assert sorted(inventory.differences(files, (surface, mapping, capabilities))) == sorted(
        f"{said}: {what}ish_caps::{name} ({row['source']})"
        for said, name in (("in the crates, but not committed", "RenamedForTheTest"), ("committed, but not in the crates", old_name))
        for what in ("struct ", *(f"impl {trait} for " for trait in row["trait_impls"])))

    surface, mapping, capabilities = moved(files)
    mapping["items"][surface["items"][0]["id"]] = {"classification": "other"}
    capabilities["rust_public_api_inventory"]["public_item_count"] += 1
    problems = inventory.differences(files, (surface, mapping, capabilities))
    assert len(problems) == 2 and problems[0].startswith("classified differently: ") and "public_item_count" in problems[1]


def rustdoc(*impls, line=1, first=10):
    """rustdoc JSON of a crate with the struct X and the given trait impls, numbered from `first`."""
    numbered = {str(first + n): impl for n, impl in enumerate(impls)}
    struct = {"kind": {"plain": {"fields": [], "has_stripped_fields": False}}, "impls": [int(n) for n in numbered], "generics": {"params": [], "where_predicates": []}}
    item = {"name": "X", "visibility": "public", "docs": None, "span": {"filename": "crates/ish-demo/src/lib.rs", "begin": [line, 1]}, "inner": {"struct": struct}}
    root = {"name": "ish_demo", "visibility": "public", "docs": None, "span": None, "inner": {"module": {"items": [1]}}}
    return {"root": 0, "index": {"0": root, "1": item, **{n: {"visibility": "default", "inner": {"impl": impl}} for n, impl in numbered.items()}}}


def trait_impl(trait, *arguments, blanket=None):
    args = {"angle_bracketed": {"args": [{"type": {"resolved_path": {"path": a, "id": 7, "args": None}}} for a in arguments], "constraints": []}} if arguments else None
    return {"trait": {"path": trait, "id": 3, "args": args}, "for": {"resolved_path": {"path": "X", "id": 1, "args": None}},
            "generics": {"params": [], "where_predicates": []}, "is_negative": False, "is_synthetic": False, "blanket_impl": blanket, "items": [99]}


def test_an_added_a_removed_and_a_swapped_trait_impl_are_seen_and_a_moved_line_is_not(tmp_path, monkeypatch):
    monkeypatch.setattr(inventory, "DOCS", tmp_path)

    def files(document):
        (tmp_path / "ish_demo.json").write_text(json.dumps(document))
        rows, _ = inventory.extract_rows()
        return {"items": rows}, {"items": {}}, {"rust_public_api_inventory": {}}

    clone, from_a, from_b, any_type = trait_impl("Clone"), trait_impl("From", "A"), trait_impl("From", "B"), trait_impl("Any", blanket={"generic": "T"})
    base = files(rustdoc(clone, from_a, any_type))
    assert inventory.differences(base, files(rustdoc(clone, from_a, any_type, line=9, first=50))) == []

    said = lambda *impls: [p for p in inventory.differences(base, files(rustdoc(*impls))) if ": impl " in p]  # noqa: E731
    added = said(clone, from_a, any_type, trait_impl("Copy"))
    assert len(added) == 1 and added[0].startswith("in the crates, but not committed: impl Copy for ish_demo::X")
    removed = said(from_a, any_type)
    assert len(removed) == 1 and removed[0].startswith("committed, but not in the crates: impl Clone for ish_demo::X")
    swapped = said(clone, from_b, any_type)
    assert len(swapped) == 2 and '"A"' in swapped[0] and '"B"' in swapped[1]
    # One of the impls every type has: only the number of impls tells.
    assert inventory.differences(base, files(rustdoc(clone, from_a)))


def test_files_the_run_did_not_regenerate_are_refused(tmp_path, capsys):
    stamp = tmp_path / "started"
    stamp.touch()
    assert inventory.main(["--compare-committed", str(stamp)]) == 1
    assert "not regenerated by this run: rust-public-api-surface.json" in capsys.readouterr().err
