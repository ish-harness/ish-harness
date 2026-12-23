package io.github.ishharness.internal;

import com.fasterxml.jackson.core.JacksonException;
import com.fasterxml.jackson.core.JsonFactory;
import com.fasterxml.jackson.core.JsonGenerator;
import com.fasterxml.jackson.core.StreamReadConstraints;
import com.fasterxml.jackson.core.StreamWriteConstraints;
import com.fasterxml.jackson.core.json.JsonWriteFeature;
import com.fasterxml.jackson.core.util.JsonGeneratorDelegate;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.JsonSerializer;
import com.fasterxml.jackson.databind.SerializerProvider;
import com.fasterxml.jackson.databind.module.SimpleModule;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.json.JsonMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.fasterxml.jackson.databind.util.TokenBuffer;
import io.github.ishharness.errors.IshError;
import java.io.IOException;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Iterator;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.function.Function;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import java.util.stream.StreamSupport;

/** The one JSON codec of the SDK: compact UTF-8 text, unset members never sent, 64-bit integers exact, non-finite floats written as the bare tokens NaN, Infinity and -Infinity and non-ASCII text (a lone surrogate included) written as \\u escapes, so that Rust refuses them. */
public final class Wire {
  /** Jackson's default read limits (one string of 20,000,000 characters, 1,000 levels of nesting) are lifted: an answer the core sends is read whole, as every SDK reads it. */
  private static final JsonFactory FACTORY = JsonFactory.builder()
      .streamReadConstraints(StreamReadConstraints.builder().maxStringLength(Integer.MAX_VALUE).maxNumberLength(Integer.MAX_VALUE).maxNameLength(Integer.MAX_VALUE).maxNestingDepth(Integer.MAX_VALUE).maxDocumentLength(-1L).maxTokenCount(-1L).build())
      .streamWriteConstraints(StreamWriteConstraints.builder().maxNestingDepth(%%MAX_DEPTH%%).build())
      .build();
  private static final ObjectMapper MAPPER = new JsonMapper(FACTORY).configure(JsonWriteFeature.WRITE_NAN_AS_STRINGS.mappedFeature(), false).configure(JsonWriteFeature.ESCAPE_NON_ASCII.mappedFeature(), true)
      .registerModule(refusedDates());

  /** A date in a request: only JSON values are sent (runtime.json json_codec), so writing one fails the call with encode_failed, as in every SDK;
   * a date goes as the text the caller chose. */
  private static SimpleModule refusedDates() {
    JsonSerializer<Object> refuse = new JsonSerializer<>() {
      @Override
      public void serialize(Object value, JsonGenerator generator, SerializerProvider provider) {
        throw HostErrors.raise("encode_failed", Map.of(), null);
      }
    };
    SimpleModule module = new SimpleModule();
    for (Class<?> date : List.of(java.util.Date.class, java.util.Calendar.class, java.time.temporal.TemporalAccessor.class)) {
      module.addSerializer(date.asSubclass(Object.class), refuse);
    }
    return module;
  }
  private static final JsonNodeFactory NODES = JsonNodeFactory.instance;

  /** What debug text shows for a secret (runtime.json debug_text.placeholder). */
  private static final String PLACEHOLDER = %%PLACEHOLDER%%;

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

  /** A secret member as debug text shows it (runtime.json debug_text): names, never values. */
  public static Object redacted(Object value) {
    return switch (value) {
      case null -> null;
      case String text -> redactedText(text);
      default -> redactedSet(value);
    };
  }

  private static String redactedText(String text) {
    return text.isEmpty() ? text : PLACEHOLDER;
  }

  private static Object redactedSet(Object value) {
    return switch (value) {
      case Map<?, ?> map -> names(map.keySet().iterator());
      case ObjectNode object -> names(object.fieldNames());
      default -> redactedList(value);
    };
  }

  private static Object redactedList(Object value) {
    return value instanceof List<?> list ? list.stream().map(Wire::redactedItem).toList() : PLACEHOLDER;
  }

  private static Object redactedItem(Object item) {
    // a name-value pair hides its value in its own text
    return item instanceof io.github.ishharness.types.NameValue ? item : entry(item);
  }

  // a typed entry (a provider) is shown as the object it is on the wire: its member names
  private static Object entry(Object item) {
    return item instanceof String || item instanceof Map<?, ?> ? redacted(item) : writtenEntry(item);
  }

  // an entry that cannot be written (it refers to itself, holds a date) is the placeholder: debug text never throws
  private static Object writtenEntry(Object item) {
    try {
      return redacted(tree(item));
    } catch (IOException | RuntimeException error) {
      return PLACEHOLDER;
    }
  }

