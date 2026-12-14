"""The host-callback table types every SDK declares from one definition: HostHandlers (the handler table of a call: one
named host handler each) and DelegationScope (the scope of an ambient delegation).

HostHandlers has the same members in every SDK: a constructor (empty, or a table of the given handlers), add(name,
handler) for a blocking handler and for an asynchronous one, the table's names, and bridge(handler), which adapts an
asynchronous handler to a blocking one. Rust keeps the table: its ordered handler names are the value Rust's
host.handlers.add returns (the constructor and add go through it, so Rust checks every name), and every call sends them
as its registered_handlers; the host keeps only the handler object behind each name, which the SDK's own calls read
(no dict/Map setter or public lookup that would bypass Rust).
DelegationScope restores the delegation in effect before withDelegation when it is closed.
"""

from __future__ import annotations


# -- HostHandlers ------------------------------------------------------------------------------------------------------


def python_host_handlers(_schemas=None) -> list[str]:
    return [
        "class HostHandlers:",
        '    """The handler table of one call: one host handler per name Rust dispatches to (registered_handlers). Rust keeps',
        "    the table's ordered names (host.handlers.add checks each name); the table keeps the handler behind each name. A",
        "    handler receives the JSON object Rust passes and returns a JSON value; it may be a function or a coroutine",
        '    function."""',
        "",
        "    def __init__(self, other: Optional[Mapping[str, Callable[..., Any]]] = None):",
        "        handlers = dict(other or {})",
        "        self._order(_ish_core._call(Op.HostHandlersAdd, {'names': list(handlers)})['table'], handlers)",
        "",
        "    def add(self, name: str, handler: Union[Callable[..., Any], Callable[..., Awaitable[Any]]]) -> None:",
        '        """Registers handler (blocking or asynchronous) under name; Rust checks the name (host.handlers.add)."""',
        "        _ish_core._require_value('callable', handler, 'handler')",
        "        self._order(_ish_core._call(Op.HostHandlersAdd, {'table': list(self._names), 'names': [name]})['table'], {**self._table, name: handler})",
        "",
        "    @property",
        "    def names(self) -> tuple[str, ...]:",
        '        """The table\'s handler names, in order, as Rust keeps them (the registered_handlers of a call)."""',
        "        return self._names",
        "",
        "    def _order(self, names: list[str], handlers: dict[str, Callable[..., Any]]) -> None:",
        "        self._names = tuple(names)",
        "        self._table = MappingProxyType({name: handlers[name] for name in names})",
        "",
        "    @staticmethod",
        "    def _bridge(handler: Callable[..., Awaitable[Any]]) -> Callable[..., Any]:",
        '        """Adapts an asynchronous handler to a blocking one: the call waits for the awaitable on its own thread."""',
        "        return lambda *args, **kwargs: _ish_core._await_value(handler(*args, **kwargs))",
    ]


def typescript_host_handlers() -> str:
    return """

/** One named host handler of a call: it receives the JSON object Rust passes and answers with a JSON value or a promise of
 * one; the signal aborts when Rust abandons the request. */
export type HostHandler = (args: JsonObject, signal?: AbortSignal) => unknown | Promise<unknown>;

/** The handler table of one call: one host handler per name Rust dispatches to (registered_handlers). Rust keeps the
 * table's ordered names (host.handlers.add checks each name); the table keeps the handler behind each name. */
export class HostHandlers {
  /** The handler behind each name (the calls of this module read it; `add` registers). */
  private readonly served: Map<string, HostHandler>;
  private registered: string[];

  /** An empty table, or a table of the handlers of `other` (another table, entries or a record). */
  constructor(other?: HostHandlers | Iterable<readonly [string, HostHandler]> | Record<string, HostHandler>) {
    this.served = new Map(other === undefined ? undefined : other instanceof HostHandlers ? other.served
      : Symbol.iterator in other ? (other as Iterable<readonly [string, HostHandler]>) : Object.entries(other));
    this.registered = invokeRustOperation<{ table: string[] }>(Op.HostHandlersAdd, { names: [...this.served.keys()] }).table;
  }

  /** The table's handler names, in order, as Rust keeps them (the registered_handlers of a call). */
  get names(): readonly string[] {
    return this.registered;
  }

  /** Registers `handler` (blocking, or answering with a promise) under `name`; Rust checks the name (host.handlers.add). */
  add(name: string, handler: HostHandler): this {
    requireValue("callable", handler, "handler");
    this.registered = invokeRustOperation<{ table: string[] }>(Op.HostHandlersAdd, { table: this.registered, names: [name] }).table;
    this.served.set(name, handler);
    return this;
  }
}
"""


