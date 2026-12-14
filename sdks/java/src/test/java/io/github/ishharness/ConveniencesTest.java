package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Generated conveniences that close the gaps against the removed hand-written SDK: facade tool shortcuts, the storage
 * directory, plan tools and the Rust-held approval session. */
class ConveniencesTest {
  @Test
  void facadeAgentToolsAreNonEmpty(@TempDir Path dir) throws Exception {
    try (IshClient ish = new IshClient()) {
      IshClient ops = ish;
      try (MemoryStore memory = new MemoryStore(ops)) {
        assertFalse(memory.agentTools().isEmpty());
      }
      try (SkillCatalog catalog = new SkillCatalog(ops)) {
        assertFalse(catalog.agentTools().isEmpty());
        assertNull(catalog.get(SkillsGetRequest.builder().name("missing").filePath("references/a.md").build()), "a reference of an unknown skill is the null Rust answers");
      }
      try (Sandbox sandbox = new Sandbox(ops, SandboxCreateRequest.builder().rootDir(dir.toString()).build())) {
        assertTrue(sandbox.agentTools().stream().anyMatch(tool -> "read_file".equals(tool.get("name"))));
        // The create response stays readable (0.1.2 kernelIsolationBackend); root_dir is Rust's canonical root.
        assertEquals(dir.toRealPath().toString(), sandbox.rootDir());
        assertEquals(ops.sandboxCreate(SandboxCreateRequest.builder().rootDir(dir.toString()).build()).kernelIsolationBackend(),
            sandbox.kernelIsolationBackend());
        assertNull(Sandbox.fromHandle(ops, sandbox.handle()).kernelIsolationBackend(), "a wrapped handle has no create response");
      }
    }
  }

  @Test
  void facadesWrapHandlesOnlyThroughFromHandle(@TempDir Path dir) throws Exception {
    // A public (IshClient, String) constructor would let new Sandbox(ops, "dir") compile and treat "dir" as a handle.
    for (Class<?> type : List.of(ApprovalResumeSession.class, ContextStore.class, ControlPlaneServer.class, DataPlanePolicy.class,
        DocumentIndex.class, MemoryStore.class, PermissionsManager.class, PersistenceStore.class, Sandbox.class, SkillCatalog.class)) {
      assertTrue(java.lang.reflect.Modifier.isStatic(type.getMethod("fromHandle", IshClient.class, String.class).getModifiers()), type.getName());
      assertFalse(java.lang.reflect.Modifier.isPublic(type.getDeclaredConstructor(IshClient.class, String.class).getModifiers()), type.getName());
    }
    try (IshClient ish = new IshClient()) {
      IshClient ops = ish;
      String handle = ops.sandboxCreate(SandboxCreateRequest.builder().rootDir(dir.toString()).build()).handle();
      try (Sandbox sandbox = Sandbox.fromHandle(ops, handle)) {
        assertEquals(handle, sandbox.handle());
        sandbox.writeFile(SandboxWriteFileRequest.builder().path("a.txt").content("x").build());
        assertEquals("x", java.nio.file.Files.readString(dir.resolve("a.txt")));
      }
    }
  }

  @Test
  void storageDirectoryAndPlanTools(@TempDir Path dir) {
    try (IshClient ish = new IshClient()) {
      IshClient ops = ish;
      try (ContextStore bound = new ContextStore(ops, ContextCreateRequest.builder().storageDir(dir.toString()).build(), null)) {
        assertEquals(dir.getFileName().toString(), Path.of(bound.storageDirectory()).getFileName().toString());
      }
      try (ContextStore plain = new ContextStore(ops)) {
        assertNull(plain.storageDirectory());
      }
      try (PlanHandle plan = ops.planCreateHandle()) {
        assertFalse(plan.agentTools().tools().isEmpty());
      }
    }
  }

  @Test
  void approvalResumeSessionIsHeldInRust(@TempDir Path dir) {
    try (IshClient ish = new IshClient()) {
      IshClient ops = ish;
      try (PersistenceStore store = new PersistenceStore(ops, PersistenceCreateRequest.builder().path(dir.resolve("p.sqlite").toString()).build())) {
        store.saveSnapshot(PersistenceSnapshotSaveRequest.builder().snapshotId("snap_s").payload(Map.of(
            "snapshot_id", "snap_s", "trace_id", "tr_s", "status", "pending_approval", "step_index", 0,
            "history_json", "[]", "pending_actions_json", "[{\"id\":\"call_1\",\"name\":\"write\",\"arguments\":{}}]")).build());
        try (ApprovalResumeSession session = new ApprovalResumeSession(ops, ApprovalResumeSessionBeginRequest.builder().snapshotId("snap_s").build(), store)) {
          assertFalse(session.state().finished());
          assertNotNull(session.saveProgress(ApprovalResumeSessionSaveProgressRequest.builder().history(List.of()).build()).revision());
          assertTrue(session.finish());
          assertThrows(IshException.class, session::finish);
        }
      }
    }
  }
}
