namespace Ish.Harness.Tests;

public static class CreatorSelectionTests
{
    [Test]
    public static void StorageCreatorIgnoresFilePath()
    {
        using var store = new Persistence(path: "missing-directory/ignored.db", capacity: 8, storage: _ => new object());
    }
}
