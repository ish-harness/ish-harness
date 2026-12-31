package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import io.github.ishharness.errors.ApprovalRequiredError;
import io.github.ishharness.errors.BudgetExceededDetails;
import io.github.ishharness.errors.BudgetExceededError;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.HostErrors;
import io.github.ishharness.internal.Wire;
import io.github.ishharness.types.ModelResponse;
import io.github.ishharness.types.ToolCall;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.TreeMap;
import org.junit.jupiter.api.Test;

/** The one table of typed and raw error details (sdks/generator/details_cases.json), read by every SDK. */
class ErrorDetailsTableTest {
  private static final String LANGUAGE = "java";

  private static JsonNode cases() {
    try {
      return new ObjectMapper().readTree(Path.of("..", "generator", "details_cases.json").toFile());
    } catch (IOException unread) {
      throw new UncheckedIOException(unread);
    }
  }

  /** The rows of a section this language can write, with its accepted differences in place of the row's values. */
  private static List<Map<String, JsonNode>> rows(String section) {
    List<Map<String, JsonNode>> rows = new ArrayList<>();
    for (JsonNode element : cases().get(section)) {
      boolean written = !element.has("only");
      for (JsonNode language : element.path("only")) written |= language.asText().equals(LANGUAGE);
      if (!written) continue;
      Map<String, JsonNode> row = new LinkedHashMap<>();
      element.fields().forEachRemaining(m -> row.put(m.getKey(), m.getValue()));
      element.path("differs").path(LANGUAGE).fields().forEachRemaining(m -> row.put(m.getKey(), m.getValue()));
      rows.add(row);
    }
    return rows;
  }

  /** A value of the table: its marks are the values they stand for, numbers compare by value. */
  private static Object value(Object given) {
    if (!(given instanceof JsonNode node)) return given instanceof Number number ? (Object) number.doubleValue() : given;
    if (node.has("$")) return node.get("$").asText().equals("nan") ? (Object) Double.NaN : "\ud800";
    if (node.isNumber()) return node.doubleValue();
    if (node.isTextual()) return node.textValue();
    if (node.isBoolean()) return node.booleanValue();
    if (node.isNull()) return null;
    Map<String, Object> members = new TreeMap<>();
    node.fields().forEachRemaining(m -> members.put(m.getKey(), value(m.getValue())));
    return members;
  }

  private static void same(String name, Object expected, Object actual) {
    assertEquals(String.valueOf(value(expected)), String.valueOf(value(actual)), name);
  }

  private static Object raw(IshError error) {
    Map<String, Object> members = new TreeMap<>();
    try {
      error.getRawDetails().forEach((name, member) -> {
        if (!name.startsWith("callback_") && !name.equals("message")) members.put(name, value(member));
      });
    } catch (IshError refused) {
      return new TreeMap<>(Map.of("refused", refused.getCode()));
    }
    return members;
  }

  /** The typed record by its wire names, unset members left out; null when there is none. */
  private static Object typed(IshError error) {
    try {
      Object record = error.getClass().getMethod("getDetails").invoke(error);
      if (record == null) return null;
      Map<String, Object> members = new TreeMap<>();
      for (Method getter : record.getClass().getMethods()) {
        if (!getter.getName().startsWith("get") || getter.getParameterCount() > 0 || getter.getDeclaringClass() == Object.class) continue;
        Object member = getter.invoke(record);
        if (getter.getName().equals("getTotalTokens") && member != null && !(member instanceof Long)) member = "not an integer";
        if (member != null) members.put(getter.getName().substring(3).replaceAll("(?<!^)(?=[A-Z])", "_").toLowerCase(java.util.Locale.ROOT), value(member));
      }
      return members;
    } catch (ReflectiveOperationException unread) {
      throw new AssertionError(unread);
    }
  }

  private static BudgetExceededDetails record(JsonNode members) {
    @SuppressWarnings("unchecked")
    Map<String, Object> given = (Map<String, Object>) value(members);
    return new BudgetExceededDetails().withKind((String) given.get("kind")).withReason((String) given.get("reason"))
        .withTotalTokens(given.get("total_tokens") instanceof Double tokens ? (Long) tokens.longValue() : null)
        .withTotalCostUsd((Double) given.get("total_cost_usd"));
  }

