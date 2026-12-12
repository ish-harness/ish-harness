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
POLICIES = ("IshClient.PolicyEvaluator", "DataPlanePolicyEngine")
ON_EVENT = ("Consumer<JsonNode>", "onEvent")
ON_FRAME = ("Consumer<String>", "onFrame")

# (name, return type, extra parameters, client body, doc). The body sees `request`, `token` (may be null) and the extras.
BASE_FORMS = [
    ("run", "JsonNode", [], ["return call(request, token, null);"],
     "Runs the agent through Rust's agent.run; host callbacks are served synchronously on the calling thread."),
    ("runAsync", "CompletableFuture<JsonNode>", [], [FRESH, "return IshClient.background(t, () -> call(request, t, null));"],
     "run on a worker thread; host callbacks may complete asynchronously. Cancelling the future cancels the run in Rust."),
    ("stream", "IshClient.AgentStream", [], ["return open(request, token, null, false);"],
     "The run's events as a lazy blocking pull iterator over Rust's stream (the run starts at the first pull)."),
    ("streamAsync", "AsyncAgentStream", [], [FRESH, "return new AsyncAgentStream(open(request, t, null, true), t);"],
     "The run's events as an asynchronous pull stream: each next() is a future of the next event."),
    ("stream", "JsonNode", [ON_EVENT], ["return IshClient.push(open(request, token, null, false), onEvent);"],
     "Streams the run's events to onEvent on the calling thread, in order, and returns the run result."),
    ("streamAsync", "CompletableFuture<JsonNode>", [ON_EVENT],
     ['Objects.requireNonNull(onEvent, "onEvent");', FRESH,
      "return IshClient.background(t, () -> IshClient.push(open(request, t, null, true), onEvent));"],
     "stream with a callback on a worker thread; the future completes with the run result."),
    ("streamSse", "SseStream", [], ["return new SseStream(open(request, token, null, false), ops());"],
     "The run's Server-Sent Events frames (Rust's server.stream_record) as a lazy blocking pull iterator."),
    ("streamSseAsync", "AsyncSseStream", [],
     [FRESH, "return new AsyncSseStream(new AsyncAgentStream(open(request, t, null, true), t), ops());"],
     "The run's SSE frames as an asynchronous pull stream."),
    ("streamSse", "JsonNode", [ON_FRAME], ["return IshClient.push(open(request, token, null, false), SseStream.frames(ops(), onFrame));"],
     "Streams the run's SSE frames to onFrame on the calling thread and returns the run result."),
    ("streamSseAsync", "CompletableFuture<JsonNode>", [ON_FRAME],
     ["Consumer<JsonNode> frames = SseStream.frames(ops(), onFrame);", FRESH,
      "return IshClient.background(t, () -> IshClient.push(open(request, t, null, true), frames));"],
     "streamSse with a callback on a worker thread; the future completes with the run result."),
]


def policy_forms(policy: str) -> list:
    arg = (policy, "policy")
    return [
        ("runWithPolicy", "JsonNode", [arg], [FRESH, "return call(request, t, IshClient.decider(policy, t));"],
         "run with a host policy answering Rust's policy decisions (a failure fails the run closed)."),
        ("runWithPolicyAsync", "CompletableFuture<JsonNode>", [arg],
         [FRESH, "IshClient.PolicyDecider decider = IshClient.decider(policy, t);",
          "return IshClient.background(t, () -> call(request, t, decider));"],
         "runWithPolicy on a worker thread; the policy may complete asynchronously."),
        ("streamWithPolicy", "JsonNode", [ON_EVENT, arg],
         [FRESH, "return IshClient.push(open(request, t, IshClient.decider(policy, t), false), onEvent);"],
         "stream with a callback and a host policy; returns the run result."),
        ("streamWithPolicyAsync", "CompletableFuture<JsonNode>", [ON_EVENT, arg],
         ['Objects.requireNonNull(onEvent, "onEvent");', FRESH, "IshClient.PolicyDecider decider = IshClient.decider(policy, t);",
          "return IshClient.background(t, () -> IshClient.push(open(request, t, decider, true), onEvent));"],
         "streamWithPolicy on a worker thread; the policy may complete asynchronously."),
    ]


FORMS = BASE_FORMS + [form for policy in POLICIES for form in policy_forms(policy)]


def _params(extras) -> str:
    return ", ".join(f"{t} {n}" for t, n in extras)


def _args(extras) -> str:
    return "".join(f", {n}" for _, n in extras)


def client_forms() -> str:
    out = []
    for name, ret, extras, body, doc in FORMS:
        params = ", ".join(p for p in ("IshClient.AgentRequest request", _params(extras)) if p)
        out += [f"  /** {doc} */", f"  public {ret} {name}({params}) {{",
                f"    return {name}(request{_args(extras)}, ({TOKEN}) null);", "  }", "",
                f"  /** {name} with a cancellation token (null: a fresh one); cancelling it cancels the run in Rust. */",
                f"  public {ret} {name}({params}, {TOKEN} token) {{",
                '    Objects.requireNonNull(request, "request");']
        out += [f"    {line}" for line in body] + ["  }", ""]
    return "\n".join(out)


def agent_forms() -> str:
    out = []
    for name, ret, extras, _body, doc in FORMS:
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


REGISTRATION = [
    ("addTool", "IshClient.AgentTool tool"), ("addTools", "Collection<IshClient.AgentTool> tools"),
    ("addWorkflow", "IshClient.AgentTool workflow"), ("addWorkflows", "Collection<IshClient.AgentTool> workflows"),
    ("addSubagent", "IshClient.AgentSubagent subagent"), ("addSubagents", "Collection<IshClient.AgentSubagent> subagents"),
]


