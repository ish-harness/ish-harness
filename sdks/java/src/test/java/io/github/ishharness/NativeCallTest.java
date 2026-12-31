package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;

import io.github.ishharness.internal.ChatMessageCodec;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.types.*;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;
import java.util.stream.IntStream;
import org.junit.jupiter.api.Test;

/** The number of native calls a request or an answer takes does not grow with the number of values in it. */
class NativeCallTest {
  /** The child's part, with no handle whose release could come at any time: a request of typed and free values, an answer of many records, and that answer written back. */
  public static void main(String[] arguments) {
    int values = Integer.parseInt(arguments[0]);
    List<Object> held = new ArrayList<>();
    for (int index = 0; index < values; index++) {
      String text = "value " + index;
      held.add(List.of(text, index + 0.5, Map.of(text, true), new A2aMessageInput().withSender(text).withRecipient("b").withPayload(index).withTimestamp(1.5)));
    }
    Wire.text(Wire.fromPlain(Map.of("key", "k", "value", held)));
    String parts = IntStream.range(0, values)
        .mapToObj(index -> "{\"type\":\"text\",\"text\":\"" + index + "\",\"future\":null},{\"type\":\"image\",\"media_type\":\"a/b\",\"data\":\"AA==\"}")
        .collect(Collectors.joining(","));
    ChatMessage message = ChatMessageCodec.decode(Wire.parse("{\"role\":\"user\",\"content\":[" + parts + "]}"));
    assertEquals(2 * values, message.getContent().size());
    Wire.text(ChatMessageCodec.encode(message));
  }

  @Test
  void aRequestAndItsAnswerTakeTheSameNativeCallsWhateverTheirSize() throws Exception {
    assertEquals(calls(2), calls(5000));
  }

  private static int calls(int values) throws Exception {
    Path trace = Files.createTempFile("ish-union-calls", ".log");
    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-Duser.home=" + System.getProperty("user.home"), "-cp", System.getProperty("java.class.path"), NativeCallTest.class.getName(), Integer.toString(values)).inheritIO();
    builder.environment().put("ISH_ABI_UNION_TRACE_FILE", trace.toString());
    assertEquals(0, builder.start().waitFor(), "the child with " + values + " values failed");
    int calls = Files.readAllLines(trace).size();
    Files.delete(trace);
    return calls;
  }
}
