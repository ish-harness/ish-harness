from ish import AgentRequest
from mock_model import host_model, host_of, MockModel
import json
import pytest
from ish.errors import IshError, PermissionDeniedError
from pathlib import Path
import ish
from ish import (
    Agent,
    workflow,
    ModelResponse,
    Skill,
    SkillCatalog,
    ToolCall,
)


def test_parse_skill_markdown():
    sample_md = """---
name: github-triage
description: Triage GitHub issues, pull requests, and discussions.
compatibility: python >= 3.10
metadata:
  version: 1.2.0
  author: ish-team
---
# GitHub Triage Instructions
When triaging issues:
1. Inspect labels
2. Check for minimal reproduction
"""
    from ish.functions import parse_skill_markdown
    r = parse_skill_markdown(content=sample_md)
    fm, body = r["frontmatter"], r["body"]
    assert fm["name"] == "github-triage"
    assert fm["description"] == "Triage GitHub issues, pull requests, and discussions."
    assert fm["compatibility"] == "python >= 3.10"
    assert fm["metadata"]["version"] == "1.2.0"
    assert fm["metadata"]["author"] == "ish-team"
    assert "When triaging issues:" in body


def test_skill_directory_loading_and_references(tmp_path):
    skill_dir = tmp_path / "table-cleanup"
    skill_dir.mkdir()
    (skill_dir / "references").mkdir()
    (skill_dir / "scripts").mkdir()

    # Create SKILL.md
    (skill_dir / "SKILL.md").write_text(
        """---
name: table-cleanup
description: Clean and normalize database tables
metadata:
  format: csv
---
# Table Cleanup Guide
Use validate_table before loading into production.
""",
        encoding="utf-8", newline="",
    )

    # Create reference file
    (skill_dir / "references" / "schema.json").write_text(
        '{"type": "table"}', encoding="utf-8", newline=""
    )

    # Create script file
    (skill_dir / "scripts" / "clean.py").write_text(
        'print("cleaning")', encoding="utf-8", newline=""
    )

    registry = SkillCatalog()
    try:
        loaded = registry.add_search_path(path=str(skill_dir))
        assert loaded["loaded"] == ["table-cleanup"]
        assert registry.list() == [["table-cleanup", "Clean and normalize database tables"]]
        assert "Table Cleanup Guide" in registry.get("table-cleanup")

        # Level 3 reference reads go through the shared Rust catalog operation.
        assert registry.read_reference(
            skill_dir=str(skill_dir), skill_name="table-cleanup", relative_path="references/schema.json"
        ) == '{"type": "table"}'
        assert registry.read_reference(
            skill_dir=str(skill_dir), skill_name="table-cleanup", relative_path="scripts/clean.py"
        ) == 'print("cleaning")'

        # Rust owns traversal rejection and its error mapping.
        with pytest.raises(
            PermissionDeniedError,
            match=r"PermissionError: Access denied: '\.\./outside\.txt' outside skill directory\.",
        ):
            registry.read_reference(skill_dir=str(skill_dir), skill_name="table-cleanup", relative_path="../outside.txt")
    finally:
        registry.close()


def test_skill_registry_and_catalog(tmp_path):
    skills_root = tmp_path / "skills"
    skills_root.mkdir()

    for name, desc in [
        ("linting", "Run code linters"),
        ("testing", "Run pytest test suite"),
    ]:
        d = skills_root / name
        d.mkdir()
        (d / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: {desc}\n---\n# {name} instructions",
            encoding="utf-8", newline="",
        )

    registry = SkillCatalog()
    registry.add_search_path(path=str(skills_root))
    assert len(registry.list()) == 2
    assert registry.get("linting") is not None
    assert registry.get("testing") is not None

    activated = registry.activate_stateless("linting", ["testing"], max_active=1)
    assert activated == {"name": "linting", "description": "Run code linters", "content": "# linting instructions",
                         "active_skills": ["linting"], "evicted": ["testing"]}

    current = registry.activate("linting", max_active=1)
    assert current["active_skills"] == ["linting"]
    current = registry.activate("testing", max_active=1)
    assert current["active_skills"] == ["testing"]
    assert current["evicted"] == ["linting"]
    assert registry.active_skills() == ["testing"]
    assert registry.deactivate("testing") == []
    assert registry.active_skills() == []

    catalog = registry.get_catalog_prompt()
    assert "## Available Skills" in catalog
    assert "- **linting**: Run code linters" in catalog
    assert "- **testing**: Run pytest test suite" in catalog

    compact_catalog = registry.get_catalog_prompt(catalog_format="compact")
    assert compact_catalog == (
        "## Available Skills (use `read_skill(name)`)\n"
        "- `linting`: Run code linters\n"
        "- `testing`: Run pytest test suite"
    )
    with pytest.raises(IshError, match="Unsupported skill catalog format 'unknown'; expected 'standard' or 'compact'"):
        registry.get_catalog_prompt(catalog_format="unknown")