def agent_registration() -> str:
    out = []
    for name, param in REGISTRATION:
        arg = param.split()[-1]
        out += [f"  /** Registers on this agent's request (see IshClient.AgentRequest#{name}); returns this agent. */",
                f"  public Agent {name}({param}) {{", f"    request.{name}({arg});", "    return this;", "  }", ""]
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
import java.util.Objects;
import java.util.function.Consumer;

/** The SSE frames of an agent stream, pulled from its {@link IshClient.AgentStream}: each event as the Server-Sent Events
 * frame Rust builds for it ({@code server.stream_record}, event source stream_event). A frame that cannot be built stops the
 * stream as a failed consumer. */
public final class SseStream implements Iterator<String>, Iterable<String>, AutoCloseable {
  private final IshClient.AgentStream events;
  private final Ops ops;

  SseStream(IshClient.AgentStream events, Ops ops) {
    this.events = events;
    this.ops = ops;
  }

  @Override
  public Iterator<String> iterator() {
    return this;
  }

  @Override
  public boolean hasNext() {
    return events.hasNext();
  }

  @Override
  public String next() {
    JsonNode event = events.next();
    try {
      return frame(ops, event);
    } catch (RuntimeException failure) {
      events.fail(failure);
      throw failure;
    }
  }

  /** The run result, once the stream has ended (null before). */
  public JsonNode result() {
    return events.result();
  }

  /** Stops the run early, as {@link IshClient.AgentStream#close()}. */
  @Override
  public void close() {
    events.close();
  }

  /** Rust's SSE frame of one stream event. */
  static String frame(Ops ops, JsonNode event) {
    return ops.serverStreamRecord(ServerStreamRecordRequest.builder().format(ServerStreamRecordRequestFormat.SSE)
        .eventSource(ServerStreamRecordRequestEventSource.STREAM_EVENT).data(event).build()).record_();
  }

  /** An event consumer handing each event's frame to onFrame. */
  static Consumer<JsonNode> frames(Ops ops, Consumer<String> onFrame) {
    Objects.requireNonNull(onFrame, "onFrame");
    return event -> onFrame.accept(frame(ops, event));
  }
}
"""

ASYNC_AGENT_STREAM = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;

/** An agent stream pulled asynchronously: {@link #next()} is a future of the next event (empty once the stream has ended), the
 * run's host callbacks may complete asynchronously, and {@link #result()} completes with the run result when the stream ends.
 * Pull one event at a time (await each next before the following). Cancelling a next() future cancels the run in Rust. */
public final class AsyncAgentStream implements AutoCloseable {
  private final IshClient.AgentStream events;
  private final IshClient.CancellationToken token;
  private final CompletableFuture<JsonNode> result = new CompletableFuture<>();

  AsyncAgentStream(IshClient.AgentStream events, IshClient.CancellationToken token) {
    this.events = events;
    this.token = token;
  }

  /** The next event, or empty when the stream has ended; a run failure fails the future after the events before it. */
  public CompletableFuture<Optional<JsonNode>> next() {
    return IshClient.background(token, this::pull);
  }

  private Optional<JsonNode> pull() {
    synchronized (events) {
      try {
        if (events.hasNext()) return Optional.of(events.next());
        result.complete(events.result());
        return Optional.empty();
      } catch (RuntimeException failure) {
        result.completeExceptionally(failure);
        throw failure;
      }
    }
  }

  /** The run result: completes when the stream has ended (or fails with the run's failure). */
  public CompletableFuture<JsonNode> result() {
    return result;
  }

  /** Stops the run early, as {@link IshClient.AgentStream#close()}; the result then completes with what the run returned. */
  @Override
  public void close() {
    synchronized (events) {
      events.close();
      result.complete(events.result());
    }
  }

  // A consumer failure (an SSE frame that cannot be built): see IshClient.AgentStream#fail.
  void fail(Throwable failure) {
    synchronized (events) {
      try {
        events.fail(failure);
      } catch (RuntimeException stopped) {
        result.completeExceptionally(stopped);
        throw stopped;
      }
    }
  }
}
"""

ASYNC_SSE_STREAM = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;

/** The SSE frames of an asynchronous agent stream (see {@link AsyncAgentStream} and {@link SseStream}). */
public final class AsyncSseStream implements AutoCloseable {
  private final AsyncAgentStream events;
  private final Ops ops;

  AsyncSseStream(AsyncAgentStream events, Ops ops) {
    this.events = events;
    this.ops = ops;
  }

  /** The next frame, or empty when the stream has ended. */
  public CompletableFuture<Optional<String>> next() {
    return events.next().thenApply(event -> event.map(this::frame));
  }

  private String frame(JsonNode event) {
    try {
      return SseStream.frame(ops, event);
    } catch (RuntimeException failure) {
      events.fail(failure);
      throw failure;
    }
  }

  /** The run result, as {@link AsyncAgentStream#result()}. */
  public CompletableFuture<JsonNode> result() {
    return events.result();
  }

  /** Stops the run early, as {@link AsyncAgentStream#close()}. */
  @Override
  public void close() {
    events.close();
  }
}
"""


def files(fill, src: str) -> dict[str, str]:
    return {
        f"{src}/AgentCalls.java": fill(AGENT_CALLS.replace("@@CLIENT_FORMS@@", client_forms())),
        f"{src}/SseStream.java": fill(SSE_STREAM),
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
