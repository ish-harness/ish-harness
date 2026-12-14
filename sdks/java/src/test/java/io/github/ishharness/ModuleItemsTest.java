package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Module items: filesystemTools, resolvePersistence and the tool/workflow/subagent factories of Functions. */
class ModuleItemsTest {
  @Test
  void filesystemToolsBindRustToolsToASandbox(@TempDir Path dir) {
    try (var sandbox = new LocalSandbox(dir.toString(), null, null, null, null, null, null, null, null)) {
      SandboxToolSet toolSet = Functions.filesystemTools(sandbox);
      List<Object> names = toolSet.tools().stream().map(tool -> tool.get("name")).toList();
      assertTrue(names.contains("read_file") && !names.contains("eval_code"), names.toString());
      assertTrue(toolSet.tools().stream().allMatch(tool -> tool.get("operation") != null && tool.get("base_payload") != null));
      toolSet.close();
      assertNotNull(sandbox.ls(null), "a sandbox the caller passed stays open");
      try (var fromRoot = Functions.filesystemTools(null, dir.toString())) {
        assertEquals(toolSet.tools().size(), fromRoot.tools().size());
      }
      assertEquals("sandboxOrPath must be a sandbox or a path string, not number", assertThrows(InvalidArgumentException.class, () -> Functions.filesystemTools(42)).getMessage());
    }
  }

  @Test
  @SuppressWarnings("unchecked")
  void filesystemToolsOwnTheSandboxTheyOpenForAPath(@TempDir Path dir) {
    try (var client = new IshClient()) {
      SandboxToolSet toolSet = Functions.filesystemTools(dir.toString());
      String handle = (String) ((Map<String, Object>) toolSet.tools().get(0).get("base_payload")).get("handle");
      client.sandboxLs(SandboxLsRequest.builder().handle(handle).build());
      toolSet.close();
      assertThrows(RuntimeException.class, () -> client.sandboxLs(SandboxLsRequest.builder().handle(handle).build()));
      toolSet.close();
    }
  }

  @Test
  void resolvePersistenceOpensOrReturnsAStore(@TempDir Path dir) {
    PersistenceStore opened = Functions.resolvePersistence(null, null, null, PersistenceResolveRequestMode.MEMORY, null, null);
    assertNotNull(opened);
    assertSame(opened, Functions.resolvePersistence(opened));
    Path path = dir.resolve("store.db");
    PersistenceStore file = Functions.resolvePersistence(path.toString());
    assertTrue(Files.exists(path));
    assertThrows(RuntimeException.class, () -> Functions.resolvePersistence("postgres://db/x"));
    file.close();
    opened.close();
  }

  @Test
  void resolvePersistenceLeavesTheKindOfTheArgumentToRust() {
    var refused = assertThrows(RuntimeException.class, () -> Functions.resolvePersistence(42));
    assertTrue(refused.getMessage().contains("persistence must be null, a path string or a PersistenceStore"), refused.getMessage());
  }

  @Test
  void factoriesBuildPrimitives() {
    IshClient.ToolHandler echo = arguments -> arguments;
    assertEquals("echo", Functions.tool("echo", echo, Map.of()).name());
    assertNotNull(Functions.workflow(echo, Map.of("name", "flow")));
    IshClient.HostSubagentHandler helper = (task, context, token) -> task;
    assertNotNull(Functions.subagent(helper, null, Map.of("name", "helper")));
  }
}
