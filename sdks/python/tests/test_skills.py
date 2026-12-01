import json
import pytest
from pathlib import Path
import ish
from ish import (
    Agent,
    Subagent,
    tool,
    workflow,
    step,
    ApprovalRequired,
    MemoryStore,
    MockModel,
    ModelResponse,
    SQLiteLogger,
    Skill,
    SkillRegistry,
    ToolCall,
    create_skill_tool,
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
    fm, body = ish.skills.parse_skill_markdown(sample_md)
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
        encoding="utf-8",
    )

    # Create reference file
    (skill_dir / "references" / "schema.json").write_text(
        '{"type": "table"}', encoding="utf-8"
    )

    # Create script file
    (skill_dir / "scripts" / "clean.py").write_text(
        'print("cleaning")', encoding="utf-8"
    )

    skill = Skill.from_directory(skill_dir)
    assert skill.name == "table-cleanup"
    assert skill.description == "Clean and normalize database tables"
    assert "Table Cleanup Guide" in skill.read_content()

    # Level 3 references
    assert skill.read_reference("references/schema.json") == '{"type": "table"}'
    assert skill.read_reference("scripts/clean.py") == 'print("cleaning")'

    # Security: Directory traversal must be blocked
    with pytest.raises(PermissionError):
        skill.read_reference("../outside.txt")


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
            encoding="utf-8",
        )

    registry = SkillRegistry(search_paths=[skills_root])
    assert len(registry.list_skills()) == 2
    assert registry.get("linting") is not None
    assert registry.get("testing") is not None

    activated = registry.activate("linting", ["testing"], max_active=1)
    assert activated.name == "linting"
    assert activated.description == "Run code linters"
    assert activated.content == "# linting instructions"
    assert activated.active_skills == ["linting"]
    assert activated.evicted == ["testing"]

    current = registry.activate_current("linting", max_active=1)
    assert current.active_skills == ["linting"]
    current = registry.activate_current("testing", max_active=1)
    assert current.active_skills == ["testing"]
    assert current.evicted == ["linting"]
    assert registry.active_skills == ["testing"]
    assert registry.deactivate_current("testing") == []
    assert registry.active_skills == []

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
    with pytest.raises(ValueError, match="Unsupported skill catalog format"):
        registry.get_catalog_prompt(catalog_format="unknown")


def test_skill_catalog_numeric_validation_is_owned_by_rust():
    registry = SkillRegistry()
    try:
        with pytest.raises(ValueError):
            registry.search("anything", limit=-1)
        with pytest.raises(ValueError):
            registry.search("anything", limit=True)
        with pytest.raises(ValueError):
            registry.get_catalog_prompt(max_items=-1)
        with pytest.raises(ValueError):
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
        "---\nname: valid\ndescription: Good skill\n---\nBody", encoding="utf-8"
    )
    (invalid / "SKILL.md").write_text("---\nname: broken\n---\nBody", encoding="utf-8")
    (invalid / "tools.py").write_text(
        "raise RuntimeError('tool setup failed')\n", encoding="utf-8"
    )

    registry = SkillRegistry(search_paths=[skills_root])

    assert registry.get("valid") is not None
    assert registry.get("broken") is not None
    diagnostics = registry.load_diagnostics
    assert diagnostics == ()

    registry.clear_load_diagnostics()
    assert registry.load_diagnostics == ()


def test_skill_scripts_and_python_tools_remain_inert(tmp_path):
    skills_root = tmp_path / "skills"
    skill_dir = skills_root / "scripted"
    scripts_dir = skill_dir / "scripts"
    scripts_dir.mkdir(parents=True)
    marker = tmp_path / "executed.txt"
    (skill_dir / "SKILL.md").write_text(
        "---\nname: scripted\ndescription: Contains optional scripts\n---\nRead scripts only when needed.",
        encoding="utf-8",
    )
    (scripts_dir / "run.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('script ran')\n",
        encoding="utf-8",
    )
    (skill_dir / "tools.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('tools imported')\ntools = []\n",
        encoding="utf-8",
    )

    catalog = SkillRegistry(search_paths=[skills_root])
    assert catalog.get("scripted") is not None
    assert catalog.get("scripted").tools == []
    catalog.activate_current("scripted")
    assert not marker.exists()

    catalog.add_search_path(skills_root)
    assert not marker.exists()


