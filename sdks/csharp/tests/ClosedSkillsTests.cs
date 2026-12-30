using Ish.Harness.Errors;
using Ish.Harness.Types;

namespace Ish.Harness.Tests;

public static class ClosedSkillsTests
{
    [Test]
    public static void AClosedSkillCatalogOfAToolIsHandleClosed()
    {
        var catalog = new Skills();
        catalog.Close();
        var tool = new Tool("shut", "d", "city: string", (_, _) => "x", requiresSkill: "deploy", skills: catalog);
        var agent = new Agent(tools: [tool], modelHandler: (_, _) => new ModelResponse { Content = "done" });
        Check.Equal("handle_closed", Check.Throws<IshException>(() => agent.Run("x"), "the run").Code, "code");
    }

    [Test]
    public static void TheAgentsClosedHandleIsReportedBeforeTheRuns()
    {
        var context = new Context();
        var catalog = new Skills();
        context.Close();
        catalog.Close();
        var agent = new Agent(context: context, modelHandler: (_, _) => new ModelResponse { Content = "done" });
        var error = Check.Throws<IshException>(() => agent.Run("x", skills: catalog), "the run");
        Check.Equal("handle_closed", error.Code, "code");
        Check.That(error.Message.Contains("Context is closed"), error.Message);
    }
}