def java_host_handlers(banner: str, pkg: str) -> str:
    return f"""{banner}
package {pkg};

import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** The handler table of one call: one host handler per name Rust dispatches to (registered_handlers). Rust keeps the
 * table's ordered names (host.handlers.add checks each name); the table keeps the handler behind each name. */
public final class HostHandlers {{
  private final Map<String, HostHandler> handlers = new LinkedHashMap<>();
  private List<String> names;

  /** An empty table. */
  public HostHandlers() {{
    this(Map.of());
  }}

  /** A table of the handlers of other. */
  public HostHandlers(Map<String, ? extends HostHandler> other) {{
    other.forEach((name, handler) -> handlers.put(IshClient.AgentRules.required("name", name), callable("handler", handler)));
    names = register(List.of(), List.copyOf(handlers.keySet()));
  }}

  /** Registers a blocking handler under name; Rust checks the name (host.handlers.add). */
  public HostHandlers add(String name, HostHandler handler) {{
    callable("handler", handler);
    names = register(names, List.of(IshClient.AgentRules.required("name", name)));
    handlers.put(name, handler);
    return this;
  }}

  /** Registers an asynchronous handler under name (see {{@link #bridge}}). */
  public HostHandlers addAsync(String name, HostHandler.Async handler) {{
    return add(name, bridge(handler));
  }}

  /** The table's handler names, in order, as Rust keeps them (the registered_handlers of a call). */
  public List<String> names() {{
    return names;
  }}

  /** The handler behind each name, in the names' order (read-only: add registers). */
  Map<String, HostHandler> table() {{
    return Collections.unmodifiableMap(handlers);
  }}

  /** Adapts an asynchronous handler to a blocking one: a call waits for the stage; a failed stage is the handler's failure. */
  static HostHandler bridge(HostHandler.Async handler) {{
    return HostHandler.async(handler);
  }}

  private static List<String> register(List<String> table, List<String> names) {{
    return Functions.processClient().hostHandlersAdd(HostHandlersAddRequest.builder().table(table).names(names).build()).table();
  }}

  /** `value`, after reporting its kind to Rust for `role` (host.value.require, rule callable): Rust decides and words the error. */
  static <T> T callable(String role, T value) {{
    Functions.processClient().hostValueRequire(HostValueRequireRequest.builder().rule("callable").name(role).kind(value == null ? "null" : "callable").build());
    return value;
  }}
}}
"""


def go_host_handlers() -> str:
    return '''// HostHandlers is the handler table of one call: one host handler per name Rust dispatches to (registered_handlers).
// Rust keeps the table's ordered names (host.handlers.add checks each name); the table keeps the handler behind each
// name. The zero value is an empty table; a copy is an independent table (Add never changes a table it was copied from).
type HostHandlers struct {
	names    []string
	handlers map[string]HostHandler
}

// NewHostHandlers is a table of the handlers of other (an empty table when other is nil); Rust checks every name.
func NewHostHandlers(other map[string]HostHandler) (HostHandlers, error) {
	names := make([]string, 0, len(other))
	for name, handler := range other {
		if err := requireCallable("handler", !absent(handler)); err != nil {
			return HostHandlers{}, err
		}
		names = append(names, name)
	}
	sort.Strings(names)
	var table HostHandlers
	if err := table.register(names); err != nil {
		return HostHandlers{}, err
	}
	table.handlers = maps.Clone(other)
	return table, nil
}

// Add registers a blocking or an asynchronous handler under name; Rust checks the name (host.handlers.add).
func (handlers *HostHandlers) Add(name string, handler HostHandler) error {
	if err := requireCallable("handler", !absent(handler)); err != nil {
		return err
	}
	if err := handlers.register([]string{name}); err != nil {
		return err
	}
	table := maps.Clone(handlers.handlers)
	if table == nil {
		table = map[string]HostHandler{}
	}
	table[name] = handler
	handlers.handlers = table
	return nil
}

// requireCallable reports to Rust the kind of a handler the host supplied for role (host.value.require); Rust decides
// and words the error.
func requireCallable(role string, callable bool) error {
	return requireKind("callable", role, map[bool]string{true: "callable", false: "null"}[callable], callable)
}

// Names is the table's handler names, in order, as Rust keeps them (the registered_handlers of a call).
func (handlers HostHandlers) Names() []string {
	return append([]string{}, handlers.names...)
}

// register adds names to the table's names through Rust's host.handlers.add.
func (handlers *HostHandlers) register(names []string) error {
	c, err := processClient()
	if err != nil {
		return err
	}
	out, err := c.HostHandlersAdd(HostHandlersAddRequest{Table: handlers.names, Names: names})
	if err != nil {
		return err
	}
	handlers.names = out.Table
	return nil
}

// bridge adapts an asynchronous handler to a blocking one: the call waits for the future.
func (HostHandlers) bridge(handler AsyncHostFunc) HostFunc {
	return func(ctx context.Context, args map[string]any) (any, error) {
		return handler(ctx, args).Wait()
	}
}
'''


