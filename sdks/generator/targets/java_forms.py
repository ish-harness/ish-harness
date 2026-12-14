"""Java target, part 3: every agent call form, generated once for the client (IshClient, through AgentCalls) and once for
Agent, so the two expose the same set: run, the four stream forms (blocking pull, asynchronous pull, blocking callback,
asynchronous callback), the same four for SSE frames, run/stream with a policy, each blocking and asynchronous and each
with and without a cancellation token. Every form is one Rust entry point underneath (IshClient.call / IshClient.open);
the hand-written IshClient keeps only those two primitives, the thread that runs an asynchronous call (background) and
the callback loop of a push form (push).

Also emitted here: the pull stream types the forms return (SseStream, AsyncAgentStream, AsyncSseStream) and the six
registration methods Agent shares with IshClient.AgentRequest (addTool/addTools/addWorkflow/addWorkflows/addSubagent/
addSubagents).
"""

from __future__ import annotations

TOKEN = "IshClient.CancellationToken"
FRESH = f"{TOKEN} t = fresh(token);"
POLICIES = ("IshClient.PolicyEvaluator",)
EVENTS = [
    (("IshClient.EventConsumer", "onEvent"), "IshClient.events(onEvent, t)"),
]
FRAMES = [
    (("IshClient.FrameConsumer", "onFrame"), "SseStream.frames(ops(), IshClient.frames(onFrame, t))"),
]


def _forms(spec) -> list[tuple[str, str, list[tuple[str, str]], list[str], str]]:
    """Canonical agent call forms driven by SurfaceSpec.agent_contract.call_forms."""
    out = []
    for cf in spec.surface.agent_contract.call_forms:
        sync_name = cf.blocking_name("java")
        async_name = cf.async_name("java")
        if cf.mode == "run" and not cf.policy:
            out += [
                (sync_name, "JsonNode", [], ["return call(request, token, null);"], cf.doc),
                (async_name, "CompletableFuture<JsonNode>", [], [FRESH, "return IshClient.background(t, () -> call(request, t, null));"], f"{cf.doc} (async)"),
            ]
        elif cf.mode == "stream_pull":
            out += [
                (sync_name, "IshClient.AgentStream", [], ["return open(request, token, null, false);"], cf.doc),
                (async_name, "AsyncAgentStream", [], [FRESH, "return new AsyncAgentStream(open(request, t, null, true), t);"], f"{cf.doc} (async)"),
            ]
        elif cf.mode == "stream_callback" and not cf.policy:
            for ev_arg, ev_expr in EVENTS:
                out += [
                    (sync_name, "JsonNode", [ev_arg], [FRESH, f"return push(request, t, null, {ev_expr});"], cf.doc),
                    (async_name, "CompletableFuture<JsonNode>", [ev_arg],
                     ['IshClient.AgentRules.required("onEvent", onEvent);', FRESH,
                      f"Consumer<StreamEvent> sink = {ev_expr};",
                      "return IshClient.background(t, () -> push(request, t, null, sink));"], f"{cf.doc} (async)"),
                ]
        elif cf.mode == "sse_pull":
            out += [
                (sync_name, "SseStream", [], ["return new SseStream(open(request, token, null, false), ops());"], cf.doc),
                (async_name, "AsyncSseStream", [],
                 [FRESH, "return new AsyncSseStream(open(request, t, null, true), t, ops());"], f"{cf.doc} (async)"),
            ]
        elif cf.mode == "sse_callback":
            for fr_arg, fr_expr in FRAMES:
                out += [
                    (sync_name, "JsonNode", [fr_arg], [FRESH, f"return push(request, t, null, {fr_expr});"], cf.doc),
                    (async_name, "CompletableFuture<JsonNode>", [fr_arg],
                     [FRESH, f"Consumer<StreamEvent> frames = {fr_expr};",
                      "return IshClient.background(t, () -> push(request, t, null, frames));"], f"{cf.doc} (async)"),
                ]
        elif cf.mode == "run" and cf.policy:
            for policy in POLICIES:
                arg = (policy, "policy")
                out += [
                    (sync_name, "JsonNode", [arg], [FRESH, "return call(request, t, IshClient.decider(policy, t));"], cf.doc),
                    (async_name, "CompletableFuture<JsonNode>", [arg],
                     [FRESH, "IshClient.PolicyDecider decider = IshClient.decider(policy, t);",
                      "return IshClient.background(t, () -> call(request, t, decider));"], f"{cf.doc} (async)"),
                ]
        elif cf.mode == "stream_callback" and cf.policy:
            for policy in POLICIES:
                arg = (policy, "policy")
                for ev_arg, ev_expr in EVENTS:
                    out += [
                        (sync_name, "JsonNode", [ev_arg, arg],
                         [FRESH, f"return push(request, t, IshClient.decider(policy, t), {ev_expr});"], cf.doc),
                        (async_name, "CompletableFuture<JsonNode>", [ev_arg, arg],
                         ['IshClient.AgentRules.required("onEvent", onEvent);', FRESH,
                          f"Consumer<StreamEvent> sink = {ev_expr};",
                          "IshClient.PolicyDecider decider = IshClient.decider(policy, t);",
                          "return IshClient.background(t, () -> push(request, t, decider, sink));"], f"{cf.doc} (async)"),
                    ]
    return out


