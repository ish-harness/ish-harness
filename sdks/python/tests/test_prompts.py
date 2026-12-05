from ish import assemble_system_prompt


def test_prompt_assembly_uses_shared_subagent_and_context_formatting():
    prompt = assemble_system_prompt(
        "Base rules",
        [("researcher", "Find sources")],
        [("ticket", "T-42")],
        "Context tools available",
    )
    assert prompt == (
        "Base rules\n\n### Available Subagents\n"
        "Delegate to subagents using the `task` tool:\n"
        "- `researcher`: Find sources\n\n"
        "### Shared Context: `ticket`\nT-42\n\n"
        "Context tools available"
    )


def test_unset_prompt_fields_are_left_to_rust(monkeypatch):
    import json
    from ish import _ish_core

    original = _ish_core.ish_invoke_json_py
    calls = []

    def invoke(operation, payload):
        calls.append((operation, json.loads(payload)))
        return original(operation, payload)

    monkeypatch.setattr(_ish_core, "ish_invoke_json_py", invoke)
    assemble_system_prompt()
    assert calls == [("prompt.assemble", {})]