def csharp_host_handlers() -> str:
    return '''/// <summary>The handler table of one call: one host handler per name Rust dispatches to (registered_handlers). Rust keeps
/// the table's ordered names (host.handlers.add checks each name); the table keeps the handler behind each name.</summary>
public sealed class HostHandlers
{
    private readonly Dictionary<string, HostHandler> handlers = new();
    private IReadOnlyList<string> names;

    /// <summary>Creates an empty table.</summary>
    public HostHandlers() : this(new Dictionary<string, HostHandler>()) { }

    /// <summary>A table of the given handlers.</summary>
    public HostHandlers(IReadOnlyDictionary<string, HostHandler> other)
    {
        foreach (var (name, handler) in other) handlers[name] = Callable("handler " + name, handler);
        names = Register([], [.. handlers.Keys]);
        Table = new System.Collections.ObjectModel.ReadOnlyDictionary<string, HostHandler>(handlers);
    }

    /// <summary>A table of the given asynchronous handlers (see Bridge).</summary>
    public HostHandlers(IReadOnlyDictionary<string, AsyncHostHandler> other)
        : this(other.ToDictionary(entry => entry.Key, entry => Bridge(entry.Value.Invoke))) { }

    /// <summary>Adapts an asynchronous handler to a HostHandler. A call serving it awaits its task in an asynchronous form;
    /// a blocking form refuses a task still pending (async_handler_in_sync_call, as in every SDK). Invoked directly, it
    /// waits for the task. The token is the request's own: cancelling the call, or Rust abandoning the request, reaches it.</summary>
    internal static HostHandler Bridge(Func<JsonElement, CancellationToken, ValueTask<object?>> handler) =>
        new Asynchronous(Callable("handler", handler)).Wait;

    /// <summary>The asynchronous handler behind a Bridge HostHandler (its delegate target).</summary>
    internal sealed class Asynchronous(Func<JsonElement, CancellationToken, ValueTask<object?>> handler)
    {
        internal readonly Func<JsonElement, CancellationToken, ValueTask<object?>> Handler = handler;
        internal object? Wait(JsonElement args, CancellationToken token) => Handler(args, token).AsTask().GetAwaiter().GetResult();
    }

    /// <summary>Registers a blocking handler under name; Rust checks the name (host.handlers.add).</summary>
    public void Add(string name, HostHandler handler)
    {
        var served = Callable("handler", handler);
        names = Register(names, [name]);
        handlers[name] = served;
    }

    /// <summary>Registers an asynchronous handler (see Bridge).</summary>
    public void Add(string name, Func<JsonElement, CancellationToken, ValueTask<object?>> handler) => Add(name, Bridge(handler));

    /// <summary>The table's handler names, in order, as Rust keeps them (the registered_handlers of a call).</summary>
    public IReadOnlyList<string> Names => names;

    /// <summary>The handler behind each name (read-only: Add registers).</summary>
    internal IReadOnlyDictionary<string, HostHandler> Table { get; }

    private static IReadOnlyList<string> Register(IReadOnlyList<string> table, IReadOnlyList<string> names) =>
        Functions.ProcessClient.HostHandlersAdd(new HostHandlersAddRequest { Table = table, Names = names }).Table;

    /// <summary>The value, after reporting its kind to Rust (host.value.require, rule callable): Rust decides and words the error.</summary>
    internal static T Callable<T>(string role, T? value) where T : class
    {
        Functions.ProcessClient.HostValueRequire(new HostValueRequireRequest { Rule = "callable", Name = role, Kind = value is null ? "null" : "callable" });
        return value!;
    }
}
'''


# -- ModelChunks, ModelProvider, AsyncModelProvider and HostModelProvider ------------------------------------------------
#
# One shape in every SDK. A host model of a run (AgentRequest.model_provider and draft_model_provider,
# RunnerOptions.model_provider) is a HostModelProvider: Rust keeps orchestrating the run and sends each model request
# (`__ish_model`, `__ish_draft_model`) to it. It is built from a host model handler (Rust's complete HostModelRequest in,
# a ModelResponse out; blocking or asynchronous) with `new`, or from a message-based model (ModelProvider, blocking, or
# AsyncModelProvider) with `of` (Go and Java: of and ofAsync). `options` is the model configuration of the run. A
# message-based model receives a ModelChunks on a streaming request (the request JSON has "stream": true, Rust's
# protocol): `send` passes each chunk of the answer to Rust (ish_ffi_callback_chunk) as it is produced.

