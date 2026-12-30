package io.github.ishharness.internal;

import com.fasterxml.jackson.core.JacksonException;
import com.fasterxml.jackson.core.JsonFactory;
import com.fasterxml.jackson.core.JsonGenerator;
import com.fasterxml.jackson.core.StreamReadConstraints;
import com.fasterxml.jackson.core.json.JsonWriteFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.JsonSerializer;
import com.fasterxml.jackson.databind.SerializerProvider;
import com.fasterxml.jackson.databind.cfg.ContextAttributes;
import com.fasterxml.jackson.databind.module.SimpleModule;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.json.JsonMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import com.fasterxml.jackson.databind.node.NullNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import com.fasterxml.jackson.databind.util.RawValue;
import io.github.ishharness.errors.IshError;
import java.io.IOException;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Iterator;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.CompletionStage;
import java.util.function.Function;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import java.util.stream.StreamSupport;

/** The one JSON codec of the SDK: compact UTF-8 text, unset members never sent, 64-bit integers exact, non-finite floats written as the bare tokens NaN, Infinity and -Infinity and non-ASCII text (a lone surrogate included) written as \\u escapes, so that Rust refuses them. */
public final class Wire {
  /** Jackson's default read limits (one string of 20,000,000 characters, 1,000 levels of nesting) are lifted: an answer the core sends is read whole, as every SDK reads it. */
  private static final JsonFactory FACTORY = JsonFactory.builder()
      .streamReadConstraints(StreamReadConstraints.builder().maxStringLength(Integer.MAX_VALUE).maxNumberLength(Integer.MAX_VALUE).maxNameLength(Integer.MAX_VALUE).maxNestingDepth(Integer.MAX_VALUE).maxDocumentLength(-1L).maxTokenCount(-1L).build())
      .enable(com.fasterxml.jackson.core.json.JsonReadFeature.ALLOW_NON_NUMERIC_NUMBERS)
      .build();
  private static final ObjectMapper MAPPER = new JsonMapper(FACTORY).configure(JsonWriteFeature.WRITE_NAN_AS_STRINGS.mappedFeature(), false).configure(JsonWriteFeature.ESCAPE_NON_ASCII.mappedFeature(), true)
      .registerModule(refusedDates())
      .setDefaultAttributes(ContextAttributes.getEmpty().withSharedAttribute(Wire.class, true));

  /** Set on the writer of debug text, which asks Rust nothing before `DebugText`. */
  private static final Object DEBUG = new Object();

  /** A date in a request: only JSON values are sent (runtime.json json_codec), so writing one fails the call with encode_failed, as in every SDK;
   * a date goes as the text the caller chose. */
  private static SimpleModule refusedDates() {
    JsonSerializer<Object> refuse = new JsonSerializer<>() {
      @Override
      public void serialize(Object value, JsonGenerator generator, SerializerProvider provider) throws IOException {
        if (provider.getAttribute(DEBUG) != null) {
          generator.writeRawValue("\"\\ud800\""); // a lone surrogate, which Rust refuses: debug text hides the value
          return;
        }
        readEnvelope(Kernel.load().unionVariant("WireDate", "null"));
      }
    };
    SimpleModule module = new SimpleModule();
    for (Class<?> date : List.of(%%DATE_TYPES%%)) {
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
      return MAPPER.readTree(text);
    } catch (JacksonException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
    }
  }

  /** A secret member as debug text shows it: Rust's answer (`ish_ffi_union_variant("DebugText", ..)`). Rust never fails it and hides a value it
   * refuses and what the serializer itself cannot write (a value that refers to itself). */
  public static Object redacted(Object value) {
    return redacted("DebugValues", value);
  }

  /** The SDK's own name-value pairs: each shows its name. */
  public static Object redacted(List<io.github.ishharness.types.NameValue> pairs) {
    return redacted("DebugText", pairs);
  }

