using System.Net;
using System.Net.Sockets;
using System.Text.Json;
using Ish.Harness.Errors;

namespace Ish.Harness.Tests;

/// <summary>A model configuration read from JSON: a name the type lacks reaches Rust as written and is refused there; Rust gets `extra` as that
/// member.</summary>
public static class ModelConfigDecodeTests
{
    [Test]
    public static void ANameAModelConfigurationReadFromJsonLacksIsRefused()
    {
        var (sent, error) = RunDecoded("\"modle\":1");
        Check.That(error.Contains("unknown option 'modle'") && sent == "", $"the run: {error}; the provider got {sent}");
    }

    [Test]
    public static void RustGetsTheExtraOfAModelConfigurationReadFromJsonAsExtra()
    {
        var (sent, error) = RunDecoded("\"extra\":{\"temperature\":1}");
        Check.That(error.Contains("extra member 'temperature' collides") && sent == "", $"the run: {error}; the provider got {sent}");
    }

    [Test]
    public static void ANullExtraReadFromJsonIsNoExtra()
    {
        var (sent, error) = RunDecoded("\"extra\":null");
        Check.That(sent.Contains("\"model\":\"m\""), $"the run: {error}; the provider got {sent}");
    }

    // runs an agent with the configuration `member` is added to; answers the provider's requests and the run's error
    private static (string Sent, string Error) RunDecoded(string member)
    {
        var probe = new TcpListener(IPAddress.Loopback, 0);
        probe.Start();
        var url = $"http://127.0.0.1:{((IPEndPoint)probe.LocalEndpoint).Port}/";
        probe.Stop();
        using var provider = new HttpListener();
        provider.Prefixes.Add(url);
        provider.Start();
        var sent = "";
        _ = Task.Run(async () =>
        {
            while (provider.IsListening)
            {
                var call = await provider.GetContextAsync();
                using (var reader = new StreamReader(call.Request.InputStream)) sent += await reader.ReadToEndAsync();
                call.Response.StatusCode = 400;
                call.Response.Close();
            }
        });
        var config = JsonSerializer.Deserialize<ModelConfig>(
            $"{{\"provider\":\"openai_chat\",\"name\":\"m\",\"api_key\":\"fixture\",\"base_url\":\"{url}v1\",{member}}}")!;
        try
        {
            new Agent(modelConfig: config).Run("hi");
            return (sent, "no error");
        }
        catch (IshException error)
        {
            return (sent, error.Message);
        }
    }
}
