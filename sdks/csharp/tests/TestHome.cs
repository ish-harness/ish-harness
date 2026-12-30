using System.Runtime.InteropServices;

namespace Ish.Harness.Tests;

/// <summary>
/// The tests have a user's folder of their own: without a store given, a session goes to <c>&lt;the user's data folder&gt;/ish/sessions.db</c>,
/// which is never the one of whoever runs the tests. Their child processes get it too.
/// </summary>
public sealed class TestHome : IDisposable
{
    private readonly string _folder = Directory.CreateTempSubdirectory("ish-test-home-").FullName;

    public TestHome()
    {
        // a key or endpoint of whoever runs the tests reaches no model provider
        foreach (var name in new[] {
            "OPENAI_API_KEY", "AZURE_AI_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY",
            "GOOGLE_API_KEY", "TYPESAFE_API_KEY", "JEV_API_KEY", "OPENAI_BASE_URL",
            "AZURE_AI_ENDPOINT", "ANTHROPIC_BASE_URL", "GEMINI_BASE_URL",
        })
        {
            Environment.SetEnvironmentVariable(name, null);
            if (!OperatingSystem.IsWindows() && UnsetVariable(name) != 0) throw new InvalidOperationException($"{name} was not unset");
        }
        // the variables the core finds the data folder with (macOS, Windows, Linux), and the one a user may name another with
        foreach (var name in new[] { "HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR" })
        {
            Environment.SetEnvironmentVariable(name, _folder);
            // .NET on Unix keeps its variables to itself: the core reads the ones of the process
            if (!OperatingSystem.IsWindows() && SetVariable(name, _folder, 1) != 0) throw new InvalidOperationException($"{name} was not set");
        }
    }

    public void Dispose()
    {
        try { Directory.Delete(_folder, recursive: true); }
        catch (IOException) { } // a store the core still has open (Windows)
        catch (UnauthorizedAccessException) { }
    }

    [DllImport("libc", EntryPoint = "unsetenv")]
    private static extern int UnsetVariable(string name);

    [DllImport("libc", EntryPoint = "setenv")]
    private static extern int SetVariable(string name, string value, int overwrite);
}
