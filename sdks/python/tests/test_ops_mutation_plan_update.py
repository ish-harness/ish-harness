"""Plan.update_steps returns Rust's plan.update markdown as is."""

from ish import Plan


def test_plan_update_steps_returns_rust_markdown():
    with Plan() as plan:
        markdown = plan.update_steps(
            [{"id": "s1", "title": "Do thing", "status": "pending"}, {"id": "s2", "title": "Other", "status": "done"}]
        )
        assert markdown == "- [ ] **#s1**: Do thing [PENDING]\n- [ ] **#s2**: Other [PENDING]"