def test_skill_catalog_numeric_validation_is_owned_by_rust():
    registry = SkillCatalog()
    try:
        with pytest.raises(IshError, match="limit must be a non-negative integer"):
            registry.search(query="anything", limit=-1)
        with pytest.raises(IshError, match="limit must be a non-negative integer"):
            registry.search(query="anything", limit=True)
        with pytest.raises(IshError, match="max_items must be a non-negative integer"):
            registry.get_catalog_prompt(max_items=-1)
        with pytest.raises(IshError, match="max_active must be a non-negative integer or null"):
            registry.agent_tools(max_active=-1)
    finally:
        registry.close()


def test_python_tools_files_are_not_loaded_as_skill_features(tmp_path):
    skills_root = tmp_path / "skills"
    valid = skills_root / "valid"
    invalid = skills_root / "broken-tools"
    valid.mkdir(parents=True)
    invalid.mkdir()
    (valid / "SKILL.md").write_text(
        "---\nname: valid\ndescription: Good skill\n---\nBody", encoding="utf-8", newline=""
    )
    (invalid / "SKILL.md").write_text("---\nname: broken\n---\nBody", encoding="utf-8", newline="")
    (invalid / "tools.py").write_text(
        "raise RuntimeError('tool setup failed')\n", encoding="utf-8", newline=""
    )

    registry = SkillCatalog()
    registry.add_search_path(path=str(skills_root))

    assert registry.get("valid") is not None
    assert registry.get("broken") is not None
    assert {name for name, _description in registry.list()} == {"valid", "broken"}


def test_skill_scripts_and_python_tools_remain_inert(tmp_path):
    skills_root = tmp_path / "skills"
    skill_dir = skills_root / "scripted"
    scripts_dir = skill_dir / "scripts"
    scripts_dir.mkdir(parents=True)
    marker = tmp_path / "executed.txt"
    (skill_dir / "SKILL.md").write_text(
        "---\nname: scripted\ndescription: Contains optional scripts\n---\nRead scripts only when needed.",
        encoding="utf-8", newline="",
    )
    (scripts_dir / "run.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('script ran')\n",
        encoding="utf-8",
    )
    (skill_dir / "tools.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('tools imported')\ntools = []\n",
        encoding="utf-8",
    )

    catalog = SkillCatalog()
    catalog.add_search_path(path=str(skills_root))
    assert catalog.get("scripted") is not None
    catalog.activate("scripted")
    assert not marker.exists()

    catalog.add_search_path(path=str(skills_root))
    assert not marker.exists()


def test_skill_catalog_ignores_python_tools_file(tmp_path):
    skill_dir = tmp_path / "single-skill"
    skill_dir.mkdir()
    marker = tmp_path / "tools-imported.txt"
    (skill_dir / "SKILL.md").write_text(
        "---\nname: single-skill\ndescription: A test skill\n---\nInstructions.",
        encoding="utf-8", newline="",
    )
    (skill_dir / "tools.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('imported')\ntools = []\n",
        encoding="utf-8",
    )

    registry = SkillCatalog()
    try:
        registry.add_search_path(path=str(skill_dir))
        assert registry.get("single-skill") == "Instructions."
        assert not marker.exists()
        registry.get("single-skill")
        assert not marker.exists()
    finally:
        registry.close()


def test_catalog_rust_management_surface_returns_loads_and_removes_skills(tmp_path):
    registry = SkillCatalog()
    skill_dir = tmp_path / "field-guide"
    references = skill_dir / "references"
    references.mkdir(parents=True)
    markdown = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n"
    (skill_dir / "SKILL.md").write_text(markdown, encoding="utf-8", newline="")
    (references / "trace.md").write_text("trace-id: span-7\n", encoding="utf-8", newline="")

    loaded = registry.add_search_path(path=str(tmp_path))
    assert loaded == {"loaded": ["field-guide"], "diagnostics": []}
    repeated = registry.add_search_path(path=str(tmp_path))
    assert repeated == {"loaded": ["field-guide"], "diagnostics": []}
    assert registry.list_files(skill_dir=str(skill_dir)) == ["references/trace.md"]
    assert (
        registry.read_reference(skill_dir=str(skill_dir), skill_name="field-guide", relative_path="references/trace.md")
        == "trace-id: span-7\n"
    )
    assert registry.parse_markdown(content=markdown) == {
        "frontmatter": {"name": "field-guide", "description": "Read trace detail"},
        "body": "# Field Guide\nUse trace ids.",
    }

    registry.register(name="retire-me", description="Temporary", content="Remove this skill")
    assert registry.remove(name="retire-me") is True
    assert registry.remove(name="retire-me") is False
    assert registry.get("retire-me") is None


