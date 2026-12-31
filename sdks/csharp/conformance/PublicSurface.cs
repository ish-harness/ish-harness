// The `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes.
using System.Text.Json;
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
            "handler_errors" => HandlerErrors(),
            "lone_surrogate" => LoneSurrogate(),
            "failing_storage_close" => FailingStorageClose(),
            "duplicate_function_names" => DuplicateFunctionNames(),
            "storage_without_close" => StorageWithoutClose(),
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

    private const string NotUnicode = "a\ud800b";

    private sealed class Unreadable() : IshException("", "job_not_found", new Dictionary<string, System.Text.Json.JsonElement> { ["job_id"] = System.Text.Json.JsonSerializer.SerializeToElement("job-7") }, null)
    {
        public override string Message => throw new InvalidOperationException("no text");
    }

    private sealed class NoMessage : Exception
    {
        public override string Message => "";
    }

    private static IshException FailedRun(Agent agent)
    {
        try
        {
            agent.Run("x");
        }
        catch (IshException error)
        {
            return error;
        }
        throw new InvalidOperationException("the run did not fail");
    }

    private static JsonNode HandlerErrors()
    {
        static IshException Raising(Exception error) => FailedRun(new Agent { ModelHandler = (_, _) => throw error });
        var mistyped = Raising(new IshException("host refused", "interrupted", new Dictionary<string, System.Text.Json.JsonElement>
        {
            ["stop_reason"] = System.Text.Json.JsonSerializer.SerializeToElement(7),
            ["extra"] = System.Text.Json.JsonSerializer.SerializeToElement("x"),
        }, null));
        var unreadable = Raising(new Unreadable());
        var unnamed = Raising(new NoMessage());
        var kept = new[] { "extra", "stop_reason" }.Where(mistyped.RawDetails.ContainsKey).ToArray<object?>();
        return Js.Obj(
            ("mistyped", Js.Obj(("code", mistyped.Code), ("details", Js.Arr(kept)))),
            ("unreadable", Js.Obj(("code", unreadable.Code), ("job_id", ((JobNotFoundError)unreadable).Details?.JobId), ("named", unreadable.Message.Contains("Unreadable")))),
            ("no_message", Js.Obj(("named", unnamed.Message.Contains("NoMessage")))));
    }

    private static JsonNode LoneSurrogate()
    {
        static JsonNode Seen(IshException error) => Js.Obj(("code", error.Code), ("message", error.Message));
        IshException? request = null;
        try
        {
            new Agent { ModelHandler = (_, _) => new ModelResponse { Content = "ok" } }.Run(NotUnicode);
        }
        catch (IshException error)
        {
            request = error;
        }
        var callTheTool = new Agent
        {
            ModelHandler = (turn, _) => turn.Messages[^1].Role == "tool" ? new ModelResponse { Content = "done" } : new ModelResponse
            {
                ToolCalls = [new ToolCall { Id = "call_1", Name = "look", Arguments = new JsonObject { ["a"] = "1" } }],
            },
            Tools = [new Tool("look", "Looks.", "a: string", (_, _) => NotUnicode)],
        };
        return Js.Obj(
            ("request", Seen(request!)),
            ("model_answer", Seen(FailedRun(new Agent { ModelHandler = (_, _) => new ModelResponse { Content = NotUnicode } }))),
            ("tool_result", Seen(FailedRun(callTheTool))),
            ("handler_message", FailedRun(new Agent { ModelHandler = (_, _) => throw new InvalidOperationException(NotUnicode) }).Message.Contains("a\ufffdb")));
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

    private static JsonNode DuplicateFunctionNames()
    {
        var listing = new JsonObject { ["jsonrpc"] = "2.0", ["id"] = 1, ["method"] = "tools/list" };
        var run = new Tool("run", "Run.", "prompt: string", (JsonObject args, Cancellation c) => (object)"done");
        var worker = new Subagent("worker", "Works.", (args, _) => "done");
        static JsonNode? Refusal(Action call)
        {
            try
            {
                call();
            }
            catch (IshException error)
            {
                return new JsonArray(error.Code, error.Message);
            }
            return null;
        }
        // Neither is closed, as in every runner: the request comparison counts each close.
        var server = new McpServer();
        var mcp = Refusal(() => server.Handle(listing.DeepClone(), [run, run]));
        var listed = JsonSerializer.SerializeToNode(server.Handle(listing.DeepClone(), [run]))!;
        var router = new A2aRouter();
        var message = Host.Typed<A2aMessageInput>(Js.Obj(("sender", "client"), ("recipient", "run"), ("payload", Js.Obj())));
        return Js.Obj(
            ("reserved_subagent", Refusal(() => new Fleet([new Subagent("__ish_cancel", "Works.", (args, _) => "done")]).Dispose())),
            ("a2a_router", Refusal(() => router.Send(message, [run, run]))),
            ("http_server", Refusal(() => new HttpServer([run, run], port: 0).Dispose())),
            ("fleet", Refusal(() => new Fleet([worker, worker]).Dispose())),
            ("mcp_server", mcp),
            ("registered_after", listed["result"]!["tools"]!.AsArray().Count));
    }

    private static JsonNode StorageWithoutClose()
    {
        var store = new Persistence(storage: _ => new JsonObject());
        store.Close();
        string? afterClose = null;
        try
        {
            store.Flush();
        }
        catch (IshException error)
        {
            afterClose = error.Code;
        }
        store.Close();
        return Js.Obj(("after_close", afterClose), ("closed_again", true));
    }

    private static JsonNode FailingStorageClose()
    {
        var closes = 0;
        var store = new Persistence(storage: _ => new JsonObject(), storageClose: () =>
        {
            closes++;
            throw new IOException("disk close failed");
        });
        string? code = null, message = null, afterClose = null;
        try
        {
            store.Close();
        }
        catch (IshException error)
        {
            (code, message) = (error.Code, error.Message);
        }
        try
        {
            store.Flush();
        }
        catch (IshException error)
        {
            afterClose = error.Code;
        }
        store.Close();
        return Js.Obj(("code", code), ("message", message), ("after_close", afterClose), ("closed_again", true), ("close_calls", closes));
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