  private static Object expectedRaw(Map<String, JsonNode> row) {
    JsonNode refused = row.get("refused");
    return refused != null && refused.isTextual() ? new TreeMap<>(Map.of("refused", refused.asText())) : row.get("raw");
  }

  /** With no library the record of the caller is still its details, and reading it as raw details raises the loader's error. */
  public static void main(String[] args) {
    for (var row : rows("caller")) {
      String name = row.get("name").asText();
      var error = new BudgetExceededError("spent", record(row.get("record")));
      same("no library, raw, " + name, new TreeMap<>(Map.of("refused", cases().get("no_library").get("raw_error").asText())), raw(error));
      same("no library, typed, " + name, row.get("typed"), typed(error));
    }
    for (var row : rows("loader")) {
      String name = row.get("name").asText();
      Map<String, JsonNode> members = new LinkedHashMap<>();
      row.get("members").fields().forEachRemaining(m -> members.put(m.getKey(), m.getValue()));
      IshError error = HostErrors.raise(row.get("code").asText(), members, null);
      same("loader raw, " + name, row.get("raw"), raw(error));
      same("loader typed, " + name, row.get("typed"), typed(error));
    }
    System.out.print("done");
  }

  private static <E extends IshError> E raisedInATool(IshError raised, Class<E> kind) {
    Tool tool = new Tool("echo", "Echo", "", (arguments, cancel) -> {
      throw raised;
    });
    Agent agent = new Agent().withTools(List.of(tool)).withToolErrors("raise").withModelHandler((request, sink) -> new ModelResponse()
        .withToolCalls(List.of(new ToolCall().withId("c").withName("echo").withArguments(Wire.object()))));
    try {
      agent.run("x");
    } catch (IshError error) {
      return kind.cast(error);
    }
    throw new AssertionError("the tool's error did not arrive");
  }

  /** The nested records of what a tool reports are Rust's: a whole float is the integer and an unknown member is dropped. */
  @Test
  void aRecordAToolReportsFollowsTheTable() throws IOException {
    ObjectMapper mapper = new ObjectMapper();
    for (var row : rows("report")) {
      Map<String, JsonNode> details = new LinkedHashMap<>();
      mapper.readTree(row.get("sent").asText()).fields().forEachRemaining(m -> details.put(m.getKey(), m.getValue()));
      var raised = new IshError("spent", Optional.of(row.get("code").asText()), details);
      var arrived = raisedInATool(raised, ApprovalRequiredError.class);
      // nodes of one mapper: an integer and a whole float are not equal
      assertEquals(row.get("spent"), mapper.readTree(arrived.getRawDetails().get("spent").toString()), row.get("name").asText());
    }
  }

  @Test
  void rawAndTypedDetailsFollowTheTable() throws Exception {
    for (var row : rows("rust")) {
      String name = row.get("name").asText();
      try {
        Wire.readEnvelope("{\"ok\":false,\"error\":\"x\",\"code\":\"budget_exceeded\",\"details\":" + row.get("sent").asText() + "}");
        throw new AssertionError("Rust, " + name + ": no error");
      } catch (BudgetExceededError error) {
        same("raw, " + name, row.get("raw"), raw(error));
        same("typed, " + name, row.get("typed"), typed(error));
      } catch (IshError other) {
        same("error, " + name, row.get("error"), other.getCode());
      }
    }
    for (var row : rows("caller")) {
      String name = row.get("name").asText();
      BudgetExceededDetails record = record(row.get("record"));
      var made = new BudgetExceededError("spent", record);
      same("raw, " + name, expectedRaw(row), raw(made));
      same("typed, " + name, row.get("typed"), typed(made));
      var arrived = raisedInATool(new BudgetExceededError("spent", record), BudgetExceededError.class);
      same("raised raw, " + name, row.get("raised_raw"), raw(arrived));
      same("raised typed, " + name, row.get("raised_typed"), typed(arrived));
    }
    ProcessBuilder builder = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(), "--enable-native-access=ALL-UNNAMED",
        "-XX:TieredStopAtLevel=1", "-cp", System.getProperty("java.class.path"), ErrorDetailsTableTest.class.getName()).redirectError(ProcessBuilder.Redirect.INHERIT);
    builder.environment().put("ISH_NATIVE_LIBRARY", "/nonexistent/ish");
    Process process = builder.start();
    assertEquals("done", new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8), "the rows with no library");
    assertEquals(0, process.waitFor());
  }
}