MODEL_DOC = {
    "chunks": "The partial output of a streaming model request: send passes each chunk of the answer to Rust as it is "
              "produced. A model receives one for a streaming request and none otherwise.",
    "provider": "A message-based model of the host (blocking): the conversation and the run's tools in, the model's response "
                "out; chunks takes the partial output of a streaming request.",
    "async_provider": "The asynchronous form of ModelProvider: it answers with the future of the response.",
    "host": "A model the host serves for a run (model_provider, draft_model_provider): Rust keeps orchestrating the run and "
            "sends each model request to it.",
}


def python_model_types(_schemas=None) -> list[str]:
    return [
        "class ModelChunks:",
        f'    """{MODEL_DOC["chunks"]}"""',
        "",
        '    __slots__ = ("_request",)',
        "",
        "    def send(self, text: str) -> None:",
        '        """Passes the next chunk of the answer to Rust."""',
        "        _ish_core._model_chunk(self._request, text)",
        "",
        "",
        "def _model_chunks(request: int) -> ModelChunks:",
        '    """The ModelChunks of Rust\'s streaming model request `request` (its request id)."""',
        "    chunks = object.__new__(ModelChunks)",
        "    chunks._request = request",
        "    return chunks",
        "",
        "",
        "class ModelProvider(Protocol):",
        f'    """{MODEL_DOC["provider"]}"""',
        "",
        "    def generate(self, messages: list[ChatMessage], tools: list[dict[str, Any]], chunks: Optional[ModelChunks] = None) -> ModelResponse: ...",
        "",
        "",
        "class AsyncModelProvider(Protocol):",
        f'    """{MODEL_DOC["async_provider"]}"""',
        "",
        "    async def generate_async(self, messages: list[ChatMessage], tools: list[dict[str, Any]], chunks: Optional[ModelChunks] = None) -> ModelResponse: ...",
        "",
        "",
        "HostModelHandler = Callable[[HostModelRequest], Union[ModelResponse, Awaitable[ModelResponse]]]",
        "",
        "",
        "class HostModelProvider:",
        f'    """{MODEL_DOC["host"]}"""',
        "",
        "    options: Optional[dict[str, Any]]",
        "",
        "    def __init__(self, generate: HostModelHandler, options: Optional[dict[str, Any]] = None):",
        '        """A provider answering each model request with generate (a function or a coroutine function); options is the',
        '        model configuration of the run."""',
        "        _ish_core._require_value('callable', generate, 'generate')",
        "        self._serve: Callable[[HostModelRequest, Optional[ModelChunks]], Any] = lambda request, _chunks: generate(request)",
        "        self.options = options",
        "",
        "    @staticmethod",
        '    def of(provider: Union[ModelProvider, AsyncModelProvider], options: Optional[dict[str, Any]] = None) -> "HostModelProvider":',
        '        """A provider answering each model request with a message-based model: its generate (or generate_async)',
        '        receives the messages, the tools and, on a streaming request, the ModelChunks."""',
        '        generate = getattr(provider, "generate_async", None) or getattr(provider, "generate", None)',
        "        _ish_core._require_value('callable', generate, 'generate')",
        "        model = HostModelProvider(generate, options)",
        '        model._serve = lambda request, chunks: generate(request.messages, request.tools or [], chunks)',
        "        return model",
    ]


def typescript_model_types() -> str:
    return f"""

let openModelChunks!: (request: bigint | number | string) => ModelChunks;

/** {MODEL_DOC["chunks"]} */
export class ModelChunks {{
  /** The id of Rust's streaming model request. */
  private readonly request: bigint | number | string;

  static {{
    openModelChunks = (request) => new ModelChunks(request);
  }}

  private constructor(request: bigint | number | string) {{
    this.request = request;
  }}

  /** Passes the next chunk of the answer to Rust. */
  send(text: string): void {{
    loadNativeAgentAddon().callbackChunk(this.request, text);
  }}
}}

/** {MODEL_DOC["provider"]} */
export interface ModelProvider {{
  generate(messages: ops.ChatMessage[], tools: JsonObject[], chunks?: ModelChunks, signal?: AbortSignal): ops.ModelResponse;
}}

/** {MODEL_DOC["async_provider"]} */
export interface AsyncModelProvider {{
  generateAsync(messages: ops.ChatMessage[], tools: JsonObject[], chunks?: ModelChunks, signal?: AbortSignal): Promise<ops.ModelResponse>;
}}

/** The host model handler of a HostModelProvider: Rust's complete model request in, its response out (directly, or as a
 * promise); `signal` aborts when the run is cancelled or Rust abandons the request. */
export type HostModelHandler = (request: ops.HostModelRequest, signal?: AbortSignal) => ops.ModelResponse | Promise<ops.ModelResponse>;

/** {MODEL_DOC["host"]} */
export class HostModelProvider {{
  /** The model configuration of the run. */
  readonly options?: ops.ModelConfig;

  /** A provider answering each model request with `generate` (blocking, or answering with a promise). */
  constructor(generate: HostModelHandler, options?: ops.ModelConfig) {{
    requireValue("callable", generate, "generate");
    if (options !== undefined) this.options = options;
    hostModels.set(this, (request, signal) => generate(request, signal));
  }}

  /** A provider answering each model request with a message-based model: its generate (or generateAsync) receives the
   * messages, the tools and, on a streaming request, the ModelChunks. */
  static of(provider: ModelProvider | AsyncModelProvider, options?: ops.ModelConfig): HostModelProvider {{
    const generateAsync = (provider as AsyncModelProvider).generateAsync, generate = (provider as ModelProvider).generate;
    requireValue("callable", typeof generateAsync === "function" ? generateAsync : generate, "generate");
    const model = new HostModelProvider(() => {{
      throw new TypeError("unreachable");
    }}, options);
    hostModels.set(model, (request, signal, chunkRequest) => {{
      const chunks = chunkRequest === undefined ? undefined : openModelChunks(chunkRequest);
      const tools = request.tools as JsonObject[];
      return typeof generateAsync === "function"
        ? generateAsync.call(provider, request.messages, tools, chunks, signal)
        : generate.call(provider, request.messages, tools, chunks, signal);
    }});
    return model;
  }}
}}
"""


