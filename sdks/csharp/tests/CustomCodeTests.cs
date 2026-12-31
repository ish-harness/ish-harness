using Ish.Harness.Errors;

namespace Ish.Harness.Tests;

public static class CustomCodeTests
{
    [Test]
    public static void AConstructedErrorKeepsTheCodeItWasGiven()
    {
        var error = new IshException("boom", "custom_code", new Dictionary<string, System.Text.Json.JsonElement>(), null);
        Check.Equal("custom_code", error.Code, "code");
        Check.Equal("boom", error.Message, "message");
    }
}
