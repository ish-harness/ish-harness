using System.IO;
using System.Diagnostics;
using System.Reflection;
using System.Text.Json;
using System.Text.Json.Serialization;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>What a loop does when its pull or its event fails, the same in every SDK.</summary>
public static class LoopFailureTests
{
    public const string ChildArgument = "--loop-failure-child";
    private const string Unheard = "ish: warning: an error nobody was waiting for";
    private const BindingFlags Private = BindingFlags.Instance | BindingFlags.NonPublic;

    /// <summary>A type no event decodes to; `Refusing` runs while one is being decoded.</summary>
    [JsonConverter(typeof(Refuse))]
    internal sealed class RefusedEvent;

    private static Action Refusing = () => { };

    private sealed class Refuse : JsonConverter<RefusedEvent>
    {
        public override RefusedEvent Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options)
        {
            Refusing();
            throw new JsonException("no event decodes to this");
        }

        public override void Write(Utf8JsonWriter writer, RefusedEvent value, JsonSerializerOptions options) => writer.WriteNullValue();
    }

    private static Agent Agent() => new(modelHandler: (_, _) => new ModelResponse { Content = "done" });

    private static HandleCell Cell(AgentStream stream) => (HandleCell)typeof(AgentStream).GetField("_stream", Private)!.GetValue(stream)!;

    /// <summary>Releases Rust's side of the stream behind the SDK's back: the close the SDK makes of it is then refused.</summary>
    private static void Release(string id) => Core.Call<JsonElement>("handle.close", new Dictionary<string, object?> { ["handle"] = id });

    /// <summary>The child's part: a loop's pull of an event that cannot be decoded.</summary>
    public static int Child(string part)
    {
        if (part.StartsWith("follow", StringComparison.Ordinal)) return StreamFollowTests.Child(part);
        if (part == "unhidden") return Redacted.Text("tok-never-printed", "NoSuchUnion") == "<redacted>" ? 0 : 1;
        using var stream = Agent().Stream("x");
        var cell = Cell(stream);
        var id = cell.Id();
        if (part == "released")
        {
            Release(id);
            var refused = Check.Throws<IshException>(() => { foreach (var _ in stream) { } }, "the loop");
            Check.Equal("stream_closed", refused.Code, "code");
            Check.That(refused.InnerException is null, $"a cause: {refused.InnerException}");
            Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result").Code, "the result's code");
            // closing it says so once; the close at the end of the scope is then a no-op and warns of nothing
            Check.Equal("stream_closed", Check.Throws<IshException>(stream.Close, "the close").Code, "the close's code");
            stream.Close();
            return 0;
        }
        if (part == "left")
        {
            foreach (var _ in stream) break;
            Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result").Code, "the result's code");
            return 0;
        }
        if (part == "leave-refused")
        {
            // the cell is renumbered, once the loop runs, to one Rust does not hold, and given back afterwards
            var key = typeof(HandleCell).GetField("_key", Private)!;
            var held = key.GetValue(cell);
            var thrown = Check.Throws<InvalidDataException>(() =>
            {
                foreach (var _ in stream)
                {
                    key.SetValue(cell, ulong.MaxValue);
                    throw new InvalidDataException("the body failed");
                }
            }, "the body's own exception");
            key.SetValue(cell, held);
            Check.Equal("the body failed", thrown.Message, "the body's message");
            return 0;
        }
        if (part == "close-fails") Refusing = () => Release(id);
        var pulls = new Pulls("agent.stream.advance", cell);
        var error = Check.Throws<IshException>(() => pulls.Take<RefusedEvent>(pulls.Enter(), null, pulls.Cell), "the pull");
        Check.Equal("decode_failed", error.Code, "code");
        Check.Equal("stream_closed", Check.Throws<IshException>(() => stream.Result(), "the result").Code, "the result's code");
        return 0;
    }

    /// <summary>How many warnings of an unheard error one child process wrote; it must exit with 0.</summary>
    internal static int Warnings(string part, string? fault = null)
    {
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(LoopFailureTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        start.ArgumentList.Add(part);
        if (fault is not null)
        {
            var hooked = Environment.GetEnvironmentVariable("ISH_TEST_HOOK_LIBRARY");
            Check.That(!string.IsNullOrEmpty(hooked), "ISH_TEST_HOOK_LIBRARY is not set");
            start.Environment["ISH_NATIVE_LIBRARY"] = hooked;
            start.Environment["ISH_ABI_FAULT_INJECT"] = fault;
        }
        using var child = Process.Start(start)!;
        var errors = child.StandardError.ReadToEnd();
        child.WaitForExit();
        Check.That(child.ExitCode == 0, $"the child ({part}) exited with {child.ExitCode}: {errors}");
        return errors.Split(Unheard).Length - 1;
    }

    [Test]
    public static void ALoopEventThatCannotBeDecodedIsDecodeFailedAndClosesTheStream() => Check.Equal(0, Warnings("close"), "warnings");

    [Test]
    public static void AFailedCloseAfterAnEventThatCannotBeDecodedIsAWarning() => Check.Equal(1, Warnings("close-fails"), "warnings");

    [Test]
    public static void ALoopOverAReleasedStreamIsRustsStreamClosedAndNothingElse() => Check.Equal(0, Warnings("released"), "warnings");

    [Test]
    public static void ALoopLeftEarlyClosesItsStream() => Check.Equal(0, Warnings("left"), "warnings");

    [Test]
    public static void ARefusedLeaveIsOneWarningAndKeepsWhatTheLoopBodyThrew() => Check.Equal(1, Warnings("leave-refused"), "warnings");

    [Test]
    public static void AFailedLoopPullCarriesTheClosesFailure()
    {
        using var stream = Agent().Stream("x");
        // An operation Rust does not have, and a cell nobody holds: the pull fails, and so does the close of it.
        var pulls = new Pulls("no.such.operation", Cell(stream));
        var error = Check.Throws<IshException>(() => pulls.Take<StreamEvent>(pulls.Enter(), null, 1UL << 52), "the pull");
        Check.Equal("invalid_argument", error.Code, "code");
        Check.That(error.InnerException?.Message.Contains("unknown handle cell") == true, $"the close's failure as the cause: {error.InnerException}");
    }

}
