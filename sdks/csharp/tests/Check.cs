using System.Text.Json;

namespace Ish.Harness.Tests;

[AttributeUsage(AttributeTargets.Method)]
public sealed class TestAttribute : Attribute;

public sealed class CheckFailed(string message) : Exception(message);

public static class Check
{
    public static void That(bool condition, string message)
    {
        if (!condition) throw new CheckFailed(message);
    }

    public static void Equal<T>(T expected, T actual, string what)
    {
        if (!EqualityComparer<T>.Default.Equals(expected, actual)) throw new CheckFailed($"{what}: expected {expected}, got {actual}");
    }

    public static TError Throws<TError>(Action action, string what) where TError : Exception
    {
        try { action(); }
        catch (TError error) { return error; }
        throw new CheckFailed($"{what}: expected {typeof(TError).Name}");
    }

    public static async Task<TError> ThrowsAsync<TError>(Func<Task> action, string what) where TError : Exception
    {
        try { await action(); }
        catch (TError error) { return error; }
        throw new CheckFailed($"{what}: expected {typeof(TError).Name}");
    }

    public static JsonElement Json(string text) => JsonDocument.Parse(text).RootElement.Clone();

    /// <summary>A fresh temporary directory, removed when the returned scope is disposed.</summary>
    public static TempDir Temp() => new();
}

public sealed class TempDir : IDisposable
{
    public string Path { get; } = Directory.CreateDirectory(System.IO.Path.Combine(System.IO.Path.GetTempPath(), "ish-gen-cs-" + Guid.NewGuid().ToString("N"))).FullName;

    public void Dispose()
    {
        try { Directory.Delete(Path, true); }
        catch (IOException) { }
    }
}