def go_model_types() -> str:
    return f'''// ModelChunks: {MODEL_DOC["chunks"]}
type ModelChunks struct{{ send func(string) }}

// Send passes the next chunk of the answer to Rust.
func (c *ModelChunks) Send(text string) {{
	c.send(text)
}}

// ModelProvider is a message-based model of the host (blocking): the conversation and the run's tools in, the model's
// response out; chunks takes the partial output of a streaming request (nil otherwise).
type ModelProvider interface {{
	Generate(ctx context.Context, messages []ChatMessage, tools []map[string]any, chunks *ModelChunks) (ModelResponse, error)
}}

// AsyncModelProvider is the asynchronous form of ModelProvider: GenerateAsync returns at once with the future of the
// response.
type AsyncModelProvider interface {{
	GenerateAsync(ctx context.Context, messages []ChatMessage, tools []map[string]any, chunks *ModelChunks) *Future[ModelResponse]
}}

// HostModelProvider is a model the host serves for a run (AgentRequest.ModelProvider and DraftModelProvider,
// RunnerOptions.ModelProvider): Rust keeps orchestrating the run and sends each model request to it.
type HostModelProvider struct {{
	// Options is the model configuration of the run (nil: Rust's default).
	Options *ModelConfig
	serve   func(ctx context.Context, request HostModelRequest, chunks *ModelChunks) any
}}

// NewHostModelProvider answers each model request with generate (a HostModelFunc or an AsyncHostModelFunc).
func NewHostModelProvider(generate HostModelHandler, options *ModelConfig) *HostModelProvider {{
	if err := requireCallable("generate", generate != nil); err != nil {{
		panic(err)
	}}
	return &HostModelProvider{{Options: options, serve: func(ctx context.Context, request HostModelRequest, _ *ModelChunks) any {{
		return generate.HandleHostModel(ctx, request)
	}}}}
}}

// HostModelProviderOf answers each model request with a message-based model, which receives the ModelChunks of a
// streaming request.
func HostModelProviderOf(provider ModelProvider, options *ModelConfig) *HostModelProvider {{
	if err := requireCallable("generate", provider != nil); err != nil {{
		panic(err)
	}}
	return &HostModelProvider{{Options: options, serve: func(ctx context.Context, request HostModelRequest, chunks *ModelChunks) any {{
		v, err := provider.Generate(ctx, request.Messages, request.Tools, chunks)
		return resolved(v, err)
	}}}}
}}

// HostModelProviderOfAsync is HostModelProviderOf with an asynchronous model.
func HostModelProviderOfAsync(provider AsyncModelProvider, options *ModelConfig) *HostModelProvider {{
	if err := requireCallable("generate", provider != nil); err != nil {{
		panic(err)
	}}
	return &HostModelProvider{{Options: options, serve: func(ctx context.Context, request HostModelRequest, chunks *ModelChunks) any {{
		return provider.GenerateAsync(ctx, request.Messages, request.Tools, chunks)
	}}}}
}}

// modelHandler serves Rust's model requests with model (nil: no host model); a streaming request reaches it with the
// ModelChunks that send its partial output.
func modelHandler(model *HostModelProvider) Handler {{
	if model == nil {{
		return nil
	}}
	return jsonHandler(func(ctx context.Context, raw map[string]any) (any, error) {{
		body, err := encodeJSON(raw)
		if err != nil {{
			return nil, err
		}}
		var request HostModelRequest
		if err := decodeJSON(body, &request); err != nil {{
			return nil, err
		}}
		var chunks *ModelChunks
		if send, ok := ctx.Value(native.ChunkKey{{}}).(func(string)); ok && raw["stream"] == true {{
			chunks = &ModelChunks{{send: send}}
		}}
		return model.serve(ctx, request, chunks), nil
	}})
}}
'''


