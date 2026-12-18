package io.github.ishharness.internal;

import com.fasterxml.jackson.core.JacksonException;
import com.fasterxml.jackson.core.json.JsonWriteFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.json.JsonMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import io.github.ishharness.errors.IshError;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.function.Function;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import java.util.stream.StreamSupport;

/** The one JSON codec of the SDK: compact UTF-8 text, unset members never sent, 64-bit integers exact, non-finite floats written as the bare tokens NaN, Infinity and -Infinity and non-ASCII text (a lone surrogate included) written as \\u escapes, so that Rust refuses them. */
public final class Wire {
  private static final ObjectMapper MAPPER = new JsonMapper().configure(JsonWriteFeature.WRITE_NAN_AS_STRINGS.mappedFeature(), false).configure(JsonWriteFeature.ESCAPE_NON_ASCII.mappedFeature(), true);
  private static final JsonNodeFactory NODES = JsonNodeFactory.instance;

  private Wire() {}

  public static JsonNode parse(String text) {
    try {
      JsonNode node = MAPPER.readTree(text);
      if (node == null || node.isMissingNode()) {
        throw HostErrors.raise("decode_failed", Map.of(), null);
      }
      return node;
    } catch (JacksonException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
    }
  }

  public static String text(JsonNode node) {
    if (node == null) {
      return null;
    }
    try {
      return MAPPER.writeValueAsString(node);
    } catch (JacksonException error) {
      throw HostErrors.raise("encode_failed", Map.of(), error);
    }
  }

  /** The data of a native answer, normalized by Rust: {"ok": true, "data"} is the data, anything else the typed error it carries. */
  public static JsonNode readEnvelope(String answer) {
    return readEnvelope(Kernel.load(), answer);
  }

  /** The data of a native answer, normalized through `library`. */
  public static JsonNode readEnvelope(Native library, String answer) {
    JsonNode envelope = parseEnvelope(library.normalize(answer));
    if (envelope.get("ok").booleanValue()) {
      return envelope.has("data") ? envelope.get("data") : NullNode.getInstance();
    }
    throw Errors.fromEnvelope(envelope);
  }

  /** The JSON of a normalized answer: its text that does not parse is the catalogue's envelope_malformed. */
  private static JsonNode parseEnvelope(String answer) {
    try {
      JsonNode envelope = MAPPER.readTree(answer);
      return Optional.ofNullable(envelope).filter(node -> !node.isMissingNode()).orElseThrow(() -> HostErrors.raise("envelope_malformed", Map.of(), null));
    } catch (JacksonException error) {
      throw HostErrors.raise("envelope_malformed", Map.of(), error);
    }
  }

  /** The typed details of an error: Rust's answer to `ish_ffi_error_details`, absent when the code has none. */
  public static Optional<JsonNode> readErrorDetails(String code, Map<String, JsonNode> details) {
    JsonNode answer = readEnvelope(Kernel.load().errorDetails(code, text(mapOf(Wire::same).apply(details))));
    return field(answer, "details");
  }

  /** The text of a JSON value as a message shows it: a string without its quotes, anything else as JSON. */
  public static String textOfJson(JsonNode value) {
    return value.isTextual() ? value.textValue() : text(value);
  }

  public static ObjectNode object() {
    return NODES.objectNode();
  }

  public static JsonNode str(String value) {
    return NODES.textNode(value);
  }

  public static JsonNode integer(Long value) {
    return NODES.numberNode(value);
  }

  public static JsonNode real(Double value) {
    return NODES.numberNode(value);
  }

  public static JsonNode bool(Boolean value) {
    return NODES.booleanNode(value);
  }

  public static JsonNode same(JsonNode value) {
    return value;
  }

  /** A request value as JSON; no request stays no request (Rust reads it as the empty request). */
  public static <T> JsonNode enc(T value, Function<T, JsonNode> encoder) {
    return value == null ? null : encoder.apply(value);
  }

  /** The request as the object a handle or a registered name is set on. */
  public static ObjectNode body(JsonNode request) {
    return request == null ? object() : (ObjectNode) request;
  }

  public static <T> Function<List<T>, JsonNode> listOf(Function<T, JsonNode> encoder) {
    return list -> list.stream().map(encoder).collect(NODES::arrayNode, (array, node) -> array.add(node), (left, right) -> left.addAll(right));
  }

  public static <T> Function<Map<String, T>, JsonNode> mapOf(Function<T, JsonNode> encoder) {
    return map -> {
      ObjectNode object = object();
      map.forEach((key, value) -> object.set(key, encoder.apply(value)));
      return object;
    };
  }

  /** Sets a member that was given; a member that was not given is not sent. */
  public static <T> void put(ObjectNode object, String key, T value, Function<T, JsonNode> encoder) {
    if (value != null) {
      object.set(key, encoder.apply(value));
    }
  }

  /** Sets a member of a class (a carried member) when the request did not set it and the class has a value for it. */
  public static <T> void putIfAbsent(ObjectNode object, String key, T value, Function<T, JsonNode> encoder) {
    if (value != null && !object.has(key)) {
      object.set(key, encoder.apply(value));
    }
  }

