namespace Ish.Harness.Tests;

/// <summary>Wrappers whose answer only Rust gives: each test asserts the value Rust returned, so a poisoned answer
/// (ISH_ABI_MUTATE) fails it.</summary>
public static class OpsMutationAnswersTests
{
    [Test]
    public static void AguiStreamEmitReturnsTheTimestampRustRecorded()
    {
        using var client = new IshClient();
        using var stream = new AGUIStream(client);
        var timestamp = stream.Emit(new AguiStreamEmitRequest
        {
            EventType = AguiStreamEmitRequestEventType.Token,
            Data = new Dictionary<string, object?> { ["t"] = "hi" },
            Timestamp = 12.5,
        });
        Check.Equal(12.5, timestamp, "agui.stream.emit timestamp");
    }

    [Test]
    public static void Bm25AddReturnsTheDocumentIdRustAssigned()
    {
        using var client = new IshClient();
        using var index = new BM25Index(client);
        Check.Equal(0L, index.AddDocument(new Bm25AddRequest { Text = "Aster rollback guide", Metadata = new Dictionary<string, object?> { ["tag"] = "ops" } }), "first doc_id");
        Check.Equal(1L, index.AddDocument(new Bm25AddRequest { Text = "Second guide" }), "second doc_id");
    }
}
