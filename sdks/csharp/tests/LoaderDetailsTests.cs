using System.Diagnostics;
using Ish.Harness.Errors;

namespace Ish.Harness.Tests;

/// <summary>The details of a loader failure are read with no library to ask.</summary>
public static class LoaderDetailsTests
{
    public const string ChildArgument = "--loader-details-child";

    public static int Child()
    {
        var made = new BudgetExceededError("spent", new BudgetExceededDetails { Kind = "x" }); // built with no library, before anything asks for one
        Console.Write($"{made.Code} {made.Details!.Kind} ");
        Console.Write(Check.Throws<NativeLibraryError>(() => new Agent().Validate(), "no library").Details?.Path);
        return 0;
    }

    [Test]
    public static void TheDetailsOfALoaderFailureAreReadWithoutALibrary()
    {
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardOutput = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(LoaderDetailsTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        start.Environment["ISH_NATIVE_LIBRARY"] = "/nonexistent/ish";
        using var child = Process.Start(start)!;
        var written = child.StandardOutput.ReadToEnd();
        child.WaitForExit();
        Check.Equal("budget_exceeded x /nonexistent/ish", written, "the typed error and details.path");
    }
}