  /** A copy of `base` whose members are replaced by those of `over` (null: none). */
  public static ObjectNode merge(ObjectNode base, ObjectNode over) {
    ObjectNode merged = base.deepCopy();
    if (over != null) {
      merged.setAll(over);
    }
    return merged;
  }

  // What lives beside a decoded value, keyed by identity, so no generated class gains a member for it: the members that arrived as explicit
  // null (an optional member keeps three states: absent, null, set) and the members the SDK fills itself (handles). A codec records them on
  // decode and writes them back on encode while the member stays unset.
  private static final class Beside {
    final Set<String> nulls = new java.util.LinkedHashSet<>();
    final Map<String, JsonNode> kept = new LinkedHashMap<>();
  }

  private static final Map<Integer, List<java.util.AbstractMap.SimpleEntry<java.lang.ref.WeakReference<Object>, Beside>>> ASIDE = new java.util.HashMap<>();

  private static Beside beside(Object value) {
    ASIDE.values().forEach(list -> list.removeIf(entry -> entry.getKey().get() == null));
    List<java.util.AbstractMap.SimpleEntry<java.lang.ref.WeakReference<Object>, Beside>> list = ASIDE.computeIfAbsent(System.identityHashCode(value), id -> new java.util.ArrayList<>());
    Beside present = list.stream().filter(entry -> entry.getKey().get() == value).map(java.util.AbstractMap.SimpleEntry::getValue).findFirst().orElse(null);
    Beside made = present == null ? new Beside() : present;
    Optional.ofNullable(present).ifPresentOrElse(known -> { }, () -> list.add(new java.util.AbstractMap.SimpleEntry<>(new java.lang.ref.WeakReference<>(value), made)));
    return made;
  }

  private static Stream<Beside> found(Object value) {
    return Optional.ofNullable(ASIDE.get(System.identityHashCode(value))).stream().flatMap(List::stream).filter(entry -> entry.getKey().get() == value).map(java.util.AbstractMap.SimpleEntry::getValue);
  }

  /** Records the members of `value` that `object` carried as explicit null. */
  public static void recordNulls(Object value, JsonNode object, Set<String> known) {
    synchronized (ASIDE) {
      object.fields().forEachRemaining(entry -> Optional.of(entry).filter(e -> e.getValue().isNull() && known.contains(e.getKey())).ifPresent(e -> beside(value).nulls.add(e.getKey())));
    }
  }

  /** Writes back, as null, the members `value` was decoded with as explicit null and that the object does not carry (they are still unset). */
  public static void writeNulls(Object value, ObjectNode object) {
    synchronized (ASIDE) {
      found(value).forEach(aside -> aside.nulls.stream().filter(key -> !object.has(key)).forEach(object::putNull));
    }
  }

  /** Keeps a member the SDK fills (a handle) beside the value it was decoded into: it is not a member of the type, and it is sent back as it came. */
  public static void keep(Object value, String key, JsonNode member) {
    Optional.ofNullable(member).ifPresent(given -> {
      synchronized (ASIDE) {
        beside(value).kept.put(key, given);
      }
    });
  }

  /** Writes a kept member back into the object the value is sent as. */
  public static void writeKept(Object value, ObjectNode object, String key) {
    synchronized (ASIDE) {
      found(value).forEach(aside -> Optional.ofNullable(aside.kept.get(key)).ifPresent(given -> object.set(key, given)));
    }
  }

  /** Sets a member under the object `parent` (made on first use) when the value is set. */
  public static <T> void putIn(ObjectNode object, String parent, String key, T value, Function<T, JsonNode> encoder) {
    if (value != null) {
      object.withObjectProperty(parent).set(key, encoder.apply(value));
    }
  }

  public static void putAll(ObjectNode object, Map<String, JsonNode> extra) {
    if (extra != null) {
      extra.forEach(object::set);
    }
  }

  /** Sets a facade option's value on a layer when the facade has one. */
  public static <O, T> void putFrom(ObjectNode object, String key, O options, Function<O, T> member, Function<T, JsonNode> encoder) {
    if (options != null) {
      put(object, key, member.apply(options), encoder);
    }
  }

  /** The handle id an object passes to Rust as a member's value (the object creates its handle first when it has none). */
  public static JsonNode handle(HandleOwner owner) {
    return NODES.textNode(owner.handleId());
  }

  /** The decoder of a handle member: the class over the id, borrowed (the object that owns the handle releases it). */
  public static <T> Function<JsonNode, T> borrow(Class<T> type) {
    return node -> {
      try {
        java.lang.reflect.Method borrow = type.getDeclaredMethod("borrow", String.class);
        borrow.setAccessible(true);
        return type.cast(borrow.invoke(null, asString(node)));
      } catch (ReflectiveOperationException error) {
        throw HostErrors.raise("decode_failed", Map.of(), error);
      }
    };
  }