  private static Object redacted(String union, Object value) {
    String written;
    try {
      written = MAPPER.writer().withAttribute(DEBUG, true).writeValueAsString(fromPlain(value));
    } catch (IOException | IllegalArgumentException error) {
      written = "{\"unwritable\":true}";
    }
    try { return MAPPER.convertValue(readEnvelope(Kernel.load().unionVariant(union, written)).path("shown"), Object.class); } catch (RuntimeException failed) { Errors.unheard(failed); return PLACEHOLDER; } // never the secret, never empty
  }

  public static String text(JsonNode node) {
    if (node == null) {
      return null;
    }
    try {
      // Rust folds the records and judges the depth a request may have
      return readEnvelope(Kernel.load().unionVariant("WireRequest", MAPPER.writeValueAsString(node))).textValue();
    } catch (JacksonException error) {
      throw HostErrors.raise("encode_failed", Map.of(), error);
    }
  }

  /** A typed value as a serializer meets it: in a request (the SDK's own mapper) with its records, which Rust folds with the request's own,
   * and in a caller's own serialization as Rust sends it. */
  public static JsonNode shown(JsonNode value, SerializerProvider provider) {
    return provider.getAttribute(Wire.class) != null ? value : folded(value);
  }

  /** The data of a native answer, normalized by Rust: {"ok": true, "data"} is the data, anything else the typed error it carries. */
  public static JsonNode readEnvelope(String answer) {
    return readEnvelope(Kernel.load(), answer);
  }

  /** The data of a native answer, normalized through `library`. */
  public static JsonNode readEnvelope(Native library, String answer) {
    JsonNode envelope = parseEnvelope(library.normalize(answer));
    if (envelope.path("ok").booleanValue()) {
      return java.util.Objects.requireNonNullElse(envelope.get("data"), NullNode.getInstance());
    }
    throw Errors.fromEnvelope(envelope, library);
  }

  /** The JSON of a normalized answer: its text that does not parse is the catalogue's envelope_malformed. */
  static JsonNode parseEnvelope(String answer) {
    try {
      return MAPPER.readTree(answer);
    } catch (JacksonException error) {
      throw HostErrors.raise("envelope_malformed", Map.of(), error);
    }
  }

  /** The typed details of an error: Rust's answer to `ish_ffi_error_details`, absent when the code has none. */
  public static Optional<JsonNode> readErrorDetails(String code, Map<String, JsonNode> details) {
    JsonNode given = mapOf(Wire::same).apply(details); // a loader failure is read before any library is loaded: its own members
    return Kernel.loaded == null ? Optional.of(given) : field(readEnvelope(Kernel.load().errorDetails(code, text(given))), "details");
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
    JsonNode text = readEnvelope(Kernel.load().unionVariant("WirePlainText", text(NODES.textNode(value))));
    return text.isNull() ? null : text;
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
    private Map<String, JsonNode> extras = java.util.Collections.emptyMap();
  }

  public static boolean hostAccepted(String kind, int status) {
    return readEnvelope(Kernel.load().unionVariant("HostStatus:" + kind, Integer.toString(status))).path("accepted").booleanValue();
  }

  /** The error table's way to build the class of a code: the class's own package-private constructor (message, code, details). */
  static Errors.Maker maker(Class<? extends IshError> type) {
    return (message, code, details) -> {
      try {
        java.lang.reflect.Constructor<? extends IshError> constructor = type.getDeclaredConstructor(String.class, String.class, Map.class);
        constructor.setAccessible(true);
        return constructor.newInstance(message, code, details);
      } catch (ReflectiveOperationException error) {
        throw HostErrors.raise("decode_failed", Map.of(), error);
      }
    };
  }

  private static Beside beside(Object value) {
    java.lang.reflect.Field field = Arrays.stream(value.getClass().getDeclaredFields()).filter(candidate -> candidate.getType() == Beside.class).findFirst().orElseThrow(() -> HostErrors.raise("decode_failed", Map.of(), null));
    field.setAccessible(true);
    try {
      return (Beside) field.get(value);
    } catch (IllegalAccessException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
    }
  }