def csharp_model_types() -> str:
    return f'''/// <summary>{MODEL_DOC["chunks"]}</summary>
public sealed class ModelChunks
{{
    private readonly Action<string> _send;

    internal ModelChunks(Action<string> send) => _send = send;

    /// <summary>Passes the next chunk of the answer to Rust.</summary>
    public void Send(string text) => _send(text);
}}

/// <summary>{MODEL_DOC["provider"]}</summary>
public interface IModelProvider
{{
    ModelResponse Generate(IReadOnlyList<ChatMessage> messages, IReadOnlyList<IReadOnlyDictionary<string, object?>> tools, ModelChunks? chunks, CancellationToken cancellationToken);
}}

/// <summary>{MODEL_DOC["async_provider"]}</summary>
public interface IAsyncModelProvider
{{
    ValueTask<ModelResponse> GenerateAsync(IReadOnlyList<ChatMessage> messages, IReadOnlyList<IReadOnlyDictionary<string, object?>> tools, ModelChunks? chunks, CancellationToken cancellationToken);
}}

/// <summary>The host model handler of a HostModelProvider: Rust's complete model request in, its response out. The token
/// is cancelled when the run is, or when Rust abandons the request.</summary>
public delegate ModelResponse HostModelHandler(HostModelRequest request, CancellationToken cancellationToken);

/// <summary>The asynchronous form of HostModelHandler.</summary>
public delegate ValueTask<ModelResponse> AsyncHostModelHandler(HostModelRequest request, CancellationToken cancellationToken);

/// <summary>{MODEL_DOC["host"]}</summary>
public sealed class HostModelProvider
{{
    private readonly Func<HostModelRequest, ModelChunks?, CancellationToken, ValueTask<ModelResponse>> _serve;

    private HostModelProvider(Func<HostModelRequest, ModelChunks?, CancellationToken, ValueTask<ModelResponse>> serve, ModelConfig? options)
    {{
        _serve = serve;
        Options = options;
    }}

    /// <summary>A provider answering each model request with generate; options is the model configuration of the run.</summary>
    public HostModelProvider(HostModelHandler generate, ModelConfig? options = null)
        : this(Blocking(HostHandlers.Callable("generate", generate)), options) {{ }}

    /// <summary>A provider answering each model request with an asynchronous generate.</summary>
    public HostModelProvider(AsyncHostModelHandler generate, ModelConfig? options = null)
        : this(Async(HostHandlers.Callable("generate", generate)), options) {{ }}

    /// <summary>The model configuration of the run (null: Rust's default).</summary>
    public ModelConfig? Options {{ get; }}

    /// <summary>A provider answering each model request with a message-based model, which receives the ModelChunks of a
    /// streaming request.</summary>
    public static HostModelProvider Of(IModelProvider provider, ModelConfig? options = null)
    {{
        HostHandlers.Callable("generate", provider);
        return new((request, chunks, token) => ValueTask.FromResult(provider.Generate(request.Messages, request.Tools, chunks, token)), options);
    }}

    /// <summary>A provider answering each model request with an asynchronous message-based model.</summary>
    public static HostModelProvider Of(IAsyncModelProvider provider, ModelConfig? options = null)
    {{
        HostHandlers.Callable("generate", provider);
        return new((request, chunks, token) => provider.GenerateAsync(request.Messages, request.Tools, chunks, token), options);
    }}

    private static Func<HostModelRequest, ModelChunks?, CancellationToken, ValueTask<ModelResponse>> Blocking(HostModelHandler generate) =>
        (request, _, token) => ValueTask.FromResult(generate(request, token));

    private static Func<HostModelRequest, ModelChunks?, CancellationToken, ValueTask<ModelResponse>> Async(AsyncHostModelHandler generate) =>
        (request, _, token) => generate(request, token);

    /// <summary>The handler serving Rust's model requests with model (null: no host model); a streaming request reaches it
    /// with the ModelChunks that send its partial output (ish_ffi_callback_chunk).</summary>
    internal static Func<JsonElement, CancellationToken, ValueTask<object?>>? Handler(HostModelProvider? model)
    {{
        if (model is null) return null;
        return (request, token) =>
        {{
            var chunks = request.TryGetProperty("stream", out var stream) && stream.ValueKind == JsonValueKind.True && Ish.Harness.Kernel.KernelClient.Chunks is {{ }} send
                ? new ModelChunks(send) : null;
            var answer = model._serve(request.Deserialize<HostModelRequest>(IshJson.Options)!, chunks, token);
            return answer.IsCompletedSuccessfully ? ValueTask.FromResult<object?>(answer.Result) : Boxed(answer);
        }};
    }}

    private static async ValueTask<object?> Boxed(ValueTask<ModelResponse> answer) => await answer.ConfigureAwait(false);
}}
'''


