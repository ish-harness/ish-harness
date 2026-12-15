package io.github.ishharness;

import com.fasterxml.jackson.core.JacksonException;
import com.fasterxml.jackson.core.json.JsonWriteFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.json.JsonMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.function.Function;
import java.util.stream.Collectors;
import java.util.stream.StreamSupport;

/** The one JSON codec of the SDK: compact UTF-8 text, unset members never sent, 64-bit integers exact, non-finite floats written as the bare tokens NaN, Infinity and -Infinity so that Rust refuses them. */
final class Json {
  private static final ObjectMapper MAPPER = new JsonMapper().configure(JsonWriteFeature.WRITE_NAN_AS_STRINGS.mappedFeature(), false);
  private static final JsonNodeFactory NODES = JsonNodeFactory.instance;

  private Json() {}

  static JsonNode parse(String text) {
    try {
      return MAPPER.readTree(text);
    } catch (JacksonException error) {
      throw IshException.invalid(error.getOriginalMessage());
    }
  }

  static String text(JsonNode node) {
    try {
      return MAPPER.writeValueAsString(node);
    } catch (JacksonException error) {
      throw IshException.invalid(error.getOriginalMessage());
    }
  }

  /** The data of a native answer: {"ok": true, "data"} is the data, anything else the typed error of its code. */
  static JsonNode open(String answer) {
    JsonNode envelope = Optional.ofNullable(answer).map(Json::parse).orElseGet(() -> failure("native call returned NULL"));
    if (envelope.path("ok").asBoolean(false)) {
      return envelope.has("data") ? envelope.get("data") : NullNode.getInstance();
    }
    throw IshException.fromEnvelope(envelope);
  }

  /** An error envelope with no code: the shape of an error that does not come from Rust. */
  static JsonNode failure(String message) {
    ObjectNode envelope = object();
    envelope.put("ok", false);
    envelope.put("error", message);
    return envelope;
  }

  static ObjectNode object() {
    return NODES.objectNode();
  }

  static JsonNode str(String value) {
    return NODES.textNode(value);
  }

  static JsonNode integer(Long value) {
    return NODES.numberNode(value);
  }

  static JsonNode real(Double value) {
    return NODES.numberNode(value);
  }

  static JsonNode bool(Boolean value) {
    return NODES.booleanNode(value);
  }

  static JsonNode same(JsonNode value) {
    return value;
  }

  /** A request value as JSON; no request is the empty request. */
  static <T> JsonNode enc(T value, Function<T, JsonNode> encoder) {
    return Optional.ofNullable(value).map(encoder).orElseGet(Json::object);
  }

  static <T> Function<List<T>, JsonNode> listOf(Function<T, JsonNode> encoder) {
    return list -> list.stream().map(encoder).collect(NODES::arrayNode, (array, node) -> array.add(node), (left, right) -> left.addAll(right));
  }

  static <T> Function<Map<String, T>, JsonNode> mapOf(Function<T, JsonNode> encoder) {
    return map -> {
      ObjectNode object = object();
      map.forEach((key, value) -> object.set(key, encoder.apply(value)));
      return object;
    };
  }

  static <T> void put(ObjectNode object, String key, T value, Function<T, JsonNode> encoder) {
    Optional.ofNullable(value).ifPresent(present -> object.set(key, encoder.apply(present)));
  }

  static <T> void putOpt(ObjectNode object, String key, Optional<T> value, Function<T, JsonNode> encoder) {
    Optional.ofNullable(value).flatMap(inner -> inner).ifPresent(present -> object.set(key, encoder.apply(present)));
  }

  /** A member that is required but may be null: absent is sent as null. */
  static <T> void putNullable(ObjectNode object, String key, Optional<T> value, Function<T, JsonNode> encoder) {
    object.set(key, Optional.ofNullable(value).flatMap(inner -> inner).map(encoder).orElse(NullNode.getInstance()));
  }

  static void putAll(ObjectNode object, Map<String, JsonNode> extra) {
    Optional.ofNullable(extra).ifPresent(members -> members.forEach((key, value) -> object.set(key, value)));
  }

