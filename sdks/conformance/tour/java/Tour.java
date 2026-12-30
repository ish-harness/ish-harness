// Every public symbol of the proposed ish API in one program (Java).
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.*;
import io.github.ishharness.errors.ApprovalRequiredError;
import io.github.ishharness.types.*;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;

public final class Tour {
    // ---- 0. Output: every value is printed through one canonical rendering ---------------
    // Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
    static final ObjectMapper MAPPER = new ObjectMapper();
    static final PrintStream OUT = new PrintStream(new FileOutputStream(FileDescriptor.out), true, StandardCharsets.UTF_8);

    static String quote(String s) {
        var b = new StringBuilder("\"");
        for (char c : s.toCharArray()) {
            switch (c) {
                case '"' -> b.append("\\\"");
                case '\\' -> b.append("\\\\");
                case '\b' -> b.append("\\b");
                case '\f' -> b.append("\\f");
                case '\n' -> b.append("\\n");
                case '\r' -> b.append("\\r");
                case '\t' -> b.append("\\t");
                default -> { if (c < 0x20) b.append(String.format("\\u%04x", (int) c)); else b.append(c); }
            }
        }
        return b.append('"').toString();
    }

    static String canonical(JsonNode n) {
        if (n == null || n.isNull() || n.isMissingNode()) return "null";
        if (n.isTextual() || n.isBinary()) return quote(n.asText());  // binary: base64 text, the wire form
        if (n.isBoolean()) return n.asBoolean() ? "true" : "false";
        if (n.isIntegralNumber()) return n.bigIntegerValue().toString();
        if (n.isNumber()) {
            double d = n.asDouble();
            return d == Math.rint(d) && Math.abs(d) < 1e15 ? Long.toString((long) d)
                                                            : java.math.BigDecimal.valueOf(d).stripTrailingZeros().toPlainString();
        }
        if (n.isArray()) {
            var parts = new java.util.ArrayList<String>();
            for (JsonNode item : n) parts.add(canonical(item));
            return "[" + String.join(",", parts) + "]";
        }
        var members = new java.util.TreeMap<String, JsonNode>();
        n.fields().forEachRemaining(e -> { if (!e.getValue().isNull()) members.put(e.getKey(), e.getValue()); });
        var parts = new java.util.ArrayList<String>();
        members.forEach((k, v) -> parts.add(quote(k) + ":" + canonical(v)));
        return "{" + String.join(",", parts) + "}";
    }

    static void render(Object value) {
        JsonNode node = MAPPER.valueToTree(value);
        OUT.print((node != null && (node.isTextual() || node.isBinary()) ? node.asText() : canonical(node)) + "\n");
    }

    // ---- 1. Tools and subagents: plain functions ----------------------------------------
    static Object getWeather(ObjectNode args, Cancellation c) { return "Sunny in " + args.get("city").asText(); }
    static CompletableFuture<Object> fetchPage(ObjectNode args, Cancellation c) {
        return Web.fetchPageAsync(args.get("url").asText()).thenApply(page -> page);
    }
    static Object research(ObjectNode args, Cancellation c) { return "Notes on " + args.get("prompt").asText(); }
    static CompletableFuture<Object> edit(ObjectNode args, Cancellation c) { return CompletableFuture.completedFuture("Looks good."); }
    static Object planStep(ObjectNode args, Cancellation c) { return Map.of("city", args.get("city").asText(), "days", 3); }

