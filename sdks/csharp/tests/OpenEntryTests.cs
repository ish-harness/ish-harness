using Ish.Harness.Errors;

namespace Ish.Harness.Tests;

public static class OpenEntryTests
{
    [Test]
    public static void AnUnknownOpenEntryIsAStateErrorFromRust()
    {
        var session = new Session(null, null);
        try
        {
            var error = Check.Throws<IshException>(() => Session.Open("unknown", "{}", session), "unknown open entry");
            Check.Equal("state_unexpected", error.Code, "error code");
            Check.Equal("open_entry is unknown", error.Message, "error message");
        }
        finally
        {
            session.Release();
        }
    }
}