def _params(extras) -> str:
    return ", ".join(f"{t} {n}" for t, n in extras)


def _args(extras) -> str:
    return "".join(f", {n}" for _, n in extras)


def client_forms(spec) -> str:
    out = []
    for name, ret, extras, body, doc in _forms(spec):
        params = ", ".join(p for p in ("IshClient.AgentRequest request", _params(extras)) if p)
        out += [f"  /** {doc} */", f"  public {ret} {name}({params}) {{",
                f"    return {name}(request{_args(extras)}, ({TOKEN}) null);", "  }", "",
                f"  /** {name} with a cancellation token (null: a fresh one); cancelling it cancels the run in Rust. */",
                f"  public {ret} {name}({params}, {TOKEN} token) {{",
                '    IshClient.AgentRules.required("request", request);']
        out += [f"    {line}" for line in body] + ["  }", ""]
    return "\n".join(out)


def agent_forms(spec) -> str:
    out = []
    for name, ret, extras, _body, doc in _forms(spec):
        for prompt in (False, True):
            lead = ["String prompt"] if prompt else []
            req = "prompted(prompt)" if prompt else "request"
            for tokened in (False, True):
                params = ", ".join(lead + ([_params(extras)] if extras else []) + ([f"{TOKEN} token"] if tokened else []))
                tok = "token" if tokened else f"({TOKEN}) null"
                which = "this agent's request" + (" with another prompt" if prompt else "")
                out += [f"  /** {doc} ({which}{', cancellable' if tokened else ''}; see IshClient#{name}). */",
                        f"  public {ret} {name}({params}) {{", f"    return client.{name}({req}{_args(extras)}, {tok});", "  }", ""]
    return "\n".join(out)


_REG_TYPES = {"tool": "IshClient.Tool", "workflow": "IshClient.Tool", "subagent": "IshClient.SubagentDefinition"}
# an agent takes subagents of three kinds: one at a time by overload, as a collection of any mix
_SUBAGENT_KINDS = ["IshClient.SubagentDefinition", "IshClient.HostSubagent", "IshClient.Subagent"]


def agent_registration(spec) -> str:
    out = []
    for reg in spec.surface.agent_contract.registrations:
        jtype = _REG_TYPES[reg.singular]
        kinds = _SUBAGENT_KINDS if reg.singular == "subagent" else [jtype] + (["IshClient.Workflow"] if reg.singular == "workflow" else [])
        elem = "?" if reg.singular == "subagent" else jtype
        one, many = reg.add_one("java"), reg.add_many("java")
        for kind in kinds:
            out += [f"  /** Registers on this agent's request (see IshClient.AgentRequest#{one}); returns this agent. */",
                    f"  public Agent {one}({kind} {reg.singular}) {{", f"    request.{one}({reg.singular});", "    return this;", "  }", ""]
        out += [f"  /** Registers on this agent's request (see IshClient.AgentRequest#{many}); returns this agent. */",
                f"  public Agent {many}(Collection<{elem}> {reg.plural}) {{", f"    request.{many}({reg.plural});", "    return this;", "  }", ""]
    return "\n".join(out)


