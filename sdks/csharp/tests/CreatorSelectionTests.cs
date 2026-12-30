namespace Ish.Harness.Tests;

public static class CreatorSelectionTests
{
    [Test]
    public static void StorageCreatorIgnoresFilePath()
    {
        using var store = new Persistence(path: "missing-directory/ignored.db", capacity: 8, storage: _ => new object());
    }

    [Test]
    public static void CreatorMemberOfClosedSandbox()
    {
        using var dir = Check.Temp();
        using var sandbox = new Sandbox(rootDir: dir.Path);
        Check.That(sandbox.RootDir is not null, "the creator answered a root");
        sandbox.Close();
        Check.Equal("handle_closed", Check.Throws<Ish.Harness.Errors.IshException>(
            () => _ = sandbox.RootDir, "a closed sandbox").Code, "the closed sandbox's error");
    }
}