  /** The handle a creating call answered. */
  public static String handleOf(String answered) {
    if (answered == null) {
      throw HostErrors.raise("no_handle", Map.of(), null);
    }
    return answered;
  }

  public static Optional<JsonNode> field(JsonNode node, String key) {
    return Optional.ofNullable(node).map(object -> object.get(key)).filter(value -> !value.isNull());
  }

  /** An optional member: null when absent or null. */
  public static <T> T get(JsonNode node, String key, Function<JsonNode, T> decoder) {
    return field(node, key).map(decoder).orElse(null);
  }

  /** An open JSON member: null when absent or null, like every other member. */
  public static JsonNode getJson(JsonNode node, String key) {
    return field(node, key).orElse(null);
  }

  private static IshError mismatch(JsonNode node) {
    return HostErrors.raise("decode_failed", Map.of(), null);
  }

  public static String asString(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isTextual).map(JsonNode::textValue).orElseThrow(() -> mismatch(node));
  }

  public static Long asLong(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::canConvertToLong).filter(JsonNode::isIntegralNumber).map(JsonNode::longValue).orElseThrow(() -> mismatch(node));
  }

  public static Double asDouble(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isNumber).map(JsonNode::doubleValue).orElseThrow(() -> mismatch(node));
  }

  public static Boolean asBool(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isBoolean).map(JsonNode::booleanValue).orElseThrow(() -> mismatch(node));
  }

  public static JsonNode asObject(JsonNode node) {
    return Optional.ofNullable(node).filter(JsonNode::isObject).orElseThrow(() -> mismatch(node));
  }

  public static JsonNode asJson(JsonNode node) {
    return node;
  }

  /** A plain value (null, text, number, boolean, list, map, or a JSON tree) as JSON. */
  public static JsonNode fromPlain(Object value) {
    return value == null ? NullNode.getInstance() : MAPPER.valueToTree(value);
  }

  /** JSON as the plain value it holds: null, String, Long or Double, Boolean, List or Map. */
  public static Object toPlain(JsonNode node) {
    try {
      return node == null || node.isNull() ? null : MAPPER.treeToValue(node, Object.class);
    } catch (JacksonException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
    }
  }

  /** A JSON object (the arguments of a tool call). */
  public static ObjectNode asObjectNode(JsonNode node) {
    return node == null || node.isNull() ? null : (ObjectNode) asObject(node);
  }

  /** Binary data as the base64 text the wire carries (standard alphabet). */
  public static JsonNode bytes(byte[] value) {
    return NODES.textNode(java.util.Base64.getEncoder().encodeToString(value));
  }

  /** Binary data from its base64 text. */
  public static byte[] asBytes(JsonNode node) {
    try {
      return java.util.Base64.getDecoder().decode(asString(node));
    } catch (IllegalArgumentException error) {
      throw mismatch(node);
    }
  }

  public static <T> Function<JsonNode, List<T>> readList(Function<JsonNode, T> decoder) {
    return node -> StreamSupport.stream(Optional.ofNullable(node).filter(JsonNode::isArray).orElseThrow(() -> mismatch(node)).spliterator(), false).map(decoder).toList();
  }

  public static <T> Function<JsonNode, Map<String, T>> readMap(Function<JsonNode, T> decoder) {
    return node -> Optional.ofNullable(node).filter(JsonNode::isObject).orElseThrow(() -> mismatch(node)).properties().stream().collect(Collectors.toMap(Map.Entry::getKey, entry -> decoder.apply(entry.getValue()), (first, second) -> second, LinkedHashMap::new));
  }

  /** The members of an object that a struct does not declare, kept as given. */
  public static Map<String, JsonNode> extra(JsonNode node, Set<String> known) {
    return node.properties().stream().filter(entry -> !known.contains(entry.getKey())).collect(Collectors.toMap(Map.Entry::getKey, Map.Entry::getValue, (first, second) -> second, LinkedHashMap::new));
  }

  /** A union value from JSON: Rust names the variant (`ish_ffi_union_variant`), the table of the union decodes it; a name the table lacks is the catalogue's decode_failed. */
  public static <T> T decodeRustVariant(String union, Map<String, Function<JsonNode, T>> decoders, JsonNode node) {
    String variant = readEnvelope(Kernel.load().unionVariant(union, text(node))).path("variant").textValue();
    return Optional.ofNullable(variant).map(decoders::get).orElseThrow(() -> HostErrors.raise("decode_failed", Map.of(), null)).apply(node);
  }

  /** The milliseconds a wait for `timeout` seconds lasts, as Rust decides (`ish_ffi_union_variant("WaitTimeout", ..)`); an invalid timeout is its invalid_argument error. */
  public static long waitMilliseconds(Double timeout) {
    return readEnvelope(Kernel.load().unionVariant("WaitTimeout", text(real(timeout)))).path("milliseconds").longValue();
  }

  /** A union value as JSON through the encoder of its variant. */
  public static <T> JsonNode encodeUnion(Map<Class<?>, Function<Object, JsonNode>> encoders, T value) {
    return encoders.get(value.getClass()).apply(value);
  }
}
