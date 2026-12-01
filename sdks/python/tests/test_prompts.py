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