  private static Map<Object, Object> names(Iterator<?> keys) {
    Map<Object, Object> shown = new LinkedHashMap<>();
    keys.forEachRemaining(key -> shown.put(key, PLACEHOLDER));
    return shown;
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

  /** A plain text member (`empty_unset` in api.json): the empty string is not set, so it has no encoding and the member is not sent. */
  public static JsonNode plain(String value) {
    return value.isEmpty() ? null : NODES.textNode(value);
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
    return list -> {
      ArrayNode array = NODES.arrayNode();
      list.forEach(item -> array.add(encoder.apply(item)));
      return array;
    };
  }

  public static <T> Function<Map<String, T>, JsonNode> mapOf(Function<T, JsonNode> encoder) {
    return map -> {
      ObjectNode object = object();
      map.forEach((key, value) -> object.set(key, encoder.apply(value)));
      return object;
    };
  }

  /** Sets a member that was given; a member that was not given (null, or a plain text member left empty: no encoding) is not sent. */
  public static <T> void put(ObjectNode object, String key, T value, Function<T, JsonNode> encoder) {
    Optional.ofNullable(value).map(encoder).ifPresent(node -> object.set(key, node));
  }

  /** Sets a required any-JSON member: always sent, null as JSON null (runtime.json json_codec). */
  public static <T> void putSent(ObjectNode object, String key, T value, Function<T, JsonNode> encoder) {
    object.set(key, value == null ? NullNode.getInstance() : encoder.apply(value));
  }

  // What lives beside a decoded value, in a private field of its class that is no member of the type: the members that arrived as explicit
  // null (an optional member keeps three states: absent, null, set) and the members the SDK fills itself (handles). A codec records them on
  // decode and writes them back on encode while the member stays unset.
  public static final class Beside {
    private final Set<String> nulls = new java.util.LinkedHashSet<>();
    private final Map<String, JsonNode> kept = new LinkedHashMap<>();
    private final Map<String, JsonNode> extras = new LinkedHashMap<>();
  }

  /** The error table's way to build the class of a code: the class's own package-private constructor (message, code, details). */
  static Errors.Maker maker(Class<? extends IshError> type) {
    return (message, code, details) -> {
      try {
        java.lang.reflect.Constructor<? extends IshError> constructor = type.getDeclaredConstructor(String.class, String.class, Map.class);
        constructor.setAccessible(true);
        return constructor.newInstance(message, code, details);
      } catch (ReflectiveOperationException error) {
        throw HostErrors.raise("envelope_malformed", Map.of(), error);
      }
    };
  }

  private static Beside beside(Object value) {
    java.lang.reflect.Field field = Arrays.stream(value.getClass().getDeclaredFields()).filter(candidate -> candidate.getType() == Beside.class).findFirst().orElseThrow(() -> mismatch(null));
    field.setAccessible(true);
    try {
      return (Beside) field.get(value);
    } catch (IllegalAccessException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
    }
  }

  /** Records the members of `value` that `object` carried as explicit null. */
  public static void recordNulls(Object value, JsonNode object, Set<String> known) {
    Beside aside = beside(value);
    synchronized (aside) {
      object.fields().forEachRemaining(entry -> Optional.of(entry).filter(e -> e.getValue().isNull() && known.contains(e.getKey())).ifPresent(e -> aside.nulls.add(e.getKey())));
    }
  }

  /** Writes back, as null, the members `value` was decoded with as explicit null and that the object does not carry (they are still unset). */
  public static void writeNulls(Object value, ObjectNode object) {
    Beside aside = beside(value);
    synchronized (aside) {
      aside.nulls.stream().filter(key -> !object.has(key)).forEach(object::putNull);
    }
  }

  /** Keeps a member the SDK fills (a handle) beside the value it was decoded into: it is not a member of the type, and it is sent back as it came. */
  public static void keep(Object value, String key, JsonNode member) {
    Optional.ofNullable(member).ifPresent(given -> {
      Beside aside = beside(value);
      synchronized (aside) {
        aside.kept.put(key, given);
      }
    });
  }

  /** Keeps the members `object` carries that the type does not declare (Rust's unknown members) beside the value: the value round-trips, the type shows none. */
  public static void keepExtra(Object value, JsonNode object, Set<String> known) {
    Beside aside = beside(value);
    synchronized (aside) {
      aside.extras.putAll(extra(object, known)); // disjoint: struct-keys (the extras are exactly the keys the type does not declare)
    }
  }

  /** Writes the kept unknown members back into the object the value is sent as. */
  public static void writeExtra(Object value, ObjectNode object) {
    Beside aside = beside(value);
    synchronized (aside) {
      aside.extras.forEach(object::set);
    }
  }

  /** Writes a kept member back into the object the value is sent as. */
  public static void writeKept(Object value, ObjectNode object, String key) {
    Beside aside = beside(value);
    synchronized (aside) {
      Optional.ofNullable(aside.kept.get(key)).ifPresent(given -> object.set(key, given));
    }
  }

  /** What `getter` reads from the options, null when there are none. */
  public static <T, R> R from(T options, Function<T, R> getter) {
    return Optional.ofNullable(options).map(getter).orElse(null);
  }

  /** The request object of the options (an empty one when there are none). */
  public static <T> ObjectNode bodyOf(T options, Function<T, JsonNode> encoder) {
    if (options == null) {
      return object();
    }
    return body(encoder.apply(options));
  }

  /** The options, or a new empty set of them when there are none. */
  public static <T> T orNew(T options, java.util.function.Supplier<T> empty) {
    if (options == null) {
      return empty.get();
    }
    return options;
  }

  /** The names of a table of functions (none when there is no table). */
  public static List<String> namesOf(Map<String, ?> table) {
    if (table == null) {
      return List.of();
    }
    return List.copyOf(table.keySet());
  }

  /** Sets a member under the object `parent` (made on first use) when the value is set. */
  public static <T> void putIn(ObjectNode object, String parent, String key, T value, Function<T, JsonNode> encoder) {
    Optional.ofNullable(value).map(encoder).ifPresent(node -> object.withObjectProperty(parent).set(key, node));
  }

  /** Sends the members the type does not declare as its `extra` member (Rust folds them into the request); none when there are none. */
  public static void putExtra(ObjectNode object, Map<String, JsonNode> extra) {
    Optional.ofNullable(extra).filter(given -> given.size() > 0).ifPresent(given -> put(object, "extra", given, mapOf(Wire::same)));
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
    try {
      return value == null ? NullNode.getInstance() : tree(value);
    } catch (IOException | IllegalArgumentException error) {
      throw HostErrors.raise("encode_failed", Map.of(), error);
    }
  }

  /** `valueToTree` with the write limit on nesting: the buffer it uses has none, so a value that refers to itself would overflow the stack. */
  private static JsonNode tree(Object value) throws IOException {
    try (TokenBuffer buffer = new TokenBuffer(MAPPER, false)) {
      MAPPER.writeValue(new BoundedGenerator(buffer), value);
      return MAPPER.readTree(buffer.asParser());
    }
  }

  /** Writes into the buffer and refuses a container nested deeper than runtime.json json_codec.max_depth, whichever call of the generator a serializer opens it with. */
  private static final class BoundedGenerator extends JsonGeneratorDelegate {
    BoundedGenerator(TokenBuffer buffer) {
      super(buffer, false);
    }

    @Override
    public void writeStartArray() throws IOException {
      super.writeStartArray();
      checkDepth();
    }

    @SuppressWarnings("deprecation")
    @Override
    public void writeStartArray(int size) throws IOException {
      super.writeStartArray(size);
      checkDepth();
    }

    @Override
    public void writeStartArray(Object value) throws IOException {
      super.writeStartArray(value);
      checkDepth();
    }

    @Override
    public void writeStartArray(Object value, int size) throws IOException {
      super.writeStartArray(value, size);
      checkDepth();
    }

    @Override
    public void writeStartObject() throws IOException {
      super.writeStartObject();
      checkDepth();
    }

    @Override
    public void writeStartObject(Object value) throws IOException {
      super.writeStartObject(value);
      checkDepth();
    }

    @Override
    public void writeStartObject(Object value, int size) throws IOException {
      super.writeStartObject(value, size);
      checkDepth();
    }

    private void checkDepth() throws IOException {
      FACTORY.streamWriteConstraints().validateNestingDepth(getOutputContext().getNestingDepth());
    }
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

  /** Binary data from its base64 text. Only the base64 text of the bytes is read (standard alphabet, its padding, nothing else): any other text
   * is refused with decode_failed, as every SDK refuses it. */
  public static byte[] asBytes(JsonNode node) {
    String text = asString(node);
    try {
      byte[] bytes = java.util.Base64.getDecoder().decode(text);
      if (!java.util.Base64.getEncoder().encodeToString(bytes).equals(text)) {
        throw HostErrors.raise("decode_failed", Map.of(), null);
      }
      return bytes;
    } catch (IllegalArgumentException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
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
    return node.properties().stream().filter(entry -> !known.contains(entry.getKey())).collect(Collectors.toMap(Map.Entry::getKey, Map.Entry::getValue, (first, second) -> second, LinkedHashMap::new)); // disjoint: struct-keys
  }

  /** The `extra` of a type a caller builds, from JSON: the members the type does not declare plus the members of a wire member named `extra` (which must be an object). */
  public static Map<String, JsonNode> extraOf(JsonNode node, Set<String> known) {
    Map<String, JsonNode> all = new LinkedHashMap<>(extra(node, known));
    all.remove("extra");
    Optional.ofNullable(get(node, "extra", readMap(Wire::same))).ifPresent(all::putAll);
    return all;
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
