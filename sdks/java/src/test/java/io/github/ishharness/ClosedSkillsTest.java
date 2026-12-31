package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import io.github.ishharness.errors.IshError;
import io.github.ishharness.types.AgentRunRequest;
import io.github.ishharness.types.ModelResponse;
import java.util.List;
import org.junit.jupiter.api.Test;

class ClosedSkillsTest {
  @Test
  void aClosedSkillCatalogOfAToolIsHandleClosed() {
    Skills catalog = new Skills();
    catalog.close();
    Tool tool = new Tool("shut", "d", "city: string", (arguments, cancel) -> "x").withRequiresSkill("deploy").withSkills(catalog);
    Agent agent = new Agent().withTools(List.of(tool)).withModelHandler((request, chunks) -> new ModelResponse().withContent("done"));
    IshError error = assertThrows(IshError.class, () -> agent.run("x"));
    assertEquals("handle_closed", error.getCode());
  }

  @Test
  void theAgentsClosedHandleIsReportedBeforeTheRuns() {
    Context context = new Context(new ContextOptions());
    Skills catalog = new Skills();
    context.close();
    catalog.close();
    Agent agent = new Agent().withContext(context).withModelHandler((request, chunks) -> new ModelResponse().withContent("done"));
    IshError error = assertThrows(IshError.class, () -> agent.run("x", new AgentRunRequest().withSkills(catalog)));
    assertEquals("handle_closed", error.getCode());
    assertTrue(error.getMessage().contains("Context is closed"), error.getMessage());
  }
}