def test_catalog_does_not_cache_skill_state_outside_rust():
    from ish.functions import abi_invoke

    registry = SkillCatalog()
    try:
        registry.register(name="one-source", description="Rust owns this", content="body")
        assert registry.get("one-source") == "body"
        abi_invoke(
            "skills.remove", {"handle": registry._handle, "name": "one-source"}
        )
        assert registry.get("one-source") is None
        assert not hasattr(registry, "_skills")
    finally:
        registry.close()


@pytest.mark.asyncio
async def test_agent_progressive_disclosure_with_skills(tmp_path):
    skills_dir = tmp_path / "skills"
    skill_a = skills_dir / "sec-audit"
    skill_a.mkdir(parents=True)
    (skill_a / "references").mkdir()

    (skill_a / "SKILL.md").write_text(
        """---
name: sec-audit
description: Security auditing and vulnerability scanning
---
# Security Audit Checklist
1. Scan dependencies for CVEs.
2. Check for hardcoded API keys.
See references/cve_rules.md for the scoring policy.
""",
        encoding="utf-8", newline="",
    )
    (skill_a / "references" / "cve_rules.md").write_text(
        "CVSS score >= 7.0 is critical.", encoding="utf-8", newline=""
    )

    # Mock Model simulating progressive disclosure:
    # 1. Model sees catalog in prompt, calls read_skill("sec-audit")
    # 2. Model receives instructions, then calls read_skill("sec-audit", "references/cve_rules.md")
    # 3. Model outputs final answer
    mock_model = MockModel(
        [
            ModelResponse(
                content="Checking security audit instructions...",
                tool_calls=[
                    ToolCall(name="read_skill", arguments={"name": "sec-audit"})
                ],
            ),
            ModelResponse(
                content="Reading CVE rules...",
                tool_calls=[
                    ToolCall(
                        name="read_skill",
                        arguments={
                            "name": "sec-audit",
                            "file_path": "references/cve_rules.md",
                        },
                    )
                ],
            ),
            ModelResponse(
                content="Audit complete: High severity policy enforced.", tool_calls=[]
            ),
        ]
    )

    registry = SkillCatalog()
    registry.add_search_path(path=str(skills_dir))
    agent = host_of(Agent(request=AgentRequest(
        agent_name="sec_bot",
        model_provider=host_model(mock_model),
        skill_catalog_handle=registry,
    )))

    # 1. Level 1 check: Rust's plan injects the catalog into the system prompt
    planned = agent._assemble_instructions()
    assert "## Available Skills" in planned
    assert "- **sec-audit**: Security auditing" in planned
    assert "read_skill" in agent.primitives

    # 2. Execution check: Model progressively activates skill and references
    result = await agent.run_async("Please perform a security audit.")
    assert "Audit complete" in result.content
    assert result.tool_calls_count == 2


@pytest.mark.asyncio
async def test_user_can_add_ish_workflow_as_script_inside_skill(tmp_path):
    """Verifies that users can freely author an ish workflow as a script inside a skill without forcing it."""
    skill_dir = tmp_path / "pipeline-skill"
    skill_dir.mkdir()
    scripts_dir = skill_dir / "scripts"
    scripts_dir.mkdir()

    (skill_dir / "SKILL.md").write_text(
        """---
name: data-enricher
description: Enriches customer records using a durable pipeline
---
# Data Enricher
Run the enrichment pipeline defined in scripts/pipeline.py.
""",
        encoding="utf-8", newline="",
    )

    # User authors an ish workflow as a script inside the skill
    async def enrich_step(record_id: str) -> dict:
        return {"id": record_id, "status": "enriched"}

    @workflow(name='enrich_pipeline', description='Test helper for enrich_pipeline.')
    async def run_enrichment(record_id: str) -> dict:
        return await enrich_step(record_id)

    # The workflow runs cleanly as standard executable code
    result = await run_enrichment("rec_999")
    assert result == {"id": "rec_999", "status": "enriched"}

    # And the skill documentation cleanly references it
    registry = SkillCatalog()
    try:
        registry.add_search_path(path=str(skill_dir))
        assert "scripts/pipeline.py" in registry.get("data-enricher")
    finally:
        registry.close()


