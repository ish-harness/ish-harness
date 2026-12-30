//! Every public symbol of the proposed ish API in one program (Rust).
use ish_harness::errors::Error;
use ish_harness::types::{A2aMessageInput, AgentRunRequest, AguiEventType, DecisionQuestion, EvalCase, PlanStepUpdate, GraphRunStatus, SandboxCommand, SandboxCommandResult, SandboxDownload, SandboxUpload,
                         SecuritySanitizeRequest, WorkflowGraphAddNodeRequest,
                         SideEffectCapabilityTier};
use ish_harness::{
    A2aRouter, A2aRouterOptions, Agent, AgentRunResponse, AgentStream, AgentsMd, AgentsMdOptions, AguiEvent, AguiStream,
    ApprovalSession, ApprovalSessionOptions, AsyncSubagent, AsyncTool, BlobTable, BlobTableOptions, Cancellation, CodeEvaluator,
    Context, ContextOptions, ControlPlaneServer, ControlPlaneServerOptions, CycleDetector, CycleDetectorOptions, DataPolicy,
    DataPolicyOptions, Decisions, DocumentIndex, DocumentIndexOptions, EvalRun, Evaluation, EventBus, EventBusOptions, Fleet,
    FleetOptions, Graph, GraphOptions, Guardrail, GuardrailOptions, HttpServer, HttpServerOptionsInit, Mailbox, MailboxOptions,
    McpClient, McpClientOptions, McpServer, McpServerOptions, Memory, MemoryOptions, Metrics, Model, ModelConfig, ObjectTable,
    ObjectTableOptions, OtelExporter, OtelExporterOptions, Permissions, PermissionsOptions, Persistence, PersistenceOptions,
    Plan, ProviderKind, RemoteAgent, Sandbox, SandboxBackend, SandboxBackendOptions, SandboxOptions, Scratchpad, ScratchpadOptions, SecretMasker, SecretMaskerOptions,
    Security, SideEffect, Skills, StreamEvent, Subagent, Tool, Trace, Web, Workflow, WorkflowOptions,
};
use serde_json::{json, Map, Value};

type Args = Map<String, Value>;

// ---- 0. Output: every value is printed through one canonical rendering -----------------------
// Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
fn render<T: serde::Serialize>(value: T) {
    fn quote(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }
    fn text(v: &Value) -> String {
        match v {
            Value::Null => "null".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
                (Some(i), _, _) => i.to_string(),
                (_, Some(u), _) => u.to_string(),
                (_, _, Some(f)) if f.fract() == 0.0 && f.abs() < 1e15 => (f as i64).to_string(),
                (_, _, Some(f)) => f.to_string(),
                _ => "null".to_string(),
            },
            Value::String(s) => quote(s),
            Value::Array(items) => format!("[{}]", items.iter().map(text).collect::<Vec<_>>().join(",")),
            Value::Object(members) => {
                let mut keys: Vec<&String> = members.iter().filter(|(_, m)| !m.is_null()).map(|(k, _)| k).collect();
                keys.sort();
                format!("{{{}}}", keys.iter().map(|k| format!("{}:{}", quote(k), text(&members[k.as_str()]))).collect::<Vec<_>>().join(","))
            }
        }
    }
    // A top-level `Vec<u8>` / `&[u8]` is binary: rendered as base64 text, the wire form (binary members of SDK types already serialize so).
    let name = std::any::type_name::<T>();
    let tree = serde_json::to_value(value).expect("a serializable value");
    let tree = match (&tree, matches!(name, "alloc::vec::Vec<u8>" | "&alloc::vec::Vec<u8>" | "&[u8]")) {
        (Value::Array(items), true) => {
            const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let bytes: Vec<u8> = items.iter().map(|b| b.as_u64().unwrap_or(0) as u8).collect();
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
                for i in 0..4 {
                    if i <= chunk.len() { out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char) } else { out.push('=') }
                }
            }
            Value::String(out)
        }
        _ => tree,
    };
    match tree {
        Value::String(s) => println!("{s}"),
        other => println!("{}", text(&other)),
    }
}

// ---- 1. Tools and subagents: plain functions --------------------------------------------
fn get_weather(args: Args, _: Cancellation) -> Result<String, Error> { Ok(format!("Sunny in {}", args["city"])) }
async fn fetch_page(args: Args, _: Cancellation) -> Result<String, Error> {
    Web::fetch_page_async(args["url"].as_str().unwrap_or_default()).await
}
fn research(args: Args, _: Cancellation) -> Result<String, Error> { Ok(format!("Notes on {}", args["prompt"].as_str().unwrap_or_default())) }
async fn edit(_: Args, _: Cancellation) -> Result<&'static str, Error> { Ok("Looks good.") }
fn plan_step(args: Args, _: Cancellation) -> Result<Value, Error> { Ok(json!({"city": args["city"], "days": 3})) }

