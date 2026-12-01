using System.Text.Json;

namespace Ish.Harness;

/// <summary>Typed access to the shared Rust crypto utilities.</summary>
public static class Crypto
{
    public static string Sha256(IshClient client, string text)
    {
        ArgumentNullException.ThrowIfNull(client);
        ArgumentNullException.ThrowIfNull(text);
        return client.Call("crypto.sha256", new { text }).GetProperty("sha256").GetString()!;
    }

    public static JsonElement Info(IshClient client)
    {
        ArgumentNullException.ThrowIfNull(client);
        return client.Call("crypto.info");
    }
}
