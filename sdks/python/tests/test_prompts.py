from ish import PromptAssembler


def test_prompt_assembly_uses_shared_subagent_and_context_formatting():
    prompt = PromptAssembler().assemble(
        base_instructions="Base rules",
        subagents=[{"name": "researcher", "description": "Find sources"}],
        context_projections=[{"key": "ticket", "value": "T-42"}],
        context_block="Context tools available",
    )
    assert prompt == (
        "Base rules\n\n### Available Subagents\n"
        "Delegate to subagents using the `task` tool:\n"
        "- `researcher`: Find sources\n\n"
        "### Shared Context: `ticket`\nT-42\n\n"
        "Context tools available"
    )


def test_unset_prompt_fields_are_left_to_rust(monkeypatch):
    from ish import _kernel

    original = _kernel.call
    calls = []

    def invoke(operation, payload):
        calls.append((operation, payload))
        return original(operation, payload)

    monkeypatch.setattr(_kernel, "call", invoke)
    PromptAssembler().assemble()
    assert calls == [("prompt.assemble", {})]
