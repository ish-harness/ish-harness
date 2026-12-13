package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionStage;
import org.junit.jupiter.api.Test;

/** HostModelProvider.of and ofAsync serve a message-based model; a streaming request gives it the ModelChunks whose chunks
 * become the run's token events. */
class HostModelProviderTest {
  static final class Streaming implements ModelProvider, AsyncModelProvider {
    final List<Boolean> streamed = new ArrayList<>();

    @Override
    public ModelResponse generate(List<ChatMessage> messages, List<Map<String, Object>> tools, ModelChunks chunks,
        IshClient.CancellationToken cancellation) {
      streamed.add(chunks != null);
      if (chunks != null) {
        chunks.send("he");
        chunks.send("llo");
      }
      return ModelResponse.builder().content("hello").build();
    }

    @Override
    public CompletionStage<ModelResponse> generateAsync(List<ChatMessage> messages, List<Map<String, Object>> tools,
        ModelChunks chunks, IshClient.CancellationToken cancellation) {
      return CompletableFuture.supplyAsync(() -> generate(messages, tools, chunks, cancellation));
    }
  }

  private static String tokens(Iterable<StreamEvent> events) {
    StringBuilder text = new StringBuilder();
    for (StreamEvent event : events) if ("token".equals(event.eventType())) text.append(event.data().isTextual() ? event.data().asText() : event.data().toString());
    return text.toString();
  }

  @Test
  void ofAndOfAsyncStreamTheModelsChunks() throws Exception {
    try (IshClient client = new IshClient()) {
      Streaming blocking = new Streaming();
      List<StreamEvent> events = new ArrayList<>();
      try (IshClient.AgentStream stream = client.stream(new IshClient.AgentRequest("hi").modelProvider(HostModelProvider.of(blocking)))) {
        stream.forEach(events::add);
      }
      assertTrue(tokens(events).contains("llo"), tokens(events));

      Streaming asynchronous = new Streaming();
      List<StreamEvent> asyncEvents = new ArrayList<>();
      try (AsyncAgentStream stream = client.streamAsync(new IshClient.AgentRequest("hi").modelProvider(HostModelProvider.ofAsync(asynchronous)))) {
        for (Optional<StreamEvent> item = stream.next().get(); item.isPresent(); item = stream.next().get()) asyncEvents.add(item.get());
      }
      assertTrue(tokens(asyncEvents).contains("llo"), tokens(asyncEvents));

      assertEquals("hello", client.run(new IshClient.AgentRequest("hi").modelProvider(HostModelProvider.of(blocking))).path("content").asText());
      assertEquals(List.of(true, false), blocking.streamed);
      assertEquals(List.of(true), asynchronous.streamed);
    }
  }
}