    public static void main(String[] argv) throws Exception {
        var weather = new Tool("get_weather", "Current weather for a city.", "city: string", Tour::getWeather);
        var page = new AsyncTool("fetch_page", "Fetch a web page.", "url: string", Tour::fetchPage).withReadOnly(true);

        // ---- 2. The agent: one value; objects and strings are members -------------------
        var context = new Context(new ContextOptions()); var memory = new Memory(new MemoryOptions()); var plan = new Plan(); var events = new EventBus(new EventBusOptions());
        var sandbox = new Sandbox(new SandboxOptions().withRootDir("./work"));
        var persistence = new Persistence(new PersistenceOptions().withPath("ish.db"));

        var agent = new Agent()
            .withName("assistant")
            .withModel("openai:gpt-4o")
            .withInstructions("You are a helpful assistant.")
            .withTools(List.of(weather, page))
            .withSubagents(List.of(new Subagent("researcher", "Researches a topic.", Tour::research),
                                   new AsyncSubagent("editor", "Edits a draft.", Tour::edit)))
            .withContext(context).withMemory(memory).withSandbox(sandbox).withPlan(plan).withEventBus(events)
            .withPersistence(persistence)
            .withSkillPaths(List.of("./skills")).withMcpServers(List.of("npx -y mcp-server-time"))
            .withWeb(true).withMaxTurns(12);

        AgentRunResponse result = agent.run("What's the weather in Oslo?");
        render(result.getContent());
        render(agent.run("And tomorrow?", new AgentRunRequest().withHistory(result.getHistory())).getContent());

        var cancellation = new Cancellation();
        AgentStream stream = agent.stream("Plan a trip to Oslo.", new AgentRunRequest().withCancellation(cancellation));
        for (StreamEvent e : stream) render(e.getEventType());
        render(stream.result().getContent());

        render(agent.runAsync("Fetch https://example.com and summarise it.").get().getContent());

        var precise = new Agent().withModelConfig(new ModelConfig().withProvider(ProviderKind.OPENAI_RESPONSES)
            .withName("gpt-5").withTimeout(180.0));
        render(new Model("openai:gpt-4o").generate("Say hello."));
        render(new RemoteAgent().withUrl("https://agents.example.com/a2a").run("Summarise today's tickets."));

        // ---- 3. State the agent reads and writes ----------------------------------------
        context.set("plan", Map.of("steps", 3));
        render(context.get("plan"));
        memory.store("policy", "All changes need a review.");
        render(memory.promptText());
        sandbox.writeFile("notes.txt", "hello");
        render(sandbox.readFile("notes.txt"));
        render(sandbox.execute("ls"));
        var box = new SandboxBackend(new SandboxBackendOptions()
            .withExecute(command -> new SandboxCommandResult().withOutput("").withExitCode(0)) // the application runs the command where it wants
            .withUploadFiles(upload -> List.of())
            .withDownloadFiles(download -> List.of())
            .withWorkingDir("/work"));
        render(new Sandbox(new SandboxOptions().withBackend(box)).workingDir());
        plan.updateSteps(List.of(new PlanStepUpdate().withTitle("Research").withStatus("done")));
        render(plan.markdown());
        events.subscribe("orders.*");
        events.publish("orders.created", Map.of("id", 1));
        var skills = new Skills();
        skills.addSearchPath("./skills");
        render(skills.activate("data-analyst").getContent());

        // ---- 4. Documents and notes -----------------------------------------------------
        render(new DocumentIndex("./docs/guide.md", new DocumentIndexOptions()).search("install"));
        var pad = new Scratchpad(new ScratchpadOptions());
        pad.set("draft", "v1");
        render(pad.get("draft"));
        render(new AgentsMd(new AgentsMdOptions().withPath("AGENTS.md")).load());

        // ---- 5. Data, security and policy -----------------------------------------------
        var objects = new ObjectTable(new ObjectTableOptions());
        render(objects.get(objects.store("large tool output")));
        var blobs = new BlobTable(new BlobTableOptions());
        render(blobs.get(blobs.store("report body").getReference()));
        var masker = new SecretMasker(new SecretMaskerOptions());
        masker.register("sk-live-123");
        render(masker.mask("key is sk-live-123"));
        render(Security.sanitize("mail me at ann@example.com", new SecuritySanitizeRequest().withMaskPii(true)));
        render(new DataPolicy(new DataPolicyOptions()).check("fetch_page", "send_email"));
        render(new Permissions(new PermissionsOptions()).check("/etc/hosts"));
        render(new Guardrail(new GuardrailOptions().withDeniedCommands(List.of("rm -rf"))).check("rm -rf /"));
        render(new CycleDetector(new CycleDetectorOptions()).record("get_weather"));
        render(CodeEvaluator.eval("2 + 2"));

        // ---- 6. Workflows, jobs and durable state ---------------------------------------
        var graph = new Graph(new GraphOptions().withEntry("plan"));
        graph.addNode("plan", Tour::planStep);
        graph.addNode("book", Tour::planStep, new WorkflowGraphAddNodeRequest().withRequiresApproval(true));
        graph.addEdge("plan", "book");
        graph.addEdge("book", "END");
        var workflow = new Workflow("trip-1", new WorkflowOptions());
        var paused = workflow.runGraph(graph, Map.of("city", "Oslo"));
        render(paused.getStatus());
        if (!GraphRunStatus.PENDING_APPROVAL.equals(paused.getStatus())) throw new IllegalStateException("the run did not pause for approval");
        workflow.approve(java.util.Objects.requireNonNull(paused.getSnapshotId()));
        persistence.saveSnapshot("snapshot-1", Map.of("snapshot_id", "snapshot-1", "status", "pending_approval",
            "pending_actions", List.of(Map.of("id", "call-1", "name", "delete_files", "arguments", Map.of("path", "/tmp/demo")))));
        render(new ApprovalSession(persistence, "snapshot-1", true, new ApprovalSessionOptions()).inspect().getBlocked());
        new SideEffect(persistence).execute("intent-1", "step-1", "send_email", SideEffectCapabilityTier.STABLE_IDEMPOTENCY,
            (args, c) -> Map.of("sent", true));
        var fleet = new Fleet(List.of(new Subagent("researcher", "Researches a topic.", Tour::research)), new FleetOptions());
        render(fleet.launch("researcher", "Rust FFI"));
        fleet.drain();
        render(fleet.list());

        // ---- 7. Messaging and protocols -------------------------------------------------
        var mailbox = new Mailbox(new MailboxOptions());
        mailbox.send("jobs", Map.of("id", 1));
        render(mailbox.pop());
        var durable = new Mailbox(new MailboxOptions().withPath("./mailbox.db"));
        durable.send("jobs", Map.of("id", 2));
        render(durable.pop());
        var router = new A2aRouter(new A2aRouterOptions());
        router.registerEndpoint("planner");
        var planner = new Tool("planner", "Plans a trip.", "", (ObjectNode args, Cancellation c) -> "planned");
        render(router.send(new A2aMessageInput().withSender("me").withRecipient("planner").withAction("plan")
            .withPayload(Map.of()), List.of(planner)));
        render(new McpServer(new McpServerOptions().withServerName("weather")).serveStdio(List.of(weather)));
        render(new McpClient(new McpClientOptions().withCommand("npx -y mcp-server-time")).tools());
        render(new AguiEvent().withEventType(AguiEventType.TOKEN).withData(Map.of("text", "Hi")).sse());
        render(new AguiStream().emit(AguiEventType.TOKEN));
        render(Trace.parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"));

        // ---- 8. Servers, evaluation and observability -----------------------------------
        var serve = new Tool("run", "Run the agent on a prompt.", "prompt: string", (ObjectNode args, Cancellation c) -> agent.run(args.get("prompt").asText()).getContent());
        render(new HttpServer(List.of(serve), new HttpServerOptionsInit()).start());
        render(new ControlPlaneServer(new ControlPlaneServerOptions().withPort(8787)).status());
        render(Evaluation.evaluateCase(Map.of("input", "2+2", "expected_output_contains", "4"), Map.of("content", "4")));
        EvalRun run = Evaluation.prepareRun(List.of(new EvalCase().withInput("2+2").withExpectedOutputContains("4")));
        run.recordCase(Map.of("content", "4"));
        render(run.finish());
        render(Decisions.decide("I want a refund.", List.of(new DecisionQuestion().withType("choice").withName("intent")
            .withInstructions("Pick the intent.").withChoices(List.of("refund", "question")))));
        render(new Metrics().snapshot());
        render(new OtelExporter(new OtelExporterOptions().withServiceName("demo").withExportToMemory(true)).exportedSpans());

        // ---- 9. Errors ------------------------------------------------------------------
        var deleteFiles = new Tool("delete_files", "Delete files.", "path: string", (args, c) -> "deleted").withRequiresApproval(true);
        try {
            new Agent().withModel("openai:gpt-4o").withTools(List.of(deleteFiles)).run("Delete the files in /tmp/demo.");
        } catch (ApprovalRequiredError error) {
            if (error.getDetails() != null) {
                render("needs approval: " + error.getDetails().getReason());
            }
        } finally {
            cancellation.cancel();
        }
    }
}
