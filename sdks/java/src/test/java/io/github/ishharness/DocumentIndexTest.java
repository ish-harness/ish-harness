package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;

class DocumentIndexTest {
  @Test
  void projectsRustRetrievalAndHandleLifetime() {
    String library = System.getenv("ISH_NATIVE_LIBRARY");
    Assumptions.assumeTrue(library != null && Files.isRegularFile(Path.of(library)));
    String source = "service:\n  name: ledger\n  retries: 4\n";
    try (var client = new IshClient(Path.of(library))) {
      var index = new DocumentIndex(client, source);
      try (index) {
        assertTrue(index.inspect().contains("format=yaml"));
        assertTrue(index.search("ledger").contains("ledger"));
        assertTrue(index.compare(List.of(Map.of("label", "name", "query", "ledger"))).contains("name:"));
        assertEquals("path=service.name\n\"ledger\"", index.read(null, null, "service.name", null));
        assertEquals(source, index.read(null, null, null, true));
        assertTrue(assertThrows(IshClient.IshException.class, () -> index.search("ledger", -1))
            .getMessage().contains("limit must be a non-negative integer"));
        assertEquals(2, index.stats().path("search_calls").asInt());
        assertEquals(1, index.stats().path("full_read_calls").asInt());
      }
      assertTrue(assertThrows(IshClient.IshException.class, index::stats)
          .getMessage().contains("Invalid document index handle"));
    }
  }
}
