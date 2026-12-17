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

/** The one JSON codec of the SDK: compact UTF-8 text, unset members never sent, 64-bit integers exact, non-finite floats written as the bare tokens NaN, Infinity and -Infinity and non-ASCII text (a lone surrogate included) written as \\u escapes, so that Rust refuses them. */
final class Json {
  private static final ObjectMapper MAPPER = new JsonMapper().configure(JsonWriteFeature.WRITE_NAN_AS_STRINGS.mappedFeature(), false).configure(JsonWriteFeature.ESCAPE_NON_ASCII.mappedFeature(), true);
  private static final JsonNodeFactory NODES = JsonNodeFactory.instance;

  private Json() {}

  static JsonNode parse(String text) {
    try {
      JsonNode node = MAPPER.readTree(text);
      if (node == null || node.isMissingNode()) {
        throw IshException.hostError("decode_failed", Map.of(), null);
      }
      return node;
    } catch (JacksonException error) {
      throw IshException.hostError("decode_failed", Map.of(), error);
    }
  }

  static String text(JsonNode node) {
    if (node == null) {
      return null;
    }
    try {
      return MAPPER.writeValueAsString(node);
    } catch (JacksonException error) {
      throw IshException.hostError("encode_failed", Map.of(), error);
    }
  }

  /** The data of a native answer, normalized by Rust: {"ok": true, "data"} is the data, anything else the typed error it carries. */
  static JsonNode readEnvelope(String answer) {
    return readEnvelope(Kernel.load(null), answer);
  }

  /** The data of a native answer, normalized through `library`. */
  static JsonNode readEnvelope(Native library, String answer) {
    JsonNode envelope = parseEnvelope(library.normalize(answer));
    if (envelope.get("ok").booleanValue()) {
      return envelope.has("data") ? envelope.get("data") : NullNode.getInstance();
    }
    throw IshException.fromEnvelope(envelope);
  }

  /** The JSON of a normalized answer: its text that does not parse is the catalogue's envelope_malformed. */
  private static JsonNode parseEnvelope(String answer) {
    try {
      JsonNode envelope = MAPPER.readTree(answer);
      return Optional.ofNullable(envelope).filter(node -> !node.isMissingNode()).orElseThrow(() -> IshException.hostError("envelope_malformed", Map.of(), null));
    } catch (JacksonException error) {
      throw IshException.hostError("envelope_malformed", Map.of(), error);
    }
  }

  /** The typed details of an error: Rust's answer to `ish_ffi_error_details`, absent when the code has none. */
  static Optional<JsonNode> readErrorDetails(String code, Map<String, JsonNode> details) {
    JsonNode answer = readEnvelope(Kernel.load(null).errorDetails(code, text(mapOf(Json::same).apply(details))));
    return field(answer, "details");
  }

