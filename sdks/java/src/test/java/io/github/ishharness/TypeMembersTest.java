package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import java.io.IOException;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import org.junit.jupiter.api.Test;

/** Every declared member of every operation's request and response type, filled: the request keeps it on the wire, and a caller reads
 * the response's by its getter. The values are written by sdks/generator/targets/member_samples.py. */
class TypeMembersTest {
  private static final ObjectMapper MAPPER = new ObjectMapper();

  private final JsonNode types = read("generator/describe/api.json").path("types");
  private final List<String> problems = new ArrayList<>();

  private static JsonNode read(String path) {
    for (Path folder = Path.of("").toAbsolutePath(); folder != null; folder = folder.getParent()) {
      Path file = folder.resolve(path);
      if (Files.exists(file)) {
        try {
          return MAPPER.readTree(file.toFile());
        } catch (IOException error) {
          throw new java.io.UncheckedIOException(error);
        }
      }
    }
    throw new IllegalStateException("sdks/" + path);
  }

  private static Object codec(String type, String method, Object argument) throws ReflectiveOperationException {
    for (Method candidate : Class.forName("io.github.ishharness.internal." + type + "Codec").getDeclaredMethods()) {
      if (candidate.getName().equals(method) && candidate.getParameterCount() == 1) {
        candidate.setAccessible(true);
        return candidate.invoke(null, argument);
      }
    }
    throw new NoSuchMethodException(type + "Codec." + method);
  }

  @Test
  void everyRequestTypeKeepsEveryMember() {
    JsonNode samples = read("conformance/member_samples/requests.json");
    for (JsonNode sample : samples) {
      String type = sample.path("type").asText();
      try {
        JsonNode sent = (JsonNode) codec(type, "encode", codec(type, "decode", sample.path("value")));
        lost(sample.path("value"), io.github.ishharness.internal.Wire.folded(sent), type);
      } catch (ReflectiveOperationException error) {
        problems.add(type + ": " + (error instanceof InvocationTargetException thrown ? thrown.getCause() : error));
      }
    }
    assertTrue(samples.size() > 400 && problems.isEmpty(), () -> String.join("\n", problems));
  }

  @Test
  void everyResponseTypeShowsEveryMember() {
    JsonNode samples = read("conformance/member_samples/responses.json");
    for (JsonNode sample : samples) {
      String type = sample.path("type").asText();
      try {
        shown(type, sample.path("value"), codec(type, "decode", sample.path("value")), type);
      } catch (ReflectiveOperationException error) {
        problems.add(type + ": " + (error instanceof InvocationTargetException thrown ? thrown.getCause() : error));
      }
    }
    assertTrue(samples.size() > 400 && problems.isEmpty(), () -> String.join("\n", problems));
  }

  /** The members of `given` that `sent` does not have, and the plain values it changed. */
  private void lost(JsonNode given, JsonNode sent, String at) {
    if (given.isObject()) {
      for (Iterator<Map.Entry<String, JsonNode>> members = given.fields(); members.hasNext();) {
        Map.Entry<String, JsonNode> member = members.next();
        if (sent.has(member.getKey())) {
          lost(member.getValue(), sent.get(member.getKey()), at + "." + member.getKey());
        } else {
          problems.add(at + "." + member.getKey() + " is lost");
        }
      }
    } else if (given.isArray() && sent.isArray() && given.size() == sent.size()) {
      for (int index = 0; index < given.size(); index++) {
        lost(given.get(index), sent.get(index), at);
      }
    } else if (!same(given, sent)) {
      problems.add(at + " = " + sent);
    }
  }

  private static boolean same(JsonNode want, JsonNode got) {
    return want.isNumber() && got.isNumber() ? want.asDouble() == got.asDouble() : want.equals(got);
  }

  /** What a caller reads from `got` for the sample `want` of the described type `kind` (empty: no described type). */
  private void shown(String kind, JsonNode want, Object got, String at) throws ReflectiveOperationException {
    if (got instanceof Optional<?> optional) {
      got = optional.orElse(null);
    }
    if (got == null) {
      problems.add(at + " is not set");
      return;
    }
    JsonNode described = types.path(kind);
    if (described.path("kind").asText().equals("union")) {
      described = types.path(described.path("variants").get(0).asText());
    }
    // a map of a described type before the type itself: `kind` is then what its values are
    if (want.isObject() && got instanceof Map<?, ?> map && map.size() == want.size()) {
      for (Map.Entry<?, ?> entry : map.entrySet()) {
        shown(kind, want.path((String) entry.getKey()), entry.getValue(), at + "." + entry.getKey());
      }
    } else if (want.isObject() && !(got instanceof Map) && described.has("fields")) {
      for (Iterator<String> keys = want.fieldNames(); keys.hasNext();) {
        String key = keys.next();
        JsonNode field = null;
        for (JsonNode declared : described.path("fields")) {
          if (declared.path("key").asText().equals(key)) {
            field = declared;
          }
        }
        if (!field.path("shown").asBoolean(true)) {
          continue; // the SDK's class holds it; no caller reads it
        }
        String getter = "get" + field.path("name").asText().replace("_", "");
        Method read = null;
        for (Method candidate : got.getClass().getMethods()) {
          if (candidate.getDeclaringClass() != Object.class && candidate.getParameterCount() == 0 && candidate.getName().replace("_", "").equalsIgnoreCase(getter)) {
            read = candidate;
          }
        }
        if (read == null) {
          problems.add(at + "." + key + " has no getter");
          continue;
        }
        String of = field.path("type").path("name").asText(field.path("type").path("of").path("name").asText());
        shown(of, want.get(key), read.invoke(got), at + "." + key);
      }
    } else if (want.isArray() && got instanceof List<?> list && list.size() == want.size()) {
      for (int index = 0; index < list.size(); index++) {
        shown(kind, want.get(index), list.get(index), at);
      }
    } else {
      JsonNode written = got.getClass().getPackageName().equals("io.github.ishharness.types")
          ? (JsonNode) codec(got.getClass().getSimpleName(), "encode", got) : MAPPER.valueToTree(got);
      if (!same(want, io.github.ishharness.internal.Wire.folded(written))) {
        problems.add(at + " reads " + written + " for " + want);
      }
    }
  }
}
