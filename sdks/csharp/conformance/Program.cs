// The runner's entry point (port of run_case's driver and `fn main` of sdks/conformance/rust/src/main.rs).
using System.Text;
using System.Text.Json.Nodes;
using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Conformance;

/// <summary>An early `return Ok(json!(..))` of run_case: the case's result, thrown out of the phase that produced it.</summary>
internal sealed class Return : Exception
{
    public JsonNode? Value;

    public Return(JsonNode? value)
    {
        Value = value;
    }
}

internal static partial class Runner
{
    /// <summary>run_case: the phases in order; an early return ends the case with its value.</summary>
    public static JsonNode? RunCase()
    {
        var c = Ctx.Load();
        try
        {
            Phase1(c);
            Phase2(c);
            Phase3(c);
            Phase4(c);
            Phase5(c);
            Phase6(c);
            return Phase7(c);
        }
        catch (Return r)
        {
            return r.Value;
        }
        finally
        {
            // run_case's locals drop when it returns: the connector stores (their handle closes), then the temporary directories are removed (Vec drops in order).
            foreach (var store in c.ConnectorStores)
            {
                try
                {
                    store.Dispose();
                }
                catch (IshException)
                {
                }
            }
            foreach (var guard in c.TempGuards) guard.Dispose();
        }
    }
}

public static class Program
{
    public static int Main()
    {
        Console.OutputEncoding = new UTF8Encoding(false);
        JsonNode? output;
        try
        {
            if (Environment.GetEnvironmentVariable(SessionCases.AcpChild) is not null)
            {
                SessionCases.ServeAcp(); // the child process of a session_functions case serves the case's agent and prints nothing itself
                return 0;
            }
            output = Runner.RunCase();
        }
        catch (InvokeError err)
        {
            Fail(err.ToString());
            return 1;
        }
        catch (IshException err)
        {
            Fail(err.ToString());
            return 1;
        }
        var stdout = Console.Out;
        stdout.WriteLine(Js.Dump(output));
        stdout.Flush();
        Environment.Exit(0);
        return 0;
    }

    private static void Fail(string message)
    {
        Console.Error.WriteLine($"C# conformance runner failed: {message}");
        Console.Error.Flush();
        Console.Out.Flush();
        Environment.Exit(1);
    }
}
