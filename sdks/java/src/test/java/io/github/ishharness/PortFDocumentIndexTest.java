package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.util.List;
import org.junit.jupiter.api.Test;

/** Ported from DocumentIndexTest: Rust retrieval over a document handle and the handle lifetime. */
class PortFDocumentIndexTest {
  @Test
  void projectsRustRetrievalAndHandleLifetime() {
    String source = "service:\n  name: ledger\n  retries: 4\n";
    try (IshClient ish = IshClient.load()) {
      Ops ops = ish.ops();
      DocumentIndex index = new DocumentIndex(ops, DocumentIndexCreateRequest.builder().source(source).build());
      try (index) {
        assertTrue(index.inspect().contains("format=yaml"));
        assertTrue(index.search(DocumentIndexSearchRequest.builder().query("ledger").build()).contains("ledger"));
        assertTrue(index.compare(DocumentIndexCompareRequest.builder()
            .queries(List.of(DocumentIndexCompareRequestQueriesItem.builder().label("name").query("ledger").build()))
            .build()).contains("name:"));
        assertEquals("path=service.name\n\"ledger\"",
            index.read(DocumentIndexReadRequest.builder().path("service.name").build()));
        assertEquals(source, index.read(DocumentIndexReadRequest.builder().full(true).build()));
        IshException error = assertThrows(IshException.class,
            () -> index.search(DocumentIndexSearchRequest.builder().query("ledger").limit(-1L).build()));
        assertTrue(error.getMessage().contains("limit must be a non-negative integer"), error.getMessage());
        assertEquals(2L, index.stats().searchCalls());
        assertEquals(1L, index.stats().fullReadCalls());
      }
      IshException closed = assertThrows(IshException.class, index::stats);
      assertTrue(closed.getMessage().contains("Invalid document index handle"), closed.getMessage());
    }
  }
}
