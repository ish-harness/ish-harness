package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.util.Map;
import org.junit.jupiter.api.Test;

/** Wrappers whose answer only Rust gives: each test asserts the value Rust returned, so a poisoned answer
 * (ISH_ABI_MUTATE) fails it. */
class OpsMutationAnswersTest {

  @Test
  void aguiStreamEmitReturnsTheTimestampRustRecorded() {
    try (var ish = new IshClient(); var stream = new AGUIStream(ish)) {
      assertEquals(12.5, stream.emit(AguiStreamEmitRequest.builder().eventType(AguiStreamEmitRequestEventType.TOKEN)
          .data(Map.of("t", "hi")).timestamp(12.5).build()));
    }
  }

  @Test
  void bm25AddReturnsTheDocumentIdRustAssigned() {
    try (var ish = new IshClient(); var index = new BM25Index(ish)) {
      assertEquals(0L, index.addDocument(Bm25AddRequest.builder().text("Aster rollback guide").metadata(Map.of("tag", "ops")).build()));
      assertEquals(1L, index.addDocument(Bm25AddRequest.builder().text("Second guide").build()));
    }
  }

  @Test
  void cycleDetectorRecordEventReturnsRustsCycleCount() {
    try (var ish = new IshClient();
        var detector = new CycleDetector(ish, CycleDetectorCreateRequest.builder().maxRepeatedCalls(2L).windowSize(4L).build())) {
      for (long i = 1; i <= 2; i++) {
        var event = detector.recordEvent(CycleDetectorRecordEventRequest.builder().toolName("search").payloadJson("{\"q\":\"same\"}").build());
        assertEquals(i == 2, event.cycle());
        assertEquals(i, event.repeatedCalls());
      }
    }
  }
}
