using System.Diagnostics;
using System.Globalization;
using System.Text.Json;
using System.Text.RegularExpressions;
using Ish.Harness.Errors;
using Ish.Harness.Native;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

/// <summary>The one table of typed and raw error details (sdks/generator/details_cases.json), read by every SDK.</summary>
public static class ErrorDetailsTableTests
{
    public const string ChildArgument = "--error-details-table-child";

    private const string Language = "csharp";

    private static JsonElement Cases()
    {
        var folder = new DirectoryInfo(AppContext.BaseDirectory);
        while (folder is not null && !File.Exists(Path.Combine(folder.FullName, "generator", "details_cases.json"))) folder = folder.Parent;
        using var cases = JsonDocument.Parse(File.ReadAllText(Path.Combine(folder!.FullName, "generator", "details_cases.json")));
        return cases.RootElement.Clone();
    }

    /// <summary>The rows of a section this language can write, with its accepted differences in place of the row's values.</summary>
    private static IEnumerable<Dictionary<string, JsonElement>> Rows(string section)
    {
        foreach (var element in Cases().GetProperty(section).EnumerateArray())
        {
            var row = Members(element);
            if (row.TryGetValue("only", out var only) && !only.EnumerateArray().Any(l => l.GetString() == Language)) continue;
            if (row.TryGetValue("differs", out var differs) && differs.TryGetProperty(Language, out var mine))
                foreach (var (name, value) in Members(mine)) row[name] = value;
            yield return row;
        }
    }

    private static Dictionary<string, JsonElement> Members(JsonElement value) => value.EnumerateObject().ToDictionary(m => m.Name, m => m.Value);

    /// <summary>A value of the table: its marks are the values they stand for.</summary>
    private static object? Value(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.Object when value.TryGetProperty("$", out var mark) => mark.GetString() == "nan" ? double.NaN : "\ud800",
        JsonValueKind.Object => Members(value).ToDictionary(m => m.Key, m => Value(m.Value)),
        JsonValueKind.String => value.GetString(),
        JsonValueKind.Number => value.GetDouble(),
        JsonValueKind.Null => null,
        _ => value.GetBoolean(),
    };

    /// <summary>One text of a value: members by name, numbers by value.</summary>
    private static string Canon(object? value) => value switch
    {
        null => "null",
        JsonElement element => Canon(Value(element)),
        string text => "\"" + text + "\"",
        IDictionary<string, object?> members => "{" + string.Join(",", members.OrderBy(m => m.Key, StringComparer.Ordinal).Select(m => m.Key + ":" + Canon(m.Value))) + "}",
        double or float or long or int => Convert.ToDouble(value, CultureInfo.InvariantCulture).ToString("R", CultureInfo.InvariantCulture),
        _ => value.ToString()!,
    };

    private static object? Raw(IshException error)
    {
        try
        {
            return error.RawDetails.Where(m => !m.Key.StartsWith("callback_") && m.Key != "message").ToDictionary(m => m.Key, m => Value(m.Value));
        }
        catch (IshException refused) { return new Dictionary<string, object?> { ["refused"] = refused.Code }; }
    }

    /// <summary>The typed record by its wire names, unset members left out; null when there is none.</summary>
    private static object? Typed(IshException error)
    {
        var record = error.GetType().GetProperty("Details")!.GetValue(error);
        return record?.GetType().GetProperties().Where(p => p.Name != "EqualityContract" && p.GetValue(record) is not null)
            .ToDictionary(p => Regex.Replace(p.Name, "(?<!^)(?=[A-Z])", "_").ToLowerInvariant(),
                p => p.Name == "TotalTokens" && p.GetValue(record) is not long ? "not an integer" : p.GetValue(record));
    }

    private static void Same(string name, object? expected, object? actual) => Check.Equal(Canon(expected), Canon(actual), name);

    private static BudgetExceededDetails Record(JsonElement members)
    {
        var given = (Dictionary<string, object?>)Value(members)!;
        return new()
        {
            Kind = (string?)given.GetValueOrDefault("kind"),
            Reason = (string?)given.GetValueOrDefault("reason"),
            TotalTokens = given.GetValueOrDefault("total_tokens") is double tokens ? (long)tokens : null,
            TotalCostUsd = given.GetValueOrDefault("total_cost_usd") as double?,
        };
    }

    private static object? ExpectedRaw(Dictionary<string, JsonElement> row) =>
        row.TryGetValue("refused", out var refused) && refused.ValueKind == JsonValueKind.String
            ? new Dictionary<string, object?> { ["refused"] = refused.GetString() }
            : row["raw"];

