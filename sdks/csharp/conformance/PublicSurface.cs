// The `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes.
using System.Text.Json.Nodes;
using Ish.Harness;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal static class PublicSurface
{
    public static JsonNode Run(JsonNode? testCase)
    {
        var probe = Js.Str(Js.At(testCase, "probe"));
        return probe switch
        {
            "refused_with_a_wait" => RefusedWithAWait(),
            "fleet_store_warnings" => FleetStoreWarnings(),
            "run_claim" => RunClaim(),
            "pulls" => Pulls().GetAwaiter().GetResult(),
            "cancelled_calls" => CancelledCalls(),
            "model_settings" => ModelSettings(),
            "debug_text_pairs" => DebugTextPairs(),
            "configuration_calls_nothing" => ConfigurationCallsNothing(),
            _ => throw new InvalidOperationException($"no probe {probe}"),
        };
    }

    private static JsonNode RefusedWithAWait()
    {
        var model = new JsonObject
        {
            ["provider"] = "openai_chat",
            ["name"] = "gpt-4.1",
            ["base_url"] = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_MOCK_URL") + "/refusing",
            ["api_key"] = "conformance-test-key",
            ["retry_attempts"] = 1,
        };
        try
        {
            new Agent { ModelConfig = model }.Run("x");
        }
        catch (ModelFailureError error)
        {
            return Js.Obj(("code", error.Code), ("retry_after_seconds", error.Details?.RetryAfterSeconds));
        }
        return Js.Obj(("code", null));
    }

    private static JsonNode DebugTextPairs()
    {
        var text = new AgentRequestLayerResponse { Request = new object[] { new Dictionary<string, object> { ["name"] = "conformance-name", ["value"] = "conformance-value" } } }.ToString()!;
        return Js.Obj(("placeholder", text.Contains("<redacted>")), ("name", text.Contains("conformance-name")), ("value", text.Contains("conformance-value")));
    }

    private static JsonNode ModelSettings()
    {
        static string? CodeOf(Action call)
        {
            try
            {
                call();
            }
            catch (IshException error)
            {
                return error.Code;
            }
            return null;
        }
        static ChatMessage[] SystemMessage(string text) => [new ChatMessage { Role = "system", Content = [new TextPart { Type = "text", Text = text }] }];
        const string name = "openai_chat:gpt-4.1";
        var tool = new { name = "lookup", description = "Look up a word", parameters = new { type = "object" } };
        var model = new Model(name, messages: SystemMessage("from the constructor"), tools: [tool]);
        model.Generate("first");
        model.Generate("second", messages: SystemMessage("from the call"));
        // the provider answers after 20 seconds: only the constructor's timeout ends the call sooner
        var started = System.Diagnostics.Stopwatch.StartNew();
        var failed = CodeOf(() => new Model(name, timeout: 0.5).Generate("ish-hang-until-cancelled"));
        var timeout = started.Elapsed < TimeSpan.FromSeconds(15) ? failed : "late";
        var refused = CodeOf(() => new Model(name, modelConfig: new { provider = "openai_chat", name = "gpt-4.1" }).Generate("third"));
        return Js.Obj(("timeout", timeout), ("model_config", refused));
    }

    private static JsonNode CancelledCalls()
    {
        static string? CodeOf(Action call)
        {
            try
            {
                call();
            }
            catch (IshException error)
            {
                return error.Code;
            }
            return null;
        }
        var stopModel = new Cancellation();
        using var timer = new Timer(_ => stopModel.Cancel(), null, 500, Timeout.Infinite);
        var model = CodeOf(() => new Model("openai_chat:gpt-4.1").Generate("ish-hang-until-cancelled", cancellation: stopModel));

        var stopRun = new Cancellation();
        using var graph = new Graph(entry: "stop");
        graph.AddNode("stop", (args, cancel) => { stopRun.Cancel(); return new { }; });
        graph.AddNode("after", (args, cancel) => new { });
        graph.AddEdge("stop", "after");
        graph.AddEdge("after", "END");
        using var workflow = new Workflow("cancelled-calls");
        var run = CodeOf(() => workflow.RunGraph(graph, new { }, cancellation: stopRun));
        return Js.Obj(("model", model), ("workflow", run));
    }

    private static JsonNode FleetStoreWarnings()
    {
        static JsonNode Codes(string name)
        {
            using var fleet = new Fleet([], dbPath: Path.Combine(Environment.GetEnvironmentVariable("ISH_CONFORMANCE_STORAGE_DIR") ?? "", name));
            return new JsonArray((fleet.Warnings() ?? []).Select(warning => (JsonNode?)JsonValue.Create(warning.Code)).ToArray());
        }
        return Js.Obj(("private", Codes("private.db")), ("linked", Codes("fleet.db")));
    }

    private static JsonNode RunClaim()
    {
        using var persistence = new Persistence();
        EvalRun Prepare() => Evaluation.PrepareRun([new EvalCase { Id = "a", Input = "x" }], persistence: persistence, runId: "run-1");
        using var abandoned = Prepare();
        var claimed = false;
        try
        {
            Prepare().Dispose();
        }
        catch (IshException)
        {
            claimed = true;
        }
        var released = Evaluation.ReleaseRunClaim("run-1", persistence: persistence);
        var again = Evaluation.ReleaseRunClaim("run-1", persistence: persistence);
        Prepare().Dispose();
        return Js.Obj(("claimed", claimed), ("released", released.Released), ("run_id", released.RunId), ("released_again", again.Released), ("prepared_again", true));
    }

    private static JsonNode ConfigurationCallsNothing()
    {
        var called = new List<string>();
        var agent = new Agent
        {
            ModelHandler = (request, _) =>
            {
                called.Add("model");
                return request.Messages[^1].Role == "tool" ? new ModelResponse { Content = "done" } : new ModelResponse
                {
                    ToolCalls = [new ToolCall { Id = "call_1", Name = "lookup_order", Arguments = new JsonObject { ["order"] = "A1" } }],
                };
            },
            Tools = [new Tool("lookup_order", "Look up an order by its number.", "order: string", (arguments, _) =>
            {
                called.Add($"lookup_order {Js.Str(arguments["order"])}");
                return "shipped";
            })],
        };
        var configuration = agent.Configuration();
        var beforeTheRun = Js.Arr(called.ToArray<object?>());
        agent.Run("Find order A1.");
        return Js.Obj(("tools", Host.ToJson(configuration.Tools)), ("models", Host.ToJson(configuration.Models)), ("called", beforeTheRun),
            ("called_by_a_run", Js.Arr(called.ToArray<object?>())));
    }

    private static async Task<JsonNode> Pulls()
    {
        using var gate = new ManualResetEventSlim();
        var agent = new Agent
        {
            ModelHandler = (_, chunks) =>
            {
                chunks.Send("a");
                gate.Wait(TimeSpan.FromSeconds(30));
                foreach (var text in new[] { "b", "c", "d" }) chunks.Send(text);
                return new ModelResponse { Content = "abcd" };
            },
        };
        using var stream = await agent.StreamAsync("x");
        while ((await stream.NextAsync())!.EventType != "token")
        {
        }
        var stop = new Cancellation();
        var waiting = stream.NextAsync(cancellation: stop);
        stop.Cancel();
        string? cancelled = null;
        try
        {
            await waiting;
        }
        catch (IshException error)
        {
            cancelled = error.Code;
        }
        var atOnce = Task.WhenAll(stream.NextAsync(), stream.NextAsync());
        gate.Set();
        StreamEvent?[] events = [.. await atOnce, await stream.NextAsync()];
        while (await stream.NextAsync() is not null)
        {
        }
        var texts = new JsonArray(events.Select(item => Host.ToJson(item!.Data)).ToArray());
        return Js.Obj(("cancelled", cancelled), ("texts", texts), ("content", stream.Result().Content));
    }
}
