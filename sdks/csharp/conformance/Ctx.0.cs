// run_case state shared by every phase (slice ctx0: main.rs run_case lines 2231-2240).
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

internal sealed partial class Ctx
{
    public string CaseJson = "";
    public JsonNode? TestCase;
    public string Kind = "";
    public string MockUrl = "";
    public List<string> OwnedHandles = new();
    public List<IDisposable> TempGuards = new();

    /// <summary>The top of run_case: the case JSON (file or inline), its kind, the mock URL and the empty handle/guard lists.</summary>
    public static Ctx Load()
    {
        var c = new Ctx();
        var path = Environment.GetEnvironmentVariable("ISH_CONFORMANCE_CASE_FILE");
        if (path is not null)
        {
            try
            {
                c.CaseJson = File.ReadAllText(path);
            }
            catch (Exception error)
            {
                throw new InvalidOperationException("failed to read conformance case file", error);
            }
        }
        else
        {
            c.CaseJson = Runner.EnvStr("ISH_CONFORMANCE_CASE_JSON");
        }
        try
        {
            c.TestCase = Js.Parse(c.CaseJson);
        }
        catch (Exception error)
        {
            throw new InvalidOperationException("invalid case json", error);
        }
        c.Kind = Js.Str(Js.At(c.TestCase, "kind")) ?? "";
        c.MockUrl = Runner.EnvStr("ISH_CONFORMANCE_MOCK_URL");
        c.OwnedHandles = new List<string>();
        c.TempGuards = new List<IDisposable>();
        return c;
    }
}
