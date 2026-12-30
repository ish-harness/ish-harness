using System.Diagnostics;
using Ish.Harness.Errors;

namespace Ish.Harness.Tests;

/// <summary>A failed close of a connector store is told once: Close raises it and nothing is warned; a Dispose, which cannot raise it, is one warning.</summary>
public static class StoreCloseTests
{
    public const string ChildArgument = "--store-close-child";

    private static Persistence Failing() => new(storage: _ => new object(), storageClose: () => throw new InvalidOperationException("disk close failed"));

    /// <summary>The child's part: <c>close</c> or <c>dispose</c>.</summary>
    public static int Child(string part)
    {
        if (part == "close") Check.Equal("disk close failed", Check.Throws<IshException>(Failing().Close, "a failed close").Message, "the message");
        else Failing().Dispose();
        return 0;
    }

    private static string Errors(string part)
    {
        var self = Environment.ProcessPath!;
        var start = new ProcessStartInfo(self) { RedirectStandardError = true, UseShellExecute = false };
        if (Path.GetFileNameWithoutExtension(self) == "dotnet") start.ArgumentList.Add(typeof(StoreCloseTests).Assembly.Location);
        start.ArgumentList.Add(ChildArgument);
        start.ArgumentList.Add(part);
        using var child = Process.Start(start)!;
        var errors = child.StandardError.ReadToEnd();
        child.WaitForExit();
        Check.That(child.ExitCode == 0, $"the child ({part}) exited with {child.ExitCode}: {errors}");
        return errors;
    }

    [Test]
    public static void AFailedStoreCloseIsToldOnce()
    {
        var raised = Errors("close");
        Check.That(!raised.Contains("ish: warning:"), raised);
        var unraised = Errors("dispose");
        Check.That(unraised.Split("ish: warning:").Length == 2 && unraised.Contains("disk close failed"), unraised);
    }
}