def test_skill_from_directory_ignores_python_tools_file(tmp_path):
    skill_dir = tmp_path / "single-skill"
    skill_dir.mkdir()
    marker = tmp_path / "tools-imported.txt"
    (skill_dir / "SKILL.md").write_text(
        "---\nname: single-skill\ndescription: A test skill\n---\nInstructions.",
        encoding="utf-8",
    )
    (skill_dir / "tools.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('imported')\ntools = []\n",
        encoding="utf-8",
    )

    skill = Skill.from_directory(skill_dir)
    assert skill.tools == []
    assert not marker.exists()

    Skill.from_directory(skill_dir)
    assert not marker.exists()


def test_catalog_rust_management_surface_returns_loads_and_removes_skills(tmp_path):
    registry = SkillRegistry()
    skill_dir = tmp_path / "field-guide"
    references = skill_dir / "references"
    references.mkdir(parents=True)
    markdown = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n"
    (skill_dir / "SKILL.md").write_text(markdown, encoding="utf-8")
    (references / "trace.md").write_text("trace-id: span-7\n", encoding="utf-8")

    loaded = registry.add_search_path(tmp_path)
    assert loaded.loaded == ["field-guide"]
    assert loaded.diagnostics == []
    repeated = registry.add_search_path(tmp_path)
    assert repeated.loaded == ["field-guide"]
    assert repeated.diagnostics == []
    assert registry.list_files(skill_dir) == ["references/trace.md"]
    assert (
        registry.read_reference(skill_dir, "field-guide", "references/trace.md")
        == "trace-id: span-7\n"
    )
    assert registry.parse_markdown(markdown) == {
        "frontmatter": {"name": "field-guide", "description": "Read trace detail"},
        "body": "# Field Guide\nUse trace ids.",
    }

    registry.register("retire-me", "Temporary", "Remove this skill")
    assert registry.remove("retire-me") is True
    assert registry.remove("retire-me") is False
    assert registry.get("retire-me") is None


