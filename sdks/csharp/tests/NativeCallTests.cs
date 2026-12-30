using Ish.Harness.Errors;
using Ish.Harness.Types;
using System.Diagnostics;

namespace Ish.Harness.Tests;

/// <summary>The number of native calls a request or an answer takes does not grow with the number of values in it.</summary>
public static class NativeCallTests
{
    private const string Child = "ISH_TEST_NATIVE_CALLS_CHILD";
    public const string ChildArgument = "--native-calls-child";

    private sealed record Counted(string Name, double Score, byte[] Data);

    /// <summary>The child's part: it sends one request of `values` values, and one Rust refuses of each kind.</summary>
    public static int Send(int values)
    {
        using var home = new TestHome();
        using var pad = new Scratchpad();
        var held = new List<object?>();
        for (var index = 0; index < values; index++)
        {
            var text = $"value {index} \ud83d\ude00";
            held.Add(new object?[] { text, index + 0.5, new Counted(text, 1, [1, 2, 3]), new Dictionary<string, object?> { [text] = true }, new A2aMessageInput { Sender = text, Recipient = "b", Payload = index, Timestamp = 1.5 } });
        }
        pad.Set("k", held);
        Check.Throws<IshException>(() => pad.Set("k", new object?[] { held, double.PositiveInfinity }), "an infinite number");
        Check.Throws<IshException>(() => pad.Set("k", new object?[] { held, "\ud800" }), "a string that is not Unicode");
        var parts = string.Join(",", Enumerable.Range(0, values).Select(index => $"{{\"type\":\"text\",\"text\":\"{index}\",\"future\":null}},{{\"type\":\"image\",\"media_type\":\"a/b\",\"data\":\"AA==\"}}"));
        var message = Codec.Decode<ChatMessage>(Codec.Parse($"{{\"role\":\"user\",\"content\":[{parts}]}}"));
        Check.That(message.Content!.Count == 2 * values, "every part is decoded");
        Codec.Encode(message);
        return 0;
    }

    /// <summary>Text that reads like what the SDK writes beside a request for Rust is a caller's text all the same.</summary>
    [Test]
    public static void TextThatReadsLikeAMarkArrivesAsGiven()
    {
        using var home = new TestHome();
        using var pad = new Scratchpad();
        foreach (var text in new[] { "~[0]", "\u0000ish", "1e+9990", "[1e+9990]", "\"\u0000ish\":[1e+9990]", "\u0000ish:omit", "1e+9001", "4607182418800017408e+9998" })
        {
            var given = new Dictionary<string, object?> { [text] = text, ["\u0000ish"] = new[] { text }, ["arguments"] = new[] { text } };
            pad.Set("k", given);
            Check.Equal(Codec.Encode(given), Codec.Encode(pad.Get("k").Value), "a tool argument, a metadata key and a metadata value");
            var message = Codec.Decode<ChatMessage>(Codec.ToElement(new ChatMessage { Role = "user", Content = [new TextPart { Type = "text", Text = text }] }));
            Check.Equal(text, ((TextPart)message.Content![0]).Text, "a prompt");
        }
    }

    [Test]
    public static void ARequestTakesTheSameNativeCallsWhateverItsSize()
    {
        var small = Calls(2);
        var large = Calls(5000);
        Check.That(small == large, $"2 values took {small} native calls, 5000 took {large}");
    }

    private static int Calls(int values)
    {
        var trace = Path.Combine(Path.GetTempPath(), "ish-union-calls-" + Guid.NewGuid().ToString("N"));
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(NativeCallTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        start.ArgumentList.Add(values.ToString());
        start.Environment["ISH_ABI_UNION_TRACE_FILE"] = trace;
        using var child = Process.Start(start)!;
        var output = child.StandardOutput.ReadToEndAsync();
        var errors = child.StandardError.ReadToEndAsync();
        if (!child.WaitForExit(600_000)) { child.Kill(); throw new Exception($"the child with {values} values did not finish"); }
        Check.That(child.ExitCode == 0, $"the child exited with {child.ExitCode}: {output.Result} {errors.Result}");
        var calls = File.ReadAllLines(trace).Length;
        File.Delete(trace);
        return calls;
    }
}
