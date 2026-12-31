package io.github.ishharness.conformance;

import io.github.ishharness.internal.Wire;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.Map;

/** An `agent.run` step goes the way Python's runner sends it. Python's Agent takes the options it has, whatever their values, and every
 * other payload is written to Rust itself; a typed SDK takes an option only when its value has the member's type. On the wire the two are
 * one, so a payload that is not surely held by the typed request is written as it is. */
final class AsRun {
  private AsRun() {}

  private static JsonNode types() {
    return Host.Api.DESCRIPTION.get("types");
  }

  /** The type of the member Python's Agent takes as the run option of this wire key, else null. */
  private static JsonNode option(String key) {
    if (List.of("tools", "workflows", "host_subagents", "host_persistence", "user_prompt").contains(key)) {
      return null;
    }
    for (JsonNode field : types().get("AgentRunRequest").get("fields")) {
      if (key.equals(field.path("key").textValue())) {
        return field.get("type");
      }
    }
    return null;
  }

  /** Python's truth of a JSON value. */
  static boolean truthy(JsonNode value) {
    if (value == null || value.isNull()) {
      return false;
    }
    if (value.isBoolean()) {
      return value.booleanValue();
    }
    if (value.isNumber()) {
      return value.doubleValue() != 0;
    }
    if (value.isTextual()) {
      return !value.textValue().isEmpty();
    }
    return !value.isContainerNode() || value.size() > 0;
  }

  /** Whether Python's Agent takes the run: the prompt is text, every other member is an option, and there is no descriptor. */
  static boolean expressible(JsonNode payload) {
    for (Iterator<Map.Entry<String, JsonNode>> members = payload.fields(); members.hasNext(); ) {
      Map.Entry<String, JsonNode> member = members.next();
      switch (member.getKey()) {
        case "user_prompt" -> {
          if (!member.getValue().isTextual()) {
            return false;
          }
        }
        case "tools", "workflows" -> {
          if (truthy(member.getValue())) {
            return false;
          }
        }
        default -> {
          if (option(member.getKey()) == null) {
            return false;
          }
        }
      }
    }
    return true;
  }

  /** The members of an expressible run that are set: Python's Agent leaves a null option unset. */
  static ObjectNode members(JsonNode payload) {
    ObjectNode members = payload.deepCopy();
    members.remove(List.of("tools", "workflows"));
    for (Iterator<JsonNode> values = members.elements(); values.hasNext(); ) {
      if (values.next().isNull()) {
        values.remove();
      }
    }
    return members;
  }

  /** Whether the typed request surely holds the payload. */
  static boolean held(JsonNode payload) {
    if (!payload.isObject() || !expressible(payload)) {
      return false;
    }
    for (Iterator<Map.Entry<String, JsonNode>> members = members(payload).fields(); members.hasNext(); ) {
      Map.Entry<String, JsonNode> member = members.next();
      if (!member.getKey().equals("user_prompt") && !fits(option(member.getKey()), member.getValue())) {
        return false;
      }
    }
    return true;
  }

  private static boolean all(JsonNode kind, JsonNode values) {
    for (JsonNode value : values) {
      if (!fits(kind, value)) {
        return false;
      }
    }
    return true;
  }

  private static boolean fits(JsonNode kind, JsonNode value) {
    // A typed SDK may leave an empty text or list out.
    if (value.isArray() && value.isEmpty() || value.isTextual() && value.textValue().isEmpty()) {
      return false;
    }
    return switch (kind.get("k").asText()) {
      case "json" -> true;
      case "string", "class" -> value.isTextual();
      case "boolean" -> value.isBoolean();
      case "integer" -> value.isIntegralNumber() && value.canConvertToLong() && value.longValue() >= 0;
      case "number" -> value.isNumber();
      case "json_object" -> value.isObject();
      case "list" -> value.isArray() && all(kind.get("of"), value);
      case "map" -> value.isObject() && all(kind.get("of"), value);
      case "type" -> fitsType(kind.get("name").asText(), value);
      default -> false;
    };
  }

  private static boolean fitsType(String name, JsonNode value) {
    JsonNode described = types().get(name);
    if (value.isTextual()) {
      for (JsonNode one : described.path("values")) {
        if (one.path("value").equals(value)) {
          return true;
        }
      }
      return described.hasNonNull("string_shorthand");
    }
    if (!value.isObject()) {
      return false;
    }
    if (described.path("kind").asText().equals("union")) {
      for (JsonNode variant : described.get("variants")) {
        JsonNode guard = described.path("guards").path(variant.asText());
        boolean matches = guard.size() > 0;
        for (Iterator<Map.Entry<String, JsonNode>> tags = guard.fields(); tags.hasNext(); ) {
          Map.Entry<String, JsonNode> tag = tags.next();
          boolean wanted = false;
          for (JsonNode one : tag.getValue()) {
            wanted |= one.equals(value.get(tag.getKey()));
          }
          matches &= wanted;
        }
        if (matches) {
          return fitsType(variant.asText(), value);
        }
      }
      return false;
    }
    if (!described.path("kind").asText().equals("struct")) {
      return false;
    }
    int known = 0;
    for (JsonNode field : described.get("fields")) {
      JsonNode member = value.get(field.path("key").asText());
      if (member == null) {
        if (field.path("required").asBoolean()) {
          return false;
        }
      } else if (member.isNull() || !fits(field.get("type"), member)) {
        return false;
      } else {
        known++;
      }
    }
    return known == value.size();
  }

  /** What Python's runner makes primitives of: the members of `payload.get(name) or []`, which of a text are its characters and of an
   * object its names; Python cannot walk a number or `true`, and its runner stops there. */
  static List<JsonNode> descriptors(JsonNode held) {
    List<JsonNode> items = new ArrayList<>();
    if (!truthy(held)) {
      return items;
    }
    if (held.isArray()) {
      held.forEach(items::add);
    } else if (held.isTextual()) {
      held.textValue().codePoints().forEach(one -> items.add(Wire.object().textNode(Character.toString(one))));
    } else if (held.isObject()) {
      held.fieldNames().forEachRemaining(name -> items.add(Wire.object().textNode(name)));
    } else {
      throw new IllegalStateException("the descriptors of a run are no list");
    }
    return items;
  }
}