AGENT_CALLS = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Objects;
import java.util.concurrent.CompletableFuture;
import java.util.function.Consumer;

/** Every agent call form of {@link IshClient} (generated; the same set {@link Agent} exposes). Each form is one Rust entry
 * point underneath: {@code call} (a run) or {@code open} (a Rust pull stream), both implemented by IshClient. */
public abstract class AgentCalls {
  AgentCalls() {}

  /** The typed operation client. */
  public abstract Ops ops();

  abstract JsonNode call(IshClient.AgentRequest request, IshClient.CancellationToken token, IshClient.PolicyDecider policy);

  abstract JsonNode push(IshClient.AgentRequest request, IshClient.CancellationToken token, IshClient.PolicyDecider policy,
      Consumer<StreamEvent> onEvent);

  abstract IshClient.AgentStream open(IshClient.AgentRequest request, IshClient.CancellationToken token, IshClient.PolicyDecider policy,
      boolean async);

  private static IshClient.CancellationToken fresh(IshClient.CancellationToken token) {
    return token == null ? new IshClient.CancellationToken() : token;
  }

@@CLIENT_FORMS@@}
"""

SSE_STREAM = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Iterator;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.function.Consumer;

/** The SSE frames of an agent stream, pulled from its {@link IshClient.AgentStream}: each event as the Server-Sent Events
 * frame Rust builds for it ({@code server.stream_record}, event source stream_event). A frame that cannot be built stops the
 * stream as a failed consumer. {@link #next()} advances to the next frame (false at the end, when {@link #err()} is the run's
 * failure); it is also an {@link Iterable} of the frames, which throws that failure at the end. */
public final class SseStream implements Iterable<String>, AutoCloseable {
  private final IshClient.AgentStream events;
  private final IshClient ops;

  SseStream(IshClient.AgentStream events, IshClient ops) {
    this.events = events;
    this.ops = ops;
  }

  /** The frames as an iterator: it ends at the end of the stream and throws the run's failure there. */
  @Override
  public Iterator<String> iterator() {
    Iterator<StreamEvent> items = events.iterator();
    return new Iterator<>() {
      @Override
      public boolean hasNext() {
        return items.hasNext();
      }

      @Override
      public String next() {
        return frame(ops, items.next());
      }
    };
  }

  /** Waits for the next frame and reports whether there is one, as {@link IshClient.AgentStream#next()}. */
  public boolean next() {
    return events.next();
  }

  /** The frame of the last successful {@link #next()}: Rust's server.stream_record of the current event. */
  public String frame() {
    return frame(ops, events.event());
  }

  /** The run's failure once the stream ended (null while it runs and after a successful run). */
  public RuntimeException err() {
    return events.err();
  }

  /** The run result, once the stream has ended (null before); the run's failure is thrown. */
  public JsonNode result() {
    return events.result();
  }

  /** Stops the run early, as {@link IshClient.AgentStream#close()}. */
  @Override
  public void close() {
    events.close();
  }

  /** Rust's SSE frame of one stream event. */
  static String frame(IshClient ops, StreamEvent event) {
    return ops.serverStreamRecord(ServerStreamRecordRequest.builder().format(ServerStreamRecordRequestFormat.SSE)
        .eventSource(ServerStreamRecordRequestEventSource.STREAM_EVENT).data(event.toJson()).build()).record_();
  }

  /** An event consumer handing each event's frame to onFrame. */
  static Consumer<StreamEvent> frames(IshClient ops, Consumer<String> onFrame) {
    IshClient.AgentRules.required("onFrame", onFrame);
    return event -> onFrame.accept(frame(ops, event));
  }
}
"""

STREAM_EVENT = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;

/**
 * One event of an agent run, as Rust emits it.
 *
 * @param eventType the event's type
 * @param data the event's payload
 * @param eventId the event's id, or null
 * @param sequence the event's sequence number, or null
 * @param sessionId the run's session id, or null
 * @param toolCallId the tool call the event belongs to, or null
 * @param traceId the run's trace id, or null
 */