    private static T Arrived<T>(Action raise) where T : IshException
    {
        try { raise(); }
        catch (T error) { return error; }
        throw new InvalidOperationException("the tool's error did not arrive");
    }

    /// <summary>A tool raises it, and the run ends with what arrives.</summary>
    private static T RaisedInATool<T>(IshException raised) where T : IshException => Arrived<T>(() =>
    {
        var tool = new Tool("echo", "Echo", "", (System.Text.Json.Nodes.JsonObject _, Cancellation _) => throw raised);
        var call = JsonSerializer.Deserialize<ToolCall>("""{"id":"c","name":"echo","arguments":{}}""")!;
        new Agent(tools: [tool], toolErrors: "raise", modelHandler: (HostModelRequest _, ModelChunks _) => new ModelResponse { ToolCalls = [call] }).Run("x");
    });

    /// <summary>The nested records of what a tool reports are Rust's: a whole float is the integer and an unknown member is dropped.</summary>
    private static void AReportedRecordFollowsTheTable()
    {
        foreach (var row in Rows("report"))
        {
            var details = JsonSerializer.Deserialize<Dictionary<string, JsonElement>>(row["sent"].GetString()!)!;
            var arrived = RaisedInATool<ApprovalRequiredError>(new IshException("spent", row["code"].GetString(), details, null));
            // as text: a whole float that was not made an integer would read 1.0
            static string Text(JsonElement spent) => string.Join(",", spent.EnumerateObject().Select(member => member.Name + "=" + member.Value.GetRawText()).Order(StringComparer.Ordinal));
            Check.Equal(Text(row["spent"]), Text(arrived.RawDetails["spent"]), row["name"].GetString()!);
        }
    }

    /// <summary>With no library the record of the caller is still its details, and reading it as raw details raises the loader's error.</summary>
    public static int Child()
    {
        foreach (var row in Rows("caller"))
        {
            var name = row["name"].GetString();
            var error = new BudgetExceededError("spent", Record(row["record"]));
            Same("no library, raw, " + name, new Dictionary<string, object?> { ["refused"] = Cases().GetProperty("no_library").GetProperty("raw_error").GetString() }, Raw(error));
            Same("no library, typed, " + name, row["typed"], Typed(error));
        }
        foreach (var row in Rows("loader"))
        {
            var name = row["name"].GetString();
            var members = ((Dictionary<string, object?>)Value(row["members"])!).Select(m => (m.Key, m.Value!)).ToArray();
            var error = HostErrors.Make(row["code"].GetString()!, null, members);
            Same("loader raw, " + name, row["raw"], Raw(error));
            Same("loader typed, " + name, row["typed"], Typed(error));
        }
        Console.Write("done");
        return 0;
    }

    [Test]
    public static void RawAndTypedDetailsFollowTheTable()
    {
        foreach (var row in Rows("rust"))
        {
            var name = row["name"].GetString();
            try
            {
                Runtime.OpenEnvelope("{\"ok\":false,\"error\":\"x\",\"code\":\"budget_exceeded\",\"details\":" + row["sent"].GetString() + "}");
                Check.Equal("an error", "none", "Rust, " + name);
            }
            catch (BudgetExceededError error)
            {
                Same("raw, " + name, row["raw"], Raw(error));
                Same("typed, " + name, row["typed"], Typed(error));
            }
            catch (IshException other) { Same("error, " + name, row["error"], other.Code); }
        }
        foreach (var row in Rows("caller"))
        {
            var name = row["name"].GetString();
            var record = Record(row["record"]);
            var made = new BudgetExceededError("spent", record);
            Same("raw, " + name, ExpectedRaw(row), Raw(made));
            Same("typed, " + name, row["typed"], Typed(made));
            var arrived = RaisedInATool<BudgetExceededError>(new BudgetExceededError("spent", record));
            Same("raised raw, " + name, row["raised_raw"], Raw(arrived));
            Same("raised typed, " + name, row["raised_typed"], Typed(arrived));
        }

        AReportedRecordFollowsTheTable();

        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardOutput = true, RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(ErrorDetailsTableTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        start.Environment["ISH_NATIVE_LIBRARY"] = "/nonexistent/ish";
        using var child = Process.Start(start)!;
        var failure = child.StandardError.ReadToEndAsync();
        var written = child.StandardOutput.ReadToEnd();
        child.WaitForExit();
        Check.Equal("done", written, "the rows with no library: " + failure.Result);
    }
}