def java_model_types(banner: str, pkg: str) -> dict[str, str]:
    """ModelChunks.java, ModelProvider.java, AsyncModelProvider.java, HostModelHandler.java, AsyncHostModelHandler.java and
    HostModelProvider.java."""
    msgs = "java.util.List<ChatMessage> messages, java.util.List<java.util.Map<String, Object>> tools, ModelChunks chunks, IshClient.CancellationToken cancellation"
    head = f"{banner}\npackage {pkg};\n\n"
    return {
        "ModelChunks": head + f"""/** {MODEL_DOC["chunks"]} */
public final class ModelChunks {{
  private final java.util.function.Consumer<String> send;

  ModelChunks(java.util.function.Consumer<String> send) {{
    this.send = send;
  }}

  /** Passes the next chunk of the answer to Rust. */
  public void send(String text) {{
    send.accept(text);
  }}
}}
""",
        "ModelProvider": head + f"""/** {MODEL_DOC["provider"]} */
@FunctionalInterface
public interface ModelProvider {{
  ModelResponse generate({msgs}) throws Exception;
}}
""",
        "AsyncModelProvider": head + f"""/** {MODEL_DOC["async_provider"]} */
@FunctionalInterface
public interface AsyncModelProvider {{
  java.util.concurrent.CompletionStage<ModelResponse> generateAsync({msgs}) throws Exception;
}}
""",
        "HostModelHandler": head + """/** The host model handler of a HostModelProvider: Rust's complete model request in, its response out. The token reports
 * when the run is cancelled or Rust abandons the request. */
@FunctionalInterface
public interface HostModelHandler {
  ModelResponse generate(HostModelRequest request, IshClient.CancellationToken cancellation) throws Exception;
}
""",
        "AsyncHostModelHandler": head + """/** The asynchronous form of HostModelHandler. */
@FunctionalInterface
public interface AsyncHostModelHandler {
  java.util.concurrent.CompletionStage<ModelResponse> generate(HostModelRequest request, IshClient.CancellationToken cancellation) throws Exception;
}
""",
        "HostModelProvider": head + f"""import com.fasterxml.jackson.databind.JsonNode;
import java.util.Objects;

/** {MODEL_DOC["host"]} */
public final class HostModelProvider {{
  @FunctionalInterface
  interface Serve {{
    Object serve(HostModelRequest request, ModelChunks chunks, IshClient.CancellationToken cancellation) throws Exception;
  }}

  private final Serve serve;
  private final ModelConfig options;

  private HostModelProvider(Serve serve, ModelConfig options) {{
    this.serve = serve;
    this.options = options;
  }}

  /** A provider answering each model request with generate. */
  public HostModelProvider(HostModelHandler generate) {{
    this(generate, null);
  }}

  /** A provider answering each model request with generate; options is the model configuration of the run (null: Rust's default). */
  public HostModelProvider(HostModelHandler generate, ModelConfig options) {{
    this(blocking(HostHandlers.callable("generate", generate)), options);
  }}

  /** A provider answering each model request with an asynchronous generate. */
  public HostModelProvider(AsyncHostModelHandler generate) {{
    this(generate, null);
  }}

  /** A provider answering each model request with an asynchronous generate and the model configuration of the run. */
  public HostModelProvider(AsyncHostModelHandler generate, ModelConfig options) {{
    this(async(HostHandlers.callable("generate", generate)), options);
  }}

  private static Serve blocking(HostModelHandler generate) {{
    return (request, chunks, cancellation) -> generate.generate(request, cancellation);
  }}

  private static Serve async(AsyncHostModelHandler generate) {{
    return (request, chunks, cancellation) -> generate.generate(request, cancellation);
  }}

  /** The model configuration of the run (null: Rust's default). */
  public ModelConfig options() {{
    return options;
  }}

  /** A provider answering each model request with a message-based model, which receives the ModelChunks of a streaming request. */
  public static HostModelProvider of(ModelProvider provider) {{
    return of(provider, null);
  }}

  /** of with the model configuration of the run. */
  public static HostModelProvider of(ModelProvider provider, ModelConfig options) {{
    HostHandlers.callable("generate", provider);
    return new HostModelProvider((request, chunks, cancellation) -> provider.generate(request.messages(), request.tools(), chunks, cancellation), options);
  }}

  /** A provider answering each model request with an asynchronous message-based model. */
  public static HostModelProvider ofAsync(AsyncModelProvider provider) {{
    return ofAsync(provider, null);
  }}

  /** ofAsync with the model configuration of the run. */
  public static HostModelProvider ofAsync(AsyncModelProvider provider, ModelConfig options) {{
    HostHandlers.callable("generate", provider);
    return new HostModelProvider((request, chunks, cancellation) -> provider.generateAsync(request.messages(), request.tools(), chunks, cancellation), options);
  }}

  /** The answer to one model request (a ModelResponse, or a stage of one): a streaming request (Rust's "stream": true)
   * gets the ModelChunks that send its partial output (ish_ffi_callback_chunk). */
  Object serve(JsonNode request, IshClient.CancellationToken cancellation) throws Exception {{
    java.util.function.Consumer<String> send = Kernel.chunks();
    ModelChunks chunks = request.path("stream").asBoolean(false) && send != null ? new ModelChunks(send) : null;
    return serve.serve(IshJson.MAPPER.treeToValue(request, HostModelRequest.class), chunks, cancellation);
  }}
}}
""",
    }