  /** Keeps a member the SDK fills (a handle) beside the value it was decoded into: it is not a member of the type, and it is sent back as it came. */
  public static void keep(Object value, String key, JsonNode member) {
    Optional.ofNullable(member).ifPresent(given -> {
      Beside aside = beside(value);
      synchronized (aside) { aside.kept.put(key, given); }
    });
  }

  /** Writes what `value` holds beside its members as the record Rust folds into `object` (`1e+9990` is beyond every float, so nothing a caller
   * gives is taken for a record): the unknown members, the handles, the members read as null and the ones not sent while empty. */
  public static void record(Object value, ObjectNode object, String... plain) {
    Beside aside = beside(value);
    ArrayNode record = object.putArray(RECORD);
    record.addRawValue(new RawValue("1e+9990"));
    synchronized (aside) {
      for (Object part : new Object[] {aside.extras, aside.kept, aside.nulls, List.of(), plain}) {
        record.add(MAPPER.<JsonNode>valueToTree(part));
      }
    }
  }

  /** `value` as Rust sends it: its records folded. */
  public static JsonNode folded(JsonNode value) {
    return parse(text(value));
  }

  /** Removes the members the SDK fills from the record of `object`: a caller's serialization never shows them. */
  public static JsonNode unfilled(JsonNode object) {
    ((ArrayNode) object.get(RECORD)).set(2, object());
    return object;
  }

  /** What `getter` reads from the options, null when there are none. */
  public static <T, R> R from(T options, Function<T, R> getter) {
    return Optional.ofNullable(options).map(getter).orElse(null);
  }

  /** The request object of the options (an empty one when there are none). */
  public static <T> ObjectNode bodyOf(T options, Function<T, JsonNode> encoder) {
    return body(from(options, encoder));
  }

  /** Sets a member under the object `parent` (made on first use) when the value is set. */
  public static <T> ObjectNode putIn(ObjectNode object, String parent, String key, T value, Function<T, JsonNode> encoder) {
    JsonNode node = Optional.ofNullable(value).map(encoder).orElse(null);
    JsonNode input = NODES.arrayNode().add(object).add(NODES.arrayNode().add(NODES.arrayNode().add(parent).add(key).add(node)));
    return (ObjectNode) readEnvelope(Kernel.load().unionVariant("HostNestedMembers", text(input))).path("request");
  }

  /** The decoder of a handle member: the class over the id, borrowed (the object that owns the handle releases it). */
  public static <T> Function<JsonNode, T> borrow(Class<T> type) {
    return node -> {
      try {
        java.lang.reflect.Method borrow = type.getDeclaredMethod("borrow", String.class);
        borrow.setAccessible(true);
        return type.cast(java.lang.invoke.MethodHandles.lookup().unreflect(borrow).invoke(asString(node))); // a handle: what borrow raises is not wrapped
      } catch (RuntimeException | Error raised) { throw raised; } catch (Throwable error) {
        throw HostErrors.raise("decode_failed", Map.of(), error);
      }
    };
  }

  /** The handle a creating call answered. */
  public static String handleOf(String answered) {
    return readEnvelope(Kernel.load().unionVariant("OpenedHandle", text(object().put("handle", answered)))).path("handle").asText();
  }

  public static Optional<JsonNode> field(JsonNode node, String key) {
    return Optional.ofNullable(node).map(object -> object.get(key)).filter(value -> !value.isNull());
  }

  /** An optional member: null when absent or null. */
  public static <T> T get(JsonNode node, String key, Function<JsonNode, T> decoder) {
    return field(node, key).map(decoder).orElse(null);
  }

  /** The member under which Rust records what it judged of a record: `[1e+9990, variant, unknown members, null members]`. */
  private static final String RECORD = "\u0000ish";