@pytest.mark.asyncio
async def test_agentskills_reference_md_files_and_fallback_resolution(tmp_path):
    """Verifies agentskills.io standard references directory containing REFERENCE.md, FORMS.md, and markdown guides."""
    skill_dir = tmp_path / "compliance-skill"
    skill_dir.mkdir()
    ref_dir = skill_dir / "references"
    ref_dir.mkdir()

    (skill_dir / "SKILL.md").write_text(
        """---
name: compliance-review
description: Review documents against regulatory standards
---
# Compliance Review
Follow the guidelines in references/REFERENCE.md and forms in references/FORMS.md.
""",
        encoding="utf-8", newline="",
    )

    # Standard agentskills.io reference markdown files
    (ref_dir / "REFERENCE.md").write_text(
        "# Technical Reference\nSEC Rule 17a-4 specifications.", encoding="utf-8", newline=""
    )
    (ref_dir / "FORMS.md").write_text(
        "# Form Templates\nForm ADV-W template format.", encoding="utf-8", newline=""
    )

    registry = SkillCatalog()
    try:
        registry.add_search_path(path=str(skill_dir))

        # Catalog file operations invoke Rust directly.
        refs = registry.list_files(skill_dir=str(skill_dir))
        assert "references/REFERENCE.md" in refs
        assert "references/FORMS.md" in refs
        ref_doc = registry.read_reference(
            skill_dir=str(skill_dir), skill_name="compliance-review", relative_path="references/REFERENCE.md"
        )
        assert "SEC Rule 17a-4" in ref_doc
        forms_doc = registry.read_reference(skill_dir=str(skill_dir), skill_name="compliance-review", relative_path="FORMS.md")
        assert "Form ADV-W" in forms_doc

        read_skill = next(t for t in registry.agent_tools() if t.name == "read_skill")
        overview = await read_skill(name="compliance-review")
        overview_result = json.loads(overview)
        assert "# Compliance Review" in overview_result["content"]
        assert overview_result["references"] == [
            "references/FORMS.md",
            "references/REFERENCE.md",
        ]
    finally:
        registry.close()


def test_skill_and_agent_expose_no_python_only_skill_bundles():
    skill = Skill(name="review", content="Read the review guide.")
    agent = Agent(request=AgentRequest(model_provider=host_model(MockModel([]))))
    assert not hasattr(skill, "tools")
    assert not hasattr(skill, "subagents")
    assert not hasattr(skill, "memory")
    assert not hasattr(agent, "mount_skill")
    assert not hasattr(agent, "unmount_skill")



@pytest.mark.asyncio
async def test_hundreds_of_skills_progressive_search_and_load():
    """Verifies that an agent with 150+ skills does not bloat its prompt, searches dynamically, and loads the target skill on-demand."""
    registry = SkillCatalog()

    # Generate 150 diverse skills
    for i in range(150):
        skill = Skill(
            name=f"skill_module_{i:03d}",
            description=f"Automated handler for cloud component {i:03d}",
            content=f"# Guide for Component {i:03d}\nStep 1: Check health.\nStep 2: Apply patch {i:03d}.",
        )
        registry.register(name=skill.name, description=skill.description, content=skill.content)

    # Add a targeted specialized skill
    target_skill = Skill(
        name="k8s-pod-recovery",
        description="Troubleshoot and recover CrashLoopBackOff pods in Kubernetes clusters.",
        content="# Kubernetes Pod Recovery Protocol\n1. Run kubectl logs.\n2. Inspect exit code.\n3. Roll back deployment if exit code is 137 (OOMKilled).",
    )
    registry.register(name=target_skill.name, description=target_skill.description, content=target_skill.content)

    assert len(registry.list()) == 151

    # 1. Level 1 Catalog Check: Does not dump all 151 skills into prompt
    catalog = registry.get_catalog_prompt(max_items=40)
    assert "151 skills cataloged" in catalog
    assert "search_skills(query)" in catalog
    # The full list of 151 skills is NOT printed to avoid token bloat
    assert "skill_module_149" not in catalog

    # 2. Simulate agent execution with 150+ skills:
    # Model uses search_skills -> finds k8s-pod-recovery -> calls read_skill -> completes recovery
    mock_model = MockModel(
        [
            # Step 1: Agent searches skills catalog for Kubernetes recovery
            ModelResponse(
                content="Searching for pod recovery skill...",
                tool_calls=[
                    ToolCall(
                        name="search_skills",
                        arguments={"query": "kubernetes pod CrashLoopBackOff"},
                    )
                ],
            ),
            # Step 2: Agent reads the specific target skill found
            ModelResponse(
                content="Loading pod recovery playbook...",
                tool_calls=[
                    ToolCall(
                        name="read_skill", arguments={"name": "k8s-pod-recovery"}
                    )
                ],
            ),
            # Step 3: Agent executes resolution based on the loaded instructions
            ModelResponse(
                content="Recovery plan executed: Pod inspected and rolled back per protocol.",
                tool_calls=[],
            ),
        ]
    )

    agent = host_of(Agent(request=AgentRequest(
        agent_name="cloud_sre",
        model_provider=host_model(mock_model),
        skill_catalog_handle=registry,
    )))

    assert "search_skills" in agent.primitives
    assert "read_skill" in agent.primitives

    result = await agent.run_async("Pod prod-api is in CrashLoopBackOff. Help me recover it.")
    assert "Recovery plan executed" in result.content
    assert result.tool_calls_count == 2