def test_catalog_bind_tool_uses_skill_activation_without_mutating_original():
    registry = SkillRegistry()
    registry.register("incident-review", "Review incident evidence", "Use source notes.")

    @tool(name="review_document", description="Review a case document.")
    def review_document(case_id: str) -> str:
        return case_id

    bound = registry.bind_tool(review_document, "incident-review")

    assert bound is not review_document
    assert bound.name == review_document.name
    assert bound.requires_skill == "incident-review"
    assert review_document.requires_skill is None
    from ish import _ish_core

    original = _ish_core.ish_invoke_json_py

    def record_rust_validation(operation, payload):
        if operation == "async_job.format":
            assert '"validate_skill_name"' in payload
            assert '"skill_name": " "' in payload
        return original(operation, payload)

    _ish_core.ish_invoke_json_py = record_rust_validation
    try:
        with pytest.raises(ValueError, match="subagent name must not be blank"):
            registry.bind_tool(review_document, " ")
    finally:
        _ish_core.ish_invoke_json_py = original
    with pytest.raises(KeyError, match="not found"):
        registry.bind_tool(review_document, "missing")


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
        encoding="utf-8",
    )
    (skill_a / "references" / "cve_rules.md").write_text(
        "CVSS score >= 7.0 is critical.", encoding="utf-8"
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
                    ToolCall(name="read_skill", arguments={"skill_name": "sec-audit"})
                ],
            ),
            ModelResponse(
                content="Reading CVE rules...",
                tool_calls=[
                    ToolCall(
                        name="read_skill",
                        arguments={
                            "skill_name": "sec-audit",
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

    agent = Agent(
        name="sec_bot",
        model=mock_model,
        skills=[skills_dir],
    )

    # 1. Level 1 check: Catalog injected in system prompt
    assert "## Available Skills" in agent.instructions
    assert "- **sec-audit**: Security auditing" in agent.instructions
    assert "read_skill" in agent.primitives

    # 2. Execution check: Model progressively activates skill and references
    result = await agent.run("Please perform a security audit.")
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
        encoding="utf-8",
    )

    # User authors an ish workflow as a script inside the skill
    @step
    async def enrich_step(record_id: str) -> dict:
        return {"id": record_id, "status": "enriched"}

    @workflow(name="enrich_pipeline")
    async def run_enrichment(record_id: str) -> dict:
        return await enrich_step(record_id)

    # The workflow runs cleanly as standard executable code
    result = await run_enrichment("rec_999")
    assert result == {"id": "rec_999", "status": "enriched"}

    # And the skill documentation cleanly references it
    skill = Skill.from_directory(skill_dir)
    assert skill.name == "data-enricher"
    assert "scripts/pipeline.py" in skill.read_content()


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
        encoding="utf-8",
    )

    # Standard agentskills.io reference markdown files
    (ref_dir / "REFERENCE.md").write_text(
        "# Technical Reference\nSEC Rule 17a-4 specifications.", encoding="utf-8"
    )
    (ref_dir / "FORMS.md").write_text(
        "# Form Templates\nForm ADV-W template format.", encoding="utf-8"
    )

    skill = Skill.from_directory(skill_dir)

    # 1. References list discovery
    refs = skill.list_references()
    assert "references/REFERENCE.md" in refs
    assert "references/FORMS.md" in refs

    # 2. Reading via explicit path
    ref_doc = skill.read_reference("references/REFERENCE.md")
    assert "SEC Rule 17a-4" in ref_doc

    # 3. Reading via shorthand resolution (agents passing "FORMS.md")
    forms_doc = skill.read_reference("FORMS.md")
    assert "Form ADV-W" in forms_doc

    # 4. read_skill tool includes references in the Level 2 footer
    registry = SkillRegistry()
    registry.register(skill)
    tool = create_skill_tool(registry)

    overview = await tool("compliance-review")
    overview_result = json.loads(overview)
    assert "# Compliance Review" in overview_result["content"]
    assert overview_result["references"] == [
        "references/FORMS.md",
        "references/REFERENCE.md",
    ]


@pytest.mark.asyncio
async def test_skill_with_bundled_tools_and_subagents():
    """Verifies that a Skill can bundle executable tools and subagents as active capabilities."""

    @tool(name="calculate_discount", description="Calculate a discount percentage.")
    async def calculate_discount(amount: float, rate: float) -> str:
        return f"Discounted: {amount * (1 - rate):.2f}"

    async def fraud_scan(account_id: str) -> str:
        return f"Account {account_id} risk score: low"

    fraud_subagent = Subagent(
        fraud_scan,
        name="fraud_agent",
        description="Specialized subagent for fraud analysis.",
    )

    commerce_skill = Skill(
        name="commerce_suite",
        description="Suite for retail calculations and fraud checks.",
        instructions="Use calculate_discount for prices and fraud_agent for risk checks.",
        tools=[calculate_discount],
        subagents=[fraud_subagent],
    )

    mock_model = MockModel(
        [
            ModelResponse(
                content="Calculating discount...",
                tool_calls=[
                    ToolCall(
                        name="calculate_discount",
                        arguments={"amount": 100.0, "rate": 0.15},
                    )
                ],
            ),
            ModelResponse(
                content="Checking fraud risk...",
                tool_calls=[
                    ToolCall(
                        name="task",
                        arguments={
                            "subagent_name": "fraud_agent",
                            "prompt": "Check acc_123",
                        },
                    )
                ],
            ),
            ModelResponse(content="Finalized transaction.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="store_manager",
        model=mock_model,
        skills=[commerce_skill],
    )

    # Primitive registration check
    assert "calculate_discount" in agent.primitives
    assert "fraud_agent" in agent.primitives
    assert "task" in agent.primitives
    assert "### Active Skill: commerce_suite" in agent.instructions

    result = await agent.run("Process order for $100 on acc_123")
    assert "Finalized transaction" in result.content
    assert result.tool_calls_count == 2


@pytest.mark.asyncio
async def test_dynamic_activate_skill_at_runtime():
    """Verifies runtime progressive disclosure where an agent dynamically activates a skill via tool call."""

    @tool(name="inspect_packet", description="Deep inspect a network packet.")
    async def inspect_packet(packet_id: str) -> str:
        return f"Packet {packet_id} payload clean"

    forensics_skill = Skill(
        name="network_forensics",
        description="Inspect and dissect network packets.",
        instructions="Always inspect suspicious packets.",
        tools=[inspect_packet],
    )

    registry = SkillRegistry()
    registry.register(forensics_skill)

    mock_model = MockModel(
        [
            # Step 1: Agent inspects catalog and decides to activate skill
            ModelResponse(
                content="Activating forensics skill...",
                tool_calls=[
                    ToolCall(
                        name="activate_skill",
                            arguments={"name": "network_forensics"},
                    )
                ],
            ),
            # Step 2: Agent now has inspect_packet tool available and calls it
            ModelResponse(
                content="Running packet inspection...",
                tool_calls=[
                    ToolCall(name="inspect_packet", arguments={"packet_id": "pkt_777"})
                ],
            ),
            ModelResponse(content="Forensics complete: clean.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="sec_operator",
        model=mock_model,
        skills=registry,
    )

    # Rust keeps the host callback registered for the run lifetime but hides
    # it from the model until the shared skill catalog activates the skill.
    assert "inspect_packet" in agent.primitives
    assert agent.runner._wrapped_tools()["inspect_packet"].available_to_model() is False
    assert "activate_skill" in agent.primitives

    result = await agent.run("Analyze packet pkt_777")
    assert "Forensics complete: clean" in result.content
    # After activation, Rust exposes the pre-registered callback.
    assert "inspect_packet" in agent.primitives
    assert agent.runner._wrapped_tools()["inspect_packet"].available_to_model() is True
    assert agent.skill_registry.active_skills == ["network_forensics"]
    activation_result = next(
        m.content
        for m in result.history
        if m.role == "tool" and m.name == "activate_skill"
    )
    assert "Always inspect suspicious packets." in activation_result
    assert agent.unmount_skill("network_forensics") is True
    assert agent.skill_registry.active_skills == []
    assert "inspect_packet" in agent.primitives
    assert agent.runner._wrapped_tools()["inspect_packet"].available_to_model() is False


@pytest.mark.asyncio
async def test_skill_with_memory_and_approval_gate(tmp_path):
    """Verifies that a skill can bind scoped memory and pause at an approval gate."""
    mem_store = MemoryStore()
    mem_store.store("company_policy", "Wire transfers over $500 require approval.")

    @tool(name="execute_wire", description="Execute a wire transfer.")
    async def execute_wire(amount: float, recipient: str) -> str:
        return f"Transferred ${amount} to {recipient}"

    banking_skill = Skill(
        name="banking",
        description="Execute bank transactions with policy awareness.",
        tools=[execute_wire],
        memory=mem_store,
    )

    mock_model = MockModel(
        [
            ModelResponse(
                content="Initiating wire transfer...",
                tool_calls=[
                    ToolCall(
                        name="execute_wire",
                        arguments={"amount": 1000.0, "recipient": "Acme Inc"},
                    )
                ],
            ),
            ModelResponse(content="Transfer completed.", tool_calls=[]),
        ]
    )

    agent = Agent(
        name="banker",
        model=mock_model,
        skills=[banking_skill],
        require_approval=["execute_wire"],
        persistence=SQLiteLogger(db_path=str(tmp_path / "traces.db")),
    )

    # Memory tools should be mounted
    assert "recall_memory" in agent.primitives
    assert "persist_memory" in agent.primitives

    # Run agent: should halt at approval gate
    with pytest.raises(ApprovalRequired) as exc_info:
        await agent.run("Send $1000 to Acme Inc")

    signal = exc_info.value
    assert signal.action.name == "execute_wire"
    assert signal.action.arguments == {"amount": 1000.0, "recipient": "Acme Inc"}

    # Resume with approval
    final_res = await agent.resume(signal.snapshot_id, approved=True)
    assert "Transfer completed" in final_res.content


@pytest.mark.asyncio
async def test_hundreds_of_skills_progressive_search_and_load():
    """Verifies that an agent with 150+ skills does not bloat its prompt, searches dynamically, and loads the target skill on-demand."""
    registry = SkillRegistry()

    # Generate 150 diverse skills
    for i in range(150):
        skill = Skill(
            name=f"skill_module_{i:03d}",
            description=f"Automated handler for cloud component {i:03d}",
            instructions=f"# Guide for Component {i:03d}\nStep 1: Check health.\nStep 2: Apply patch {i:03d}.",
        )
        registry.register(skill)

    # Add a targeted specialized skill
    target_skill = Skill(
        name="k8s-pod-recovery",
        description="Troubleshoot and recover CrashLoopBackOff pods in Kubernetes clusters.",
        instructions="# Kubernetes Pod Recovery Protocol\n1. Run kubectl logs.\n2. Inspect exit code.\n3. Roll back deployment if exit code is 137 (OOMKilled).",
    )
    registry.register(target_skill)

    assert len(registry.list_skills()) == 151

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
                        name="read_skill", arguments={"skill_name": "k8s-pod-recovery"}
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

    agent = Agent(
        name="cloud_sre",
        model=mock_model,
        skills=registry,
    )

    assert "search_skills" in agent.primitives
    assert "read_skill" in agent.primitives

    result = await agent.run("Pod prod-api is in CrashLoopBackOff. Help me recover it.")
    assert "Recovery plan executed" in result.content
    assert result.tool_calls_count == 2
