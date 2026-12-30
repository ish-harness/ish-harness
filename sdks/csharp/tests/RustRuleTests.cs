using System.IO;
using System.Reflection;
using System.Linq;
using System.Text.Json;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>What Rust decides and C# only passes on: a failed close, the answer a handle reads from, a tool call's arguments, a name no handler serves
/// and the debug text of a name that is not Unicode.</summary>
public static class RustRuleTests
{
    private static Persistence Connector(Action? close = null) => new(storage: _ => new object(), storageClose: close);

    private static Persistence Failing() => Connector(() => throw new InvalidOperationException("disk close failed"));

    [Test]
    public static void ACloseThatFailsIsRaisedByCloseAndReplacesNoExceptionOfAUsingBody()
    {
        var error = Check.Throws<IshException>(Failing().Close, "a failed close");
        Check.Equal("disk close failed", error.Message, "the close hook's message");
        Failing().Dispose();
        var thrown = Check.Throws<InvalidDataException>(() =>
        {
            using var store = Failing();
            throw new InvalidDataException("the body failed");
        }, "the body's own exception");
        Check.Equal("the body failed", thrown.Message, "the body's message");
    }

    [Test]
    public static void AConnectorStoreReadsTheAnswerThatOpenedIt()
    {
        using var store = Connector();
        Check.That(store.Warnings() is not null, "the opener answered its warnings");
        Check.That(store.DbPath() is null, "a connector has no database path");
    }

    [Test]
    public static void ToolArgumentsAreReadByRustsRule()
    {
        Check.Equal(0, Codec.ParseArguments(Check.Json("null")).Count, "null arguments");
        Check.Equal(1, Codec.ParseArguments(Check.Json("{\"a\":1}"))["a"]!.GetValue<int>(), "an object");
        var error = Check.Throws<IshException>(() => Codec.ParseArguments(Check.Json("[1,2]")), "a list");
        Check.Equal("invalid_argument", error.Code, "the code");
    }

    [Test]
    public static void ANameNoHandlerServesIsRefusedByRust()
    {
        var session = new Session(null, null);
        try
        {
            var route = typeof(Session).GetMethod("RouteOf", BindingFlags.Instance | BindingFlags.NonPublic)!;
            var refused = Check.Throws<TargetInvocationException>(() => route.Invoke(session, ["missing"]), "a name without a handler");
            Check.That(refused.InnerException is IshException, "the refusal is Rust's error");
        }
        finally { session.Release(); }
    }

    [Test]
    public static void DebugTextHidesAMapWithANameThatIsNotUnicode()
    {
        var text = new ModelConfig { ExtraHeaders = new Dictionary<string, string> { ["a\udc80"] = "value" } }.ToString();
        Check.That(text.Contains("<redacted>", StringComparison.Ordinal) && !text.Contains('\ufffd'), text);
    }

    [Test]
    public static void APrimitiveWithNoExecutorIsForwardedToRust()
    {
        var tool = new Tool("lookup", "Look up", "", operation: "context.get", basePayload: new Dictionary<string, object?> { ["key"] = "k" }, argumentsField: "args");
        var hosts = new AgentHosts();
        hosts.AddPrimitives("tools", null, [new Primitive("tool", tool.Name, tool.Descriptor(), tool.Handler())]);
        var composed = Core.ComposeAgent(Check.Json("{\"user_prompt\":\"go\"}"), [hosts], null);
        var sent = Check.Json(composed.Request).GetProperty("tools").EnumerateArray().Single(item => item.GetProperty("name").GetString() == "lookup");
        Check.Equal("context.get", sent.GetProperty("operation").GetString(), "the operation");
        Check.Equal("args", sent.GetProperty("arguments_field").GetString(), "the arguments field");
        Check.Equal("k", sent.GetProperty("base_payload").GetProperty("key").GetString(), "the arguments the run adds");
        Check.That(!composed.Routes.ContainsKey("lookup"), "no function, no route");
    }

    [Test]
    public static void OnceTheLibraryIsLoadedRustWordsItsOwnFailureToAnswer()
    {
        Codec.ParseArguments(Check.Json("null"));
        var error = Ish.Harness.Errors.HostErrors.Make("native_null", null);
        Check.Equal("native_null", error.Code, "the code");
        Check.Equal("native call returned NULL", error.Message, "the catalogue's message");
    }
}