#[tokio::main]
async fn main() -> Result<(), Error> {
    let weather = Tool::new("get_weather", "Current weather for a city.", "city: string", get_weather);
    let page = AsyncTool::new("fetch_page", "Fetch a web page.", "url: string", fetch_page).read_only(true);

    // ---- 2. The agent: one value; objects and strings are members -----------------------
    let (context, memory, plan, events) = (Context::new(ContextOptions::new())?, Memory::new(MemoryOptions::new())?, Plan::new()?, EventBus::new(EventBusOptions::new())?);
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir("./work"))?;
    let persistence = Persistence::new(PersistenceOptions::new().path("ish.db"))?;

    let agent = Agent::new()
        .name("assistant")
        .model("openai:gpt-4o")
        .instructions("You are a helpful assistant.")
        .tools([&weather, &page])
        .subagents([Subagent::new("researcher", "Researches a topic.", research), AsyncSubagent::new("editor", "Edits a draft.", edit)])
        .context(&context).memory(&memory).sandbox(&sandbox).plan(&plan).event_bus(&events).persistence(&persistence)
        .skill_paths(["./skills"]).mcp_servers(["npx -y mcp-server-time"]).web(true).max_turns(12);

    let result: AgentRunResponse = agent.run("What's the weather in Oslo?")?;
    render(result.content);
    render(agent.run_with("And tomorrow?", AgentRunRequest::new().history(&result.history))?.content);

    let cancellation = Cancellation::new();
    let stream: AgentStream = agent.stream_with("Plan a trip to Oslo.", AgentRunRequest::new().cancellation(&cancellation))?;
    while let Some(event) = stream.next()? {
        let event: StreamEvent = event;
        render(event.event_type);
    }
    render(stream.result()?.content);

    render(agent.run_async("Fetch https://example.com and summarise it.").await?.content);

    let _precise = Agent::new().model_config(ModelConfig::new().provider(ProviderKind::OPENAI_RESPONSES).name("gpt-5").timeout(180.0));
    render(Model::new("openai:gpt-4o").generate("Say hello.")?);
    render(RemoteAgent::new().url("https://agents.example.com/a2a").run("Summarise today's tickets.")?);

    // ---- 3. State the agent reads and writes --------------------------------------------
    context.set("plan", json!({"steps": 3}))?;
    render(context.get("plan")?);
    memory.store("policy", "All changes need a review.")?;
    render(memory.prompt_text()?);
    sandbox.write_file("notes.txt", "hello")?;
    render(sandbox.read_file("notes.txt")?);
    render(sandbox.execute("ls")?);
    let apart = SandboxBackend::new(
        SandboxBackendOptions::new()
            .execute(|_command: SandboxCommand| Ok(SandboxCommandResult::new().output("").exit_code(0))) // the application runs the command where it wants
            .upload_files(|_upload: SandboxUpload| Ok(vec![]))
            .download_files(|_download: SandboxDownload| Ok(vec![]))
            .working_dir("/work"),
    )?;
    render(Sandbox::new(SandboxOptions::new().backend(&apart))?.working_dir()?);
    plan.update_steps([PlanStepUpdate::new().title("Research").status("done")])?;
    render(plan.markdown()?);
    events.subscribe("orders.*")?;
    events.publish("orders.created", json!({"id": 1}))?;
    let skills = Skills::new()?;
    skills.add_search_path("./skills")?;
    render(skills.activate("data-analyst")?.content);

    // ---- 4. Documents and notes ---------------------------------------------------------
    render(DocumentIndex::new("./docs/guide.md", DocumentIndexOptions::new())?.search("install")?);
    let pad = Scratchpad::new(ScratchpadOptions::new())?;
    pad.set("draft", "v1")?;
    render(pad.get("draft")?);
    render(AgentsMd::new(AgentsMdOptions::new().path("AGENTS.md"))?.load()?);

    // ---- 5. Data, security and policy ----------------------------------------------------
    let objects = ObjectTable::new(ObjectTableOptions::new())?;
    render(objects.get(&objects.store("large tool output")?)?);
    let blobs = BlobTable::new(BlobTableOptions::new())?;
    render(blobs.get(&blobs.store("report body")?.reference)?);
    let masker = SecretMasker::new(SecretMaskerOptions::new())?;
    masker.register("sk-live-123")?;
    render(masker.mask("key is sk-live-123")?);
    render(Security::sanitize_with("mail me at ann@example.com", SecuritySanitizeRequest::new().mask_pii(true))?);
    render(DataPolicy::new(DataPolicyOptions::new())?.check("fetch_page", "send_email")?);
    render(Permissions::new(PermissionsOptions::new())?.check("/etc/hosts")?);
    render(Guardrail::new(GuardrailOptions::new().denied_commands(["rm -rf"]))?.check("rm -rf /")?);
    render(CycleDetector::new(CycleDetectorOptions::new())?.record("get_weather")?);
    render(CodeEvaluator::eval("2 + 2")?);

    // ---- 6. Workflows, jobs and durable state --------------------------------------------
    let graph = Graph::new(GraphOptions::new().entry("plan"))?;
    graph.add_node("plan", plan_step)?;
    graph.add_node_with("book", plan_step, WorkflowGraphAddNodeRequest::new().requires_approval(true))?;
    graph.add_edge("plan", "book")?;
    graph.add_edge("book", "END")?;
    let workflow = Workflow::new("trip-1", WorkflowOptions::new())?;
    let paused = workflow.run_graph(&graph, json!({"city": "Oslo"}))?;
    render(&paused.status);
    assert!(paused.status == GraphRunStatus::PENDING_APPROVAL, "the run did not pause for approval");
    workflow.approve(paused.snapshot_id.as_deref().expect("a paused run has a snapshot_id"))?;
    persistence.save_snapshot("snapshot-1", json!({"snapshot_id": "snapshot-1", "status": "pending_approval",
        "pending_actions": [{"id": "call-1", "name": "delete_files", "arguments": {"path": "/tmp/demo"}}]}))?;
    render(ApprovalSession::new(&persistence, "snapshot-1", true, ApprovalSessionOptions::new())?.inspect()?.blocked);
    SideEffect::new(&persistence).execute("intent-1", "step-1", "send_email",
        SideEffectCapabilityTier::STABLE_IDEMPOTENCY, |_: Args, _: Cancellation| Ok(json!({"sent": true})))?;
    let fleet = Fleet::new([Subagent::new("researcher", "Researches a topic.", research)], FleetOptions::new())?;
    render(fleet.launch("researcher", "Rust FFI")?);
    fleet.drain()?;
    render(fleet.list()?);

    // ---- 7. Messaging and protocols ------------------------------------------------------
    let mailbox = Mailbox::new(MailboxOptions::new())?;
    mailbox.send("jobs", json!({"id": 1}))?;
    render(mailbox.pop()?);
    let durable = Mailbox::new(MailboxOptions::new().path("./mailbox.db"))?;
    durable.send("jobs", json!({"id": 2}))?;
    render(durable.pop()?);
    let router = A2aRouter::new(A2aRouterOptions::new())?;
    router.register_endpoint("planner")?;
    let planner = Tool::new("planner", "Plans a trip.", "", |_: Args, _: Cancellation| Ok("planned"));
    render(router.send(A2aMessageInput::new().sender("me").recipient("planner").action("plan").payload(json!({})), [&planner])?);
    render(McpServer::new(McpServerOptions::new().server_name("weather"))?.serve_stdio([&weather])?);
    render(McpClient::new(McpClientOptions::new().command("npx -y mcp-server-time"))?.tools()?);
    render(AguiEvent::new().event_type(AguiEventType::TOKEN).data(json!({"text": "Hi"})).sse()?);
    render(AguiStream::new()?.emit(AguiEventType::TOKEN)?);
    render(Trace::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")?);

    // ---- 8. Servers, evaluation and observability ----------------------------------------
    let served = agent.clone();
    let serve = Tool::new("run", "Run the agent on a prompt.", "prompt: string", move |args: Args, _: Cancellation| {
        Ok(served.run(args["prompt"].as_str().unwrap_or_default())?.content)
    });
    render(HttpServer::new([&serve], HttpServerOptionsInit::new())?.start()?);
    render(ControlPlaneServer::new(ControlPlaneServerOptions::new().port(8787))?.status()?);
    render(Evaluation::evaluate_case(json!({"input": "2+2", "expected_output_contains": "4"}), json!({"content": "4"}))?);
    let run: EvalRun = Evaluation::prepare_run([EvalCase::new().input("2+2").expected_output_contains("4")])?;
    run.record_case(json!({"content": "4"}))?;
    render(run.finish()?);
    let question = DecisionQuestion::new().r#type("choice").name("intent").instructions("Pick the intent.").choices(["refund", "question"]);
    render(Decisions::decide("I want a refund.", [question])?);
    render(Metrics::new()?.snapshot()?);
    render(OtelExporter::new(OtelExporterOptions::new().service_name("demo").export_to_memory(true))?.exported_spans()?);

    // ---- 9. Errors -------------------------------------------------------------------------
    let delete_files = Tool::new("delete_files", "Delete files.", "path: string", |_: Args, _: Cancellation| Ok("deleted"))
        .requires_approval(true);
    let outcome = Agent::new().model("openai:gpt-4o").tools([&delete_files]).run("Delete the files in /tmp/demo.");
    if let Err(Error::ApprovalRequired(error)) = outcome {
        if let Some(details) = &error.details {
            render(format!("needs approval: {}", details.reason));
        }
    }
    cancellation.cancel();
    Ok(())
}