  static Optional<JsonNode> field(JsonNode node, String key) {
    return Optional.ofNullable(node).map(object -> object.get(key)).filter(value -> !value.isNull());
  }

  static <T> Optional<T> opt(JsonNode node, String key, Function<JsonNode, T> decoder) {
    return field(node, key).map(decoder);
  }

  /** An open JSON member: present when sent, even when it is null (Rust keeps a sent null). */
  static Optional<JsonNode> optJson(JsonNode node, String key) {
    return Optional.ofNullable(node).map(object -> object.get(key));
  }

  static <T> T req(JsonNode node, String key, Function<JsonNode, T> decoder) {
    return decoder.apply(Optional.ofNullable(node.get(key)).orElseThrow(() -> IshException.invalid("missing field `" + key + "`")));
  }

  private static IshException mismatch(String expected, JsonNode node) {
    return IshException.invalid("invalid type: " + node.getNodeType().toString().toLowerCase(java.util.Locale.ROOT) + ", expected " + expected);
  }

  static String asString(JsonNode node) {
    return Optional.of(node).filter(JsonNode::isTextual).map(JsonNode::textValue).orElseThrow(() -> mismatch("a string", node));
  }

  static Long asLong(JsonNode node) {
    return Optional.of(node).filter(JsonNode::canConvertToLong).filter(JsonNode::isIntegralNumber).map(JsonNode::longValue).orElseThrow(() -> mismatch("an integer", node));
  }

  static Double asDouble(JsonNode node) {
    return Optional.of(node).filter(JsonNode::isNumber).map(JsonNode::doubleValue).orElseThrow(() -> mismatch("a number", node));
  }

  static Boolean asBool(JsonNode node) {
    return Optional.of(node).filter(JsonNode::isBoolean).map(JsonNode::booleanValue).orElseThrow(() -> mismatch("a boolean", node));
  }

  static JsonNode asJson(JsonNode node) {
    return node;
  }

  static <T> Function<JsonNode, List<T>> readList(Function<JsonNode, T> decoder) {
    return node -> StreamSupport.stream(Optional.of(node).filter(JsonNode::isArray).orElseThrow(() -> mismatch("a sequence", node)).spliterator(), false).map(decoder).toList();
  }

  static <T> Function<JsonNode, Map<String, T>> readMap(Function<JsonNode, T> decoder) {
    return node -> Optional.of(node).filter(JsonNode::isObject).orElseThrow(() -> mismatch("a map", node)).properties().stream().collect(Collectors.toMap(Map.Entry::getKey, entry -> decoder.apply(entry.getValue()), (first, second) -> second, LinkedHashMap::new));
  }

  /** The members of an object that a struct does not declare, kept as given. */
  static Map<String, JsonNode> extra(JsonNode node, Set<String> known) {
    return node.properties().stream().filter(entry -> !known.contains(entry.getKey())).collect(Collectors.toMap(Map.Entry::getKey, Map.Entry::getValue, (first, second) -> second, LinkedHashMap::new));
  }

  /** A union variant refuses a member it does not declare. */
  static void strict(JsonNode node, Set<String> known) {
    node.properties().forEach(entry -> refuse(known, entry.getKey()));
  }

  private static void refuse(Set<String> known, String key) {
    if (!known.contains(key)) {
      throw IshException.invalid("unknown field `" + key + "`");
    }
  }

  /** The first variant that decodes the value (the order the union lists them). */
  @SafeVarargs
  static <T> T firstOf(String union, JsonNode node, Function<JsonNode, ? extends T>... decoders) {
    for (Function<JsonNode, ? extends T> decoder : decoders) {
      try {
        return decoder.apply(node);
      } catch (IshException next) {
        // this variant does not match; the next one is tried
      }
    }
    throw IshException.invalid("data did not match any variant of untagged enum " + union);
  }

  /** A union value as JSON through the encoder of its variant. */
  static <T> JsonNode encodeUnion(Map<Class<?>, Function<Object, JsonNode>> encoders, T value) {
    return encoders.get(value.getClass()).apply(value);
  }
}