public record StreamEvent(
    String eventType,
    JsonNode data,
    String eventId,
    Long sequence,
    String sessionId,
    String toolCallId,
    String traceId
) {
  static StreamEvent of(JsonNode event) {
    return new StreamEvent(
        event.path("event_type").asText(""),
        event.get("data"),
        text(event, "event_id"),
        event.hasNonNull("sequence") ? event.get("sequence").asLong() : null,
        text(event, "session_id"),
        text(event, "tool_call_id"),
        text(event, "trace_id"));
  }

  private static String text(JsonNode event, String name) {
    return event.hasNonNull(name) ? event.get(name).asText() : null;
  }

  /** The event as Rust's JSON object. */
  ObjectNode toJson() {
    ObjectNode out = IshJson.MAPPER.createObjectNode();
    out.put("event_type", eventType);
    out.set("data", data == null ? IshJson.MAPPER.nullNode() : data);
    if (eventId != null) out.put("event_id", eventId);
    if (sequence != null) out.put("sequence", sequence);
    if (sessionId != null) out.put("session_id", sessionId);
    if (toolCallId != null) out.put("tool_call_id", toolCallId);
    if (traceId != null) out.put("trace_id", traceId);
    return out;
  }

  /** The Server-Sent Events frame Rust builds for the event (server.stream_record), on the process-wide native library. */
  public String toSse() {
    return SseStream.frame(Functions.processClient(), this);
  }
}
"""

ASYNC_STREAM = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Flow;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Function;
import java.util.concurrent.atomic.AtomicLong;

/** An agent stream pulled asynchronously: {@link #next()} is a future of the next item (empty once the stream has ended),
 * {@link #items()} the same items as a {@link Flow.Publisher}, and {@link #result()} completes with the run result when the
 * stream ends. Pull one item at a time (await each next before the following).
 *
 * @param <T> the item type */
public abstract class AsyncStream<T> implements AutoCloseable {
  private final IshClient.AgentStream events;
  private final IshClient.CancellationToken token;
  private final Function<JsonNode, T> item;

  AsyncStream(IshClient.AgentStream events, IshClient.CancellationToken token, Function<JsonNode, T> item) {
    this.events = events;
    this.token = token;
    this.item = item;
  }

  /** The next item (agent.stream.advance), or empty when the stream has ended. Cancelling the future cancels the run in Rust. */
  public CompletableFuture<Optional<T>> next() {
    return IshClient.background(token, () -> Optional.ofNullable(events.advance()).map(item));
  }

  /** The run result (agent.stream.result): null while the run goes on and after an early stop; the run's failure fails it. */
  public CompletableFuture<JsonNode> result() {
    return IshClient.background(new IshClient.CancellationToken(), events::result);
  }

  /** Stops the run early, as {@link IshClient.AgentStream#close()}. */
  @Override
  public void close() {
    events.close();
  }

  /** The items as a publisher: each requested item is one {@link #next()}; cancelling the subscription closes the stream. */
  public Flow.Publisher<T> items() {
    return subscriber -> subscriber.onSubscribe(new Pump<>(this, subscriber));
  }

  /** One subscription of {@link #items()}. */
  private static final class Pump<T> implements Flow.Subscription {
    private final AsyncStream<T> stream;
    private final Flow.Subscriber<? super T> subscriber;
    private final AtomicLong demand = new AtomicLong();
    private final AtomicBoolean pumping = new AtomicBoolean();
    private final AtomicBoolean ended = new AtomicBoolean();

    Pump(AsyncStream<T> stream, Flow.Subscriber<? super T> subscriber) {
      this.stream = stream;
      this.subscriber = subscriber;
    }

    private void drain() {
      if (!pumping.compareAndSet(false, true)) return;
      if (ended.get() || demand.get() == 0) {
        pumping.set(false);
        if (!ended.get() && demand.get() > 0) drain();
        return;
      }
      demand.decrementAndGet();
      stream.next().whenComplete((item, error) -> {
        if (error != null) {
          if (ended.compareAndSet(false, true)) subscriber.onError(error);
        } else if (item.isEmpty()) {
          stream.result().whenComplete((result, failure) -> {
            if (!ended.compareAndSet(false, true)) return;
            if (failure != null) subscriber.onError(IshClient.unwrap(failure));
            else subscriber.onComplete();
          });
        } else {
          subscriber.onNext(item.get());
          pumping.set(false);
          drain();
        }
      });
    }

    @Override
    public void request(long n) {
      if (n <= 0) {
        if (ended.compareAndSet(false, true)) subscriber.onError(refusedDemand(n));
        return;
      }
      demand.accumulateAndGet(n, (a, b) -> a + b < 0 ? Long.MAX_VALUE : a + b);
      drain();
    }

    /** Reactive Streams 3.9 asks for onError with an IllegalArgumentException when n is not positive; Rust decides that
     * and words the error (stream.demand.validate), which is the exception's message and cause. */
    private static Throwable refusedDemand(long n) {
      try {
        Functions.processClient().streamDemandValidate(StreamDemandValidateRequest.builder().demand(n).build());
      } catch (IshException refused) {
        return new IllegalArgumentException(refused.getMessage(), refused);
      }
      return new IllegalStateException();
    }

    @Override
    public void cancel() {
      if (ended.compareAndSet(false, true)) stream.close();
    }
  }
}
"""

