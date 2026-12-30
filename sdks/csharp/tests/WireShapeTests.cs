using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

public static class WireShapeTests
{
    [Test]
    public static void OpenAndClosedMembersFollowTheCore()
    {
        var open = Codec.Decode<AgentRunResponse>(Check.Json("""{"content":"ok","future":17}"""));
        Check.Equal(17, Codec.Parse(Codec.Encode(open)).GetProperty("future").GetInt32(), "open member");
        var closed = Codec.Decode<A2aClearRequest>(Check.Json("""{"handle":"x","future":17}"""));
        Check.That(!Codec.Parse(Codec.Encode(closed)).TryGetProperty("future", out _), "closed member");
    }

    [Test]
    public static void NullObjectsAndCollidingExtraMembersAreRefused()
    {
        var nil = Check.Throws<IshException>(() => Codec.Decode<A2aClearRequest>(Check.Json("null")), "null object");
        Check.Equal("decode_failed", nil.Code, "null code");
        var step = new PlanStepUpdate { Id = "a", Extra = new() { ["id"] = Check.Json("\"b\"") } };
        var request = "{\"handle\":\"x\",\"steps\":[" + Codec.Encode(step) + "]}";
        var collision = Check.Throws<IshException>(() => Runtime.NativeCall("plan.update", request), "collision");
        Check.Equal("invalid_argument", collision.Code, "collision code");
    }
}
