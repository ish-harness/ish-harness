package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;

/** Builds Rust-evaluated workflow predicates with the canonical wire shape. */
public final class WorkflowCondition {
  private WorkflowCondition() {}
  private static ObjectNode compare(String op, String path, JsonNode value) {
    ObjectNode result = IshClient.JSON.createObjectNode().put("op", op).put("path", path);
    if (value != null) result.set("value", value.deepCopy());
    return result;
  }
  private static JsonNode value(Object value) { return IshClient.JSON.valueToTree(value); }
  public static ObjectNode eq(String path, Object value) { return compare("eq", path, value(value)); }
  public static ObjectNode ne(String path, Object value) { return compare("ne", path, value(value)); }
  public static ObjectNode gt(String path, Object value) { return compare("gt", path, value(value)); }
  public static ObjectNode gte(String path, Object value) { return compare("gte", path, value(value)); }
  public static ObjectNode lt(String path, Object value) { return compare("lt", path, value(value)); }
  public static ObjectNode lte(String path, Object value) { return compare("lte", path, value(value)); }
  public static ObjectNode contains(String path, Object value) { return compare("contains", path, value(value)); }
  public static ObjectNode in(String path, Object values) { return compare("in", path, value(values)); }
  public static ObjectNode notIn(String path, Object values) { return compare("not_in", path, value(values)); }
  public static ObjectNode startsWith(String path, Object value) { return compare("starts_with", path, value(value)); }
  public static ObjectNode exists(String path) { return compare("exists", path, null); }
  public static ObjectNode isEmpty(String path) { return compare("is_empty", path, null); }
  public static ObjectNode all(JsonNode... conditions) { return combine("all", conditions); }
  public static ObjectNode any(JsonNode... conditions) { return combine("any", conditions); }
  public static ObjectNode not(JsonNode condition) {
    ObjectNode result = IshClient.JSON.createObjectNode();
    return result.set("not", condition.deepCopy());
  }
  private static ObjectNode combine(String key, JsonNode... conditions) {
    ObjectNode result = IshClient.JSON.createObjectNode(); ArrayNode array = result.putArray(key);
    for (JsonNode condition : conditions) array.add(condition.deepCopy());
    return result;
  }
}