  /** `reader` over a value Rust judged against its type `ref` in one call (`WireDecode`): its shape, its bytes, and for every record in it
   * the variant of its union and the members that were read as null or are unknown. */
  public static <T> Function<JsonNode, T> judged(String ref, Function<JsonNode, T> reader) {
    return node -> {
      ObjectNode input = object().put("tag", "records");
      input.set("type", parse(ref));
      input.set("value", node);
      return reader.apply(readEnvelope(Kernel.load().unionVariant("WireDecode", text(input))).get("value"));
    };
  }

  public static String asString(JsonNode node) { return judged("{\"k\":\"string\"}", JsonNode::textValue).apply(node); }

  /** An integer as a long; one that does not fit fails the decoding. */
  public static Long exact(JsonNode node) {
    try {
      return node.bigIntegerValue().longValueExact();
    } catch (ArithmeticException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
    }
  }

  /** A plain value (null, text, number, boolean, list, map, or a JSON tree) as JSON: written when the text that holds it is. */
  /** The asynchronous work a host function answered with, or null for an answer that is already there. */
  public static CompletionStage<?> later(Object value) {
    return value instanceof CompletionStage<?> stage ? stage : null;
  }

  public static JsonNode fromPlain(Object value) {
    return value instanceof JsonNode node ? node : value == null ? NullNode.getInstance() : NODES.pojoNode(value);
  }

  /** JSON as the plain value it holds: null, String, Long or Double, Boolean, List or Map. */
  public static Object toPlain(JsonNode node) {
    try {
      return node == null || node.isNull() ? null : MAPPER.treeToValue(node, Object.class);
    } catch (JacksonException error) {
      throw HostErrors.raise("decode_failed", Map.of(), error);
    }
  }

  /** The arguments of a tool call as the JSON object a host function reads, by Rust's rule (`ToolArguments`). */
  public static ObjectNode asObjectNode(JsonNode node) {
    return (ObjectNode) readEnvelope(Kernel.load().unionVariant("ToolArguments", String.valueOf(node)));
  }

  /** Binary data as the base64 text the wire carries (standard alphabet). */
  public static JsonNode bytes(byte[] value) {
    return MAPPER.getNodeFactory().textNode(java.util.Base64.getEncoder().encodeToString(value));
  }

  /** Binary data from its base64 text, which Rust judged with the answer it came in. */
  public static byte[] base64(JsonNode node) {
    return java.util.Base64.getDecoder().decode(node.textValue());
  }

  public static <T> Function<JsonNode, List<T>> readList(Function<JsonNode, T> decoder) {
    return node -> StreamSupport.stream(node.spliterator(), false).map(decoder).toList();
  }

  public static <T> Function<JsonNode, Map<String, T>> readMap(Function<JsonNode, T> decoder) {
    return node -> node.properties().stream().collect(Collectors.toMap(Map.Entry::getKey, entry -> decoder.apply(entry.getValue()), (first, second) -> second, LinkedHashMap::new));
  }

  /** Keeps the members of `object` the type does not declare (Rust names them) beside the value: the value round-trips, the type shows none. */
  public static void keepExtra(Object value, JsonNode object) {
    Beside aside = beside(value);
    Map<String, JsonNode> extras = new LinkedHashMap<>();
    object.path(RECORD).path(2).forEach(key -> extras.put(key.textValue(), RECORD.equals(key.textValue()) ? object.get(RECORD).get(4) : object.get(key.textValue())));
    synchronized (aside) { aside.extras = extras; }
  }

  /** Records the members of `value` that `object` carried as explicit null. */
  public static void recordNulls(Object value, JsonNode object) {
    Beside aside = beside(value);
    synchronized (aside) {
      object.path(RECORD).path(3).forEach(key -> aside.nulls.add(key.textValue()));
    }
  }

  /** A union value from JSON: the table of the union reads the variant Rust named for it; a name the table lacks is the catalogue's decode_failed. */
  public static <T> T readVariant(Map<String, Function<JsonNode, T>> readers, JsonNode node) {
    String variant = node.path(RECORD).path(1).textValue();
    return Optional.ofNullable(variant).map(readers::get).orElseThrow(() -> HostErrors.raise("decode_failed", Map.of(), null)).apply(node);
  }

}