ASYNC_AGENT_STREAM = """\
@@BANNER@@
package @@PKG@@;

/** An agent stream's events pulled asynchronously (see {@link AsyncStream}). */
public final class AsyncAgentStream extends AsyncStream<StreamEvent> {
  AsyncAgentStream(IshClient.AgentStream events, IshClient.CancellationToken token) {
    super(events, token, StreamEvent::of);
  }
}
"""

ASYNC_SSE_STREAM = """\
@@BANNER@@
package @@PKG@@;

/** The SSE frames of an asynchronous agent stream (see {@link AsyncStream} and {@link SseStream}). */
public final class AsyncSseStream extends AsyncStream<String> {
  AsyncSseStream(IshClient.AgentStream events, IshClient.CancellationToken token, IshClient ops) {
    super(events, token, event -> SseStream.frame(ops, StreamEvent.of(event)));
  }
}
"""


def files(fill, src: str, spec) -> dict[str, str]:
    return {
        f"{src}/AgentCalls.java": fill(AGENT_CALLS.replace("@@CLIENT_FORMS@@", client_forms(spec))),
        f"{src}/SseStream.java": fill(SSE_STREAM),
        f"{src}/StreamEvent.java": fill(STREAM_EVENT),
        f"{src}/AsyncStream.java": fill(ASYNC_STREAM),
        f"{src}/AsyncAgentStream.java": fill(ASYNC_AGENT_STREAM),
        f"{src}/AsyncSseStream.java": fill(ASYNC_SSE_STREAM),
    }


BOX = {"void": "Void", "boolean": "Boolean", "int": "Integer", "long": "Long", "double": "Double"}


def async_twins(name: str, ret: str, params: list[str], target: str = "") -> list[str]:
    """The asynchronous form of a blocking call that serves host handlers: `<name>Async`, the same parameters (the last one a
    `Cancellation cancellation`) returning a CompletableFuture. The call runs on a worker thread (IshClient.background), so
    its handlers may complete asynchronously; cancelling the future or the cancellation cancels the call in Rust."""
    if not params or params[-1] != "Cancellation cancellation":
        raise SystemExit(f"{name}: an asynchronous twin needs a trailing Cancellation parameter")
    future = f"java.util.concurrent.CompletableFuture<{BOX.get(ret, ret)}>"
    args = [p.split()[-1] for p in params[:-1]]
    call = f"{target}{name}({', '.join(args + ['signal'])})"
    body = f"() -> {{ {call}; return null; }}" if ret == "void" else f"() -> {call}"
    return [f"  /** {name} on a worker thread: its handlers may complete asynchronously; cancelling the future or the cancellation "
            "cancels the call in Rust. */",
            f"  public {future} {name}Async({', '.join(params)}) {{",
            "    Cancellation signal = cancellation == null ? new Cancellation() : cancellation;",
            f"    return IshClient.background(new IshClient.CancellationToken(signal, null), {body});", "  }", "",
            f"  /** {name}Async without a cancellation. */",
            f"  public {future} {name}Async({', '.join(params[:-1])}) {{",
            f"    return {name}Async({', '.join(args + ['null'])});", "  }", ""]
