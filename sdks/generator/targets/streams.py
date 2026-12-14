"""The stream classes of an agent run in C#, TypeScript and Python (Go and Java render theirs from their own templates):
StreamEvent, AgentStream and SseStream (blocking pull), AsyncStream with AsyncAgentStream and AsyncSseStream
(asynchronous pull). Rust owns the run and its events (agent.stream.open/next/close, server.stream_record); the classes
only pull them, in each language's iteration protocol.

Every class has the same members in every SDK: AgentStream next / event / err / result / close / fail; SseStream next /
frame / err / result / close; AsyncStream next / items / result / close; StreamEvent event_type, data, event_id, sequence,
session_id, tool_call_id, trace_id and to_sse.
"""

from __future__ import annotations

TYPESCRIPT = r"""

/** One event of an agent run, as Rust emits it. */
export class StreamEvent {
  declare event_type: string;
  declare data: JsonValue;
  declare event_id?: string;
  declare sequence?: number;
  declare session_id?: string;
  declare tool_call_id?: string;
  declare trace_id?: string;

  /** The Server-Sent Events frame Rust builds for the event (server.stream_record). */
  toSse(): string {
    return sseRecord(this);
  }
}

/** A stream's Rust handle is released (handle.close) when its object is collected. */
const releasedStreams = new FinalizationRegistry<string>((handle) => {
  try {
    invokeRustOperation(Op.HandleClose, { handle });
  } catch {
    // the library is gone
  }
});

/** `error` with `cause` as its cause, or `cause` when there is no error (AgentStream.fail). */
function withCause(error: unknown, cause: unknown): unknown {
  return error === undefined ? cause : Object.defineProperty(error as object, "cause", { value: cause, configurable: true });
}

let openAgentStream!: (stream: string, pump: Iterator<unknown>) => AgentStream;
let openSseStream!: (events: AgentStream) => SseStream;
let openAsyncAgentStream!: (stream: string) => AsyncAgentStream;
let openAsyncSseStream!: (events: AsyncAgentStream) => AsyncSseStream;

/**
 * The pull stream of one agent run, over a Rust agent stream (agent.stream.*): the run starts at the first next(), through
 * a Rust pump that serves its host callbacks on this thread. `next()` advances to the next StreamEvent (false at the end,
 * when `err()` is the run's failure); the stream is also an Iterable of its events, which throws that failure at the end and
 * closes the stream when the loop is left early. Rust keeps the stream's state; this object holds only its handle.
 */
export class AgentStream implements Iterable<StreamEvent> {
  static {
    openAgentStream = (stream, pump) => new AgentStream(stream, pump);
  }

  private constructor(private readonly stream: string, private readonly pump: Iterator<unknown>) {
    releasedStreams.register(this, stream);
  }

  /** Waits for the next event and reports whether there is one: one step of the run's Rust pump, which makes the event the stream's current one (as agent.stream.advance). */
  next(): boolean {
    return this.pump.next().done !== true;
  }

  /** The event of the last successful next() (agent.stream.event). */
  event(): StreamEvent {
    return streamEventOf(invokeRustOperation<{ event: JsonObject }>(Op.AgentStreamEvent, { stream: this.stream }).event);
  }

  /** The run's failure once the stream ended (undefined while it runs and after a successful run or an early stop). */
  err(): unknown {
    try {
      invokeRustOperation(Op.AgentStreamResult, { stream: this.stream });
    } catch (error) {
      return error;
    }
    return undefined;
  }

  /** The run's result once the stream ended (agent.stream.result; undefined before and after an early stop); the run's failure is thrown. */
  result(): AgentResult | undefined {
    return invokeRustOperation<{ result: AgentResult | null }>(Op.AgentStreamResult, { stream: this.stream }).result ?? undefined;
  }

  /** Stops the run early (agent.stream.close: Rust cancels it), runs its pump to the end and waits for it; the cancellation this causes is not an error, another failure of the run is thrown. */
  close(): void {
    invokeRustOperation(Op.AgentStreamClose, { stream: this.stream });
    while (this.next());
    this.result();
  }

  /**
   * Stops the stream because its consumer failed with `cause`: Rust ends the run with stream_handler_failed, and the returned
   * error is that error with `cause` as its cause. A run that had already ended returns its own failure, or `cause` after a success.
   */
  fail(cause: unknown): unknown {
    invokeRustOperation(Op.AgentStreamClose, { stream: this.stream, failure: parseJson(report(cause)) as JsonObject });
    while (this.next());
    return withCause(this.err(), cause);
  }

  *[Symbol.iterator](): Iterator<StreamEvent> {
    let ended = false;
    try {
      while (this.next()) yield this.event();
      ended = true;
    } finally {
      if (!ended) this.close();
    }
    this.result();
  }
}

/** The pull stream of an agent run's Server-Sent Events frames, over its AgentStream; same protocol over strings. */
export class SseStream implements Iterable<string> {
  static {
    openSseStream = (events) => new SseStream(events);
  }

  private constructor(private readonly events: AgentStream) {}

  /** Waits for the next frame and reports whether there is one (AgentStream.next). */
  next(): boolean {
    return this.events.next();
  }

  /** The frame of the last successful next(): Rust's server.stream_record of the current event. */
  frame(): string {
    return sseRecord(this.events.event());
  }

  /** The run's failure once the stream ended. */
  err(): unknown {
    return this.events.err();
  }

  /** The run's result once the stream ended; the run's failure is thrown. */
  result(): AgentResult | undefined {
    return this.events.result();
  }

  /** Stops the stream early, as AgentStream.close(). */
  close(): void {
    this.events.close();
  }

  *[Symbol.iterator](): Iterator<string> {
    let ended = false;
    try {
      while (this.next()) yield this.frame();
      ended = true;
    } finally {
      if (!ended) this.close();
    }
    this.result();
  }
}

export { AsyncStream } from "./glue/agent.js";

let openAsyncSseOver!: (stream: string) => AsyncSseStream;

/** An agent stream's events pulled asynchronously, each operation off the event loop (see AsyncStream); Rust keeps the
 * stream's state, this object holds only its handle. */
export class AsyncAgentStream extends AsyncStream<StreamEvent> {
  static {
    openAsyncAgentStream = (stream) => new AsyncAgentStream(stream);
    openAsyncSseStream = (events) => openAsyncSseOver(events.stream);
  }

  private constructor(private readonly stream: string) {
    super();
    releasedStreams.register(this, stream);
  }

  /** The next event (agent.stream.advance), or undefined when the stream has ended. */
  async next(): Promise<StreamEvent | undefined> {
    const { event } = await invokeRustOperationAsync<{ event: JsonObject | null }>(Op.AgentStreamAdvance, { stream: this.stream });
    return event === null ? undefined : streamEventOf(event);
  }

  /** The run's result once the stream has ended (agent.stream.result; undefined before and after an early stop), or rejects with the run's failure. */
  async result(): Promise<AgentResult | undefined> {
    return (await invokeRustOperationAsync<{ result: AgentResult | null }>(Op.AgentStreamResult, { stream: this.stream })).result ?? undefined;
  }

  /** Stops the run early (agent.stream.close) and waits for it; the cancellation this causes is not an error. */
  async close(): Promise<void> {
    await invokeRustOperationAsync(Op.AgentStreamClose, { stream: this.stream });
    await this.result();
  }
}

/** An agent stream's Server-Sent Events frames pulled asynchronously (see AsyncStream); Rust keeps the stream's state,
 * this object holds only its handle. */
export class AsyncSseStream extends AsyncStream<string> {
  static {
    openAsyncSseOver = (stream) => new AsyncSseStream(stream);
  }

  private constructor(private readonly stream: string) {
    super();
    releasedStreams.register(this, stream);
  }

  /** The next frame (agent.stream.advance, then Rust's server.stream_record of the event), or undefined at the end. */
  async next(): Promise<string | undefined> {
    const { event } = await invokeRustOperationAsync<{ event: JsonObject | null }>(Op.AgentStreamAdvance, { stream: this.stream });
    return event === null ? undefined : sseRecord(streamEventOf(event));
  }

  /** The run's result, as AsyncAgentStream.result() (agent.stream.result). */
  async result(): Promise<AgentResult | undefined> {
    return (await invokeRustOperationAsync<{ result: AgentResult | null }>(Op.AgentStreamResult, { stream: this.stream })).result ?? undefined;
  }

  /** Stops the run early, as AsyncAgentStream.close() (agent.stream.close). */
  async close(): Promise<void> {
    await invokeRustOperationAsync(Op.AgentStreamClose, { stream: this.stream });
    await this.result();
  }
}
"""