  /** The text of a JSON value as a message shows it: a string without its quotes, anything else as JSON. */
  static String textOfJson(JsonNode value) {
    return value.isTextual() ? value.textValue() : text(value);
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

  /** A request value as JSON; no request stays no request (Rust reads it as the empty request). */
  static <T> JsonNode enc(T value, Function<T, JsonNode> encoder) {
    return value == null ? null : encoder.apply(value);
  }

  /** The request as the object a handle or a registered name is set on. */
  static ObjectNode body(JsonNode request) {
    return request == null ? object() : (ObjectNode) request;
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

  /** Sets a member that was given; a member that was not given is not sent. */
  static <T> void put(ObjectNode object, String key, T value, Function<T, JsonNode> encoder) {
    if (value != null) {
      object.set(key, encoder.apply(value));
    }
  }

  static void putAll(ObjectNode object, Map<String, JsonNode> extra) {
    if (extra != null) {
      extra.forEach(object::set);
    }
  }

  /** Sets a facade option's value on a layer when the facade has one. */
  static <O, T> void putFrom(ObjectNode object, String key, O options, Function<O, T> member, Function<T, JsonNode> encoder) {
    if (options != null) {
      put(object, key, member.apply(options), encoder);
    }
  }

  /** The handle a creating call answered. */
  static String handleOf(String answered) {
    if (answered == null) {
      throw IshException.hostError("no_handle", Map.of(), null);
    }
    return answered;
  }

  static Optional<JsonNode> field(JsonNode node, String key) {
    return Optional.ofNullable(node).map(object -> object.get(key)).filter(value -> !value.isNull());
  }

  /** An optional member: null when absent or null. */
  static <T> T get(JsonNode node, String key, Function<JsonNode, T> decoder) {
    return field(node, key).map(decoder).orElse(null);
  }

  /** An open JSON member: null when absent or null, like every other member. */
  static JsonNode getJson(JsonNode node, String key) {
    return field(node, key).orElse(null);
  }

  private static IshException mismatch(String expected, JsonNode node) {
    return IshException.hostError("decode_failed", Map.of(), null);
  }

  static String asString(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isTextual).map(JsonNode::textValue).orElseThrow(() -> mismatch("a string", node));
  }

  static Long asLong(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::canConvertToLong).filter(JsonNode::isIntegralNumber).map(JsonNode::longValue).orElseThrow(() -> mismatch("an integer", node));
  }

  static Double asDouble(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isNumber).map(JsonNode::doubleValue).orElseThrow(() -> mismatch("a number", node));
  }

  static Boolean asBool(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isBoolean).map(JsonNode::booleanValue).orElseThrow(() -> mismatch("a boolean", node));
  }

  static JsonNode asObject(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isObject).orElseThrow(() -> mismatch("an object", node));
  }

  static JsonNode asJson(JsonNode node) {
    return node;
  }

  static <T> Function<JsonNode, List<T>> readList(Function<JsonNode, T> decoder) {
    return node -> StreamSupport.stream(Optional.ofNullable(node).filter(JsonNode::isArray).orElseThrow(() -> mismatch("a sequence", node)).spliterator(), false).map(decoder).toList();
  }

  static <T> Function<JsonNode, Map<String, T>> readMap(Function<JsonNode, T> decoder) {
    return node -> Optional.ofNullable(node).filter(JsonNode::isObject).orElseThrow(() -> mismatch("a map", node)).properties().stream().collect(Collectors.toMap(Map.Entry::getKey, entry -> decoder.apply(entry.getValue()), (first, second) -> second, LinkedHashMap::new));
  }

  /** The members of an object that a struct does not declare, kept as given. */
  static Map<String, JsonNode> extra(JsonNode node, Set<String> known) {
    return node.properties().stream().filter(entry -> !known.contains(entry.getKey())).collect(Collectors.toMap(Map.Entry::getKey, Map.Entry::getValue, (first, second) -> second, LinkedHashMap::new));
  }

  /** A union value from JSON: Rust names the variant (`ish_ffi_union_variant`), the table of the union decodes it; a name the table lacks is the catalogue's decode_failed. */
  static <T> T decodeRustVariant(String union, Map<String, Function<JsonNode, T>> decoders, JsonNode node) {
    String variant = readEnvelope(Kernel.load(null).unionVariant(union, text(node))).path("variant").textValue();
    return Optional.ofNullable(variant).map(decoders::get).orElseThrow(() -> IshException.hostError("decode_failed", Map.of(), null)).apply(node);
  }

  /** The milliseconds a wait for `timeout` seconds lasts, as Rust decides (`ish_ffi_union_variant("WaitTimeout", ..)`); an invalid timeout is its invalid_argument error. */
  static long waitMilliseconds(Double timeout) {
    return readEnvelope(Kernel.load(null).unionVariant("WaitTimeout", text(real(timeout)))).path("milliseconds").longValue();
  }

  /** A union value as JSON through the encoder of its variant. */
  static <T> JsonNode encodeUnion(Map<Class<?>, Function<Object, JsonNode>> encoders, T value) {
    return encoders.get(value.getClass()).apply(value);
  }
}
