//! The operation tools ish builds itself. Their names say what they do, so a session goes by the
//! name where the descriptor does not say it. An app may declare a tool of any name over any
//! operation: that one is known by its declaration alone, whatever it is called.

/// `(name, operation)` of every tool the `*.tools` and `*.agent_tools` operations hand out.
const OWN: [(&str, &str); 28] = [
    ("activate_skill", "skills.activate"),
    ("bash", "sandbox.bash"),
    ("blackboard", "context.blackboard.action"),
    ("cancel_subagent", "async_fleet.tool_action"),
    ("check_subagent", "async_fleet.tool_action"),
    ("delete", "sandbox.delete"),
    ("edit", "sandbox.edit"),
    ("eval_code", "sandbox.eval_expression"),
    ("fetch_page", "web.fetch_page"),
    ("glob", "sandbox.glob"),
    ("grep", "sandbox.grep"),
    ("grep_context", "context.tool_action"),
    ("launch_subagent", "async_fleet.tool_action"),
    ("list_context", "context.tool_action"),
    ("list_subagents", "async_fleet.tool_action"),
    ("ls", "sandbox.ls"),
    ("persist_memory", "memory.store"),
    ("read", "sandbox.read"),
    ("read_context", "context.tool_action"),
    ("read_context_slice", "context.tool_action"),
    ("read_skill", "skills.get"),
    ("recall_memory", "memory.recall"),
    ("reconcile_subagent", "async_fleet.tool_action"),
    ("search_skills", "skills.search"),
    ("update_plan", "plan.update"),
    ("update_subagent", "async_fleet.tool_action"),
    ("write", "sandbox.write"),
    ("write_context", "context.tool_action"),
];

pub(crate) fn is_own(name: &str, operation: &str) -> bool {
    OWN.contains(&(name, operation))
}