# -- DelegationScope ---------------------------------------------------------------------------------------------------
# withDelegation makes a delegation (Rust's delegation object) the ambient one until the scope it returns is closed;
# runs started there forward it to Rust, which enforces the depth and cycle rules. Java and TypeScript declare the same
# type (targets/java.py AgentDelegation, targets/typescript_client.py).


def python_delegation_scope(_schemas=None) -> list[str]:
    return [
        "class DelegationScope:",
        '    """Restores the delegation in effect before with_delegation when it is closed (or when its with-block ends)."""',
        "",
        "    __slots__ = (\"_token\",)",
        "",
        "    @classmethod",
        "    def _enter(cls, delegation: Optional[dict]) -> \"DelegationScope\":",
        "        scope = cls()",
        "        scope._token = _current_delegation.set(delegation)",
        "        return scope",
        "",
        "    def close(self) -> None:",
        '        """Restores the previous delegation; later calls do nothing."""',
        "        token, self._token = self._token, None",
        "        if token is not None:",
        "            _current_delegation.reset(token)",
        "",
        "    def __enter__(self) -> \"DelegationScope\":",
        "        return self",
        "",
        "    def __exit__(self, *_exc: Any) -> None:",
        "        self.close()",
        "",
        "",
        "def with_delegation(delegation: Optional[dict]) -> DelegationScope:",
        '    """Makes delegation (Rust\'s delegation object) the ambient one of this context until the scope closes: agent runs',
        "    started there forward it to Rust, which enforces the depth and cycle rules. Host subagent calls set it for their",
        '    body."""',
        "    return DelegationScope._enter(delegation)",
    ]


def go_delegation_scope() -> str:
    return '''// delegationContext answers the scope's delegation while the scope is open, and its parent's afterwards.
type delegationContext struct {
	context.Context
	delegation map[string]any
	closed     atomic.Bool
}

func (c *delegationContext) Value(key any) any {
	if _, ok := key.(delegationKey); ok && !c.closed.Load() {
		return c.delegation
	}
	return c.Context.Value(key)
}

// DelegationScope is the context.Context WithDelegation returns: runs started on it forward its delegation to Rust until
// it is closed; Close restores the delegation in effect before WithDelegation.
type DelegationScope struct {
	*delegationContext
}

// WithDelegation makes delegation (Rust's delegation object) the one of the returned context until the scope closes:
// agent runs started on it forward it to Rust, which enforces the depth and cycle rules. Host subagent calls set it for
// their handler.
func WithDelegation(ctx context.Context, delegation map[string]any) *DelegationScope {
	if ctx == nil {
		ctx = context.Background()
	}
	return &DelegationScope{&delegationContext{Context: ctx, delegation: delegation}}
}

// Close restores the delegation in effect before WithDelegation. Later calls do nothing.
func (s *DelegationScope) Close() {
	s.closed.Store(true)
}
'''


def csharp_delegation_scope() -> str:
    return '''    /// <summary>Restores the delegation in effect before WithDelegation when it is disposed; dispose it on the flow that
    /// opened it. Later calls do nothing.</summary>
    public sealed class DelegationScope : IDisposable
    {
        private readonly JsonNode? previous;
        private int _disposed;

        internal DelegationScope(JsonNode? previous) => this.previous = previous;

        /// <summary>Restores the previous delegation.</summary>
        public void Dispose()
        {
            if (Interlocked.Exchange(ref _disposed, 1) == 0) Current.Value = previous;
        }
    }
'''