CSHARP = r'''// <BANNER>
#nullable enable

using System;
using System.Collections;
using System.Collections.Generic;
using System.Runtime.CompilerServices;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Threading;
using System.Threading.Tasks;

namespace Ish.Harness;

/// <summary>One event of an agent run, as Rust emits it.</summary>
public sealed record StreamEvent
{
    [JsonPropertyName("event_type")]
    public string EventType { get; init; } = "";

    [JsonPropertyName("data")]
    public JsonElement? Data { get; init; }

    [JsonPropertyName("event_id")]
    public string? EventId { get; init; }

    [JsonPropertyName("sequence")]
    public long? Sequence { get; init; }

    [JsonPropertyName("session_id")]
    public string? SessionId { get; init; }

    [JsonPropertyName("tool_call_id")]
    public string? ToolCallId { get; init; }

    [JsonPropertyName("trace_id")]
    public string? TraceId { get; init; }

    internal static StreamEvent Of(JsonElement item) => item.Deserialize<StreamEvent>(IshJson.Options)!;

    /// <summary>The Server-Sent Events frame Rust builds for the event (`server.stream_record`), on the process-wide native library.</summary>
    public string ToSse() => Functions.ProcessClient.SseRecord(this);
}

public sealed partial class IshClient
{
    // The SSE frame Rust builds for one stream event.
    internal string SseRecord(StreamEvent item) => ServerStreamRecord(new ServerStreamRecordRequest
    {
        Format = ServerStreamRecordRequestFormat.Sse, EventSource = ServerStreamRecordRequestEventSource.StreamEvent,
        Data = JsonSerializer.SerializeToElement(item, IshJson.Options),
    }).Record;
}

/// <summary>A Rust agent stream handle (agent.stream.open); Dispose releases it in Rust (operation 'handle.close').</summary>
internal sealed class AgentStreamHandle(IshClient client, string id) : IDisposable
{
    private int _disposed;

    /// <summary>The handle id Rust issued.</summary>
    public string Id { get; } = id;

    /// <summary>The client the stream's operations go through.</summary>
    public IshClient Client { get; } = client;

    /// <summary>Releases the handle in Rust; later calls are no-ops.</summary>
    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) == 0) Client.CloseHandle(Id);
    }

    /// <summary>`agent.stream.advance`: the next event, or null at the end.</summary>
    public JsonElement? Advance() => AgentStreamItems.Element(Client.AgentStreamAdvance(new AgentStreamAdvanceRequest { Stream = Id }).Event);

    /// <summary>`agent.stream.advance` asynchronously.</summary>
    public async Task<JsonElement?> AdvanceAsync() =>
        AgentStreamItems.Element((await Client.AgentStreamAdvanceAsync(new AgentStreamAdvanceRequest { Stream = Id }).ConfigureAwait(false)).Event);

    /// <summary>`agent.stream.result`: the run's result (null while it runs and after an early stop); its failure is thrown.</summary>
    public JsonElement? Result() => AgentStreamItems.Element(Client.AgentStreamResult(new AgentStreamResultRequest { Stream = Id }).Result);

    /// <summary>`agent.stream.result` asynchronously.</summary>
    public async Task<JsonElement> ResultAsync() =>
        AgentStreamItems.Element((await Client.AgentStreamResultAsync(new AgentStreamResultRequest { Stream = Id }).ConfigureAwait(false)).Result) ?? default;

    /// <summary>`agent.stream.close`, with a consumer failure if any.</summary>
    public void Close(Exception? failure = null) => Client.AgentStreamClose(new AgentStreamCloseRequest
    {
        Stream = Id, Failure = failure is null ? null : new AgentStreamCloseRequestFailure { Type = failure.GetType().Name, Message = failure.Message },
    });

    /// <summary>The run's failure (the result operation's exception), or null.</summary>
    public Exception? Failure()
    {
        try { Result(); return null; }
        catch (Exception failure) { return failure; }
    }
}

internal static class AgentStreamItems
{
    internal static JsonElement? Element(IReadOnlyDictionary<string, object?>? item) =>
        item is null ? null : JsonSerializer.SerializeToElement(item, IshJson.Options);

    // The result operation's error with the consumer's failure as its cause (cause itself when the run had succeeded).
    internal static Exception Caused(Exception? failure, Exception cause) => failure switch
    {
        null => cause,
        IshException { ResponseJson: { } raw } => IshException.FromEnvelope(IshJson.Parse(raw), raw, cause),
        _ => failure,
    };
}

/// <summary>
/// The pull stream of one agent run, over Rust's agent stream (`agent.stream.*`): the run started when the stream was opened, and Rust
/// holds it until the first <see cref="Next"/>. Rust keeps the stream's state; this object holds only its handle. Read it to the end, or
/// stop early with <see cref="Close"/> or <see cref="Fail"/>. <see cref="Next"/> advances to the next <see cref="StreamEvent"/> (false at
/// the end, when <see cref="Err"/> is the run's failure); the stream is also an <see cref="IEnumerable{StreamEvent}"/>, which throws that
/// failure at the end.
/// </summary>
public sealed class AgentStream : IEnumerable<StreamEvent>, IDisposable
{
    private readonly AgentStreamHandle stream;

    internal AgentStream(IshClient client, AgentStreamHandle stream) => this.stream = stream;

    /// <summary>The events; leaving the enumeration early closes the stream, and the run's failure is thrown at the end.</summary>
    public IEnumerator<StreamEvent> GetEnumerator()
    {
        var ended = false;
        try
        {
            while (Next()) yield return Event();
            ended = true;
        }
        finally
        {
            if (!ended) Close();
        }
        Result();
    }

    IEnumerator IEnumerable.GetEnumerator() => GetEnumerator();

    /// <summary>Waits for the next event (`agent.stream.advance`) and reports whether there is one; at the end <see cref="Err"/> is the run's failure.</summary>
    public bool Next() => stream.Advance() is not null;

    /// <summary>The event of the last successful <see cref="Next"/> (`agent.stream.event`).</summary>
    public StreamEvent Event() =>
        StreamEvent.Of(AgentStreamItems.Element(stream.Client.AgentStreamEvent(new AgentStreamEventRequest { Stream = stream.Id }).Event)!.Value);

    /// <summary>The run's failure once the stream ended (null while it runs, after a successful run and after an early stop).</summary>
    public Exception? Err() => stream.Failure();

    /// <summary>The run's result once the stream ended (`agent.stream.result`; null before and after an early stop); the run's failure is thrown.</summary>
    public JsonElement? Result() => stream.Result();

    /// <summary>Stops the run early (`agent.stream.close`) and waits for it; the cancellation this causes is not an error.</summary>
    public void Close()
    {
        stream.Close();
        Result();
    }

    /// <summary>
    /// Stops the stream because its consumer failed with <paramref name="cause"/>: Rust ends the run with stream_handler_failed, and the
    /// returned exception is that error with <paramref name="cause"/> as its cause. A run that had already ended returns its own failure, or
    /// <paramref name="cause"/> after a success.
    /// </summary>
    public Exception Fail(Exception cause)
    {
        AgentRules.Required(nameof(cause), cause);
        stream.Close(cause);
        return AgentStreamItems.Caused(stream.Failure(), cause);
    }

    /// <summary>Closes the stream and releases its Rust handle.</summary>
    public void Dispose()
    {
        try { Close(); }
        finally { stream.Dispose(); }
    }
}

/// <summary>
/// The pull stream of an agent run's Server-Sent Events frames (`server.stream_record`), over its <see cref="AgentStream"/>. Same
/// protocol as <see cref="AgentStream"/> over strings.
/// </summary>
public sealed class SseStream : IEnumerable<string>, IDisposable
{
    private readonly IshClient client;
    private readonly AgentStream events;

    internal SseStream(IshClient client, AgentStream events)
    {
        this.client = Functions.RequireClient(client);
        this.events = events;
    }

    /// <summary>The frames; leaving the enumeration early closes the stream, and the run's failure is thrown at the end.</summary>
    public IEnumerator<string> GetEnumerator()
    {
        var ended = false;
        try
        {
            while (Next()) yield return Frame();
            ended = true;
        }
        finally
        {
            if (!ended) Close();
        }
        Result();
    }

    IEnumerator IEnumerable.GetEnumerator() => GetEnumerator();

    /// <summary>Waits for the next frame and reports whether there is one, as <see cref="AgentStream.Next"/>.</summary>
    public bool Next() => events.Next();

    /// <summary>The frame of the last successful <see cref="Next"/>: Rust's `server.stream_record` of the current event.</summary>
    public string Frame() => client.SseRecord(events.Event());

    /// <summary>The run's failure once the stream ended.</summary>
    public Exception? Err() => events.Err();

    /// <summary>The run's result once the stream ended (null before); the run's failure is thrown.</summary>
    public JsonElement? Result() => events.Result();

    /// <summary>Stops the stream early, as <see cref="AgentStream.Close"/>.</summary>
    public void Close() => events.Close();

    /// <summary>Closes the stream and releases its Rust handle.</summary>
    public void Dispose() => events.Dispose();
}

/// <summary>
/// An agent stream pulled asynchronously, over Rust's agent stream (`agent.stream.*`): <see cref="Next"/> is a task of the next item (null
/// once the stream has ended), <see cref="Items"/> is the same items as an <see cref="IAsyncEnumerable{T}"/> and <see cref="Result"/> is
/// the run's result (`agent.stream.result`). Rust keeps the stream's state; this object holds only its handle.
/// </summary>
public abstract class AsyncStream<T> : IAsyncEnumerable<T>, IDisposable where T : class
{
    private readonly AgentStreamHandle stream;
    private readonly Func<JsonElement, T> item;

    private protected AsyncStream(AgentStreamHandle stream, Func<JsonElement, T> item)
    {
        this.stream = stream;
        this.item = item;
    }

    /// <summary>The next item (`agent.stream.advance`), or null when the stream has ended.</summary>
    public async Task<T?> Next() => await stream.AdvanceAsync().ConfigureAwait(false) is { } next ? item(next) : null;

    /// <summary>The run's result (`agent.stream.result`): default while it runs and after an early stop; the run's failure fails the task.</summary>
    public Task<JsonElement> Result() => stream.ResultAsync();

    /// <summary>Stops the run early (`agent.stream.close`) and waits for it; the cancellation this causes is not an error.</summary>
    public void Close()
    {
        stream.Close();
        stream.Result();
    }

    /// <summary>The items; leaving the enumeration early closes the stream, and the run's failure is thrown at the end.</summary>
    public async IAsyncEnumerable<T> Items([EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        var ended = false;
        try
        {
            while (!cancellationToken.IsCancellationRequested && await Next().ConfigureAwait(false) is { } next) yield return next;
            ended = !cancellationToken.IsCancellationRequested;
        }
        finally
        {
            if (!ended) Close();
        }
        await Result().ConfigureAwait(false);
    }

    public IAsyncEnumerator<T> GetAsyncEnumerator(CancellationToken cancellationToken = default) => Items(cancellationToken).GetAsyncEnumerator(cancellationToken);

    /// <summary>Releases the stream's Rust handle.</summary>
    public void Dispose() => stream.Dispose();
}

/// <summary>An agent stream's events pulled asynchronously (see <see cref="AsyncStream{T}"/>).</summary>
public sealed class AsyncAgentStream : AsyncStream<StreamEvent>
{
    internal AsyncAgentStream(IshClient client, AgentStreamHandle stream) : base(stream, StreamEvent.Of) { }
}

/// <summary>An agent stream's Server-Sent Events frames pulled asynchronously (see <see cref="AsyncStream{T}"/>).</summary>
public sealed class AsyncSseStream : AsyncStream<string>
{
    internal AsyncSseStream(IshClient client, AgentStreamHandle stream) : base(stream, item => client.SseRecord(StreamEvent.Of(item))) { }
}
'''


def csharp(banner: str) -> str:
    return CSHARP.replace("// <BANNER>", banner.rstrip())


def typescript(spec) -> str:
    return TYPESCRIPT


def python_streams(schemas) -> list[str]:
    from pathlib import Path  # noqa: PLC0415

    return (Path(__file__).with_name("streams_python.txt")).read_text(encoding="utf-8").rstrip("\n").split("\n")
