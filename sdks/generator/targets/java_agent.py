"""Java target, part 2: the agent-run adapter and the other host-side bindings (IshClient, Agent, ModelCascade,
DataPlanePolicyEngine, WorkflowStepCancellationToken, NativeLocator).

Everything here is emitted into the SDK (package io.github.ishharness) so that applications and the conformance glue use the same
code. It is host plumbing only: it builds the raw `agent.run` payload, keeps a table of host tool and subagent executors,
answers the completion requests Rust makes (tools, the reserved host-subagent and host-persistence names, the policy decision,
lifecycle and host model requests) and hands the result back. Rust plans the request, schedules tools and decides.

Inputs read from the specs (a mismatch fails generation rather than drifting):
  - crates/ish-core/schemas/host-callbacks.json  entry_point_families.agent_run.dispatch: the reserved host-subagent callback name,
    the field that selects the subagent, the `registered_tools` and `host_subagents` request fields and the missing-handler error
  - crates/ish-core/schemas/operation-schemas.json  `agent.run`: every setter below must name a property of the request schema
  - crates/ish-core/schemas/operation-schemas.json  `model.cascade.normalize` for ModelCascade
Not yet published by Rust (hardcoded here, listed in the report as Rust work): the `__ish_status_lookup` callback name and
the request shape of ish_ffi_transactional_side_effect_run (README: R5).
"""

from __future__ import annotations

import re
from pathlib import Path

from spec import camel
from targets import java_forms, native_library  # noqa: E402

# Setters are generated from the `agent.run` request schema (and its `model` object): one per property, named by camelCase of
# the wire key. Only the structural members the builder handles itself are skipped, and the public names that predate the
# generation are kept as renames.
TOP_SKIP = {"tools", "workflows", "subagents", "model", "host_subagents", "registered_tools", "context_offload"}
TOP_RENAMES = {"max_total_tokens": "maxTokens"}
MODEL_RENAMES = {"name": "model"}
# The schema-generated $defs/LifecycleObserver type: the same type metrics.observer and otel.exporter.observer return.
TYPE_OVERRIDES = {"lifecycle_observers": "List<LifecycleObserver>"}


def camel_key(key: str) -> str:
    head, *rest = key.split("_")
    return head + "".join(part.capitalize() for part in rest)


def java_kind(key: str, schema) -> tuple[str, bool]:
    """(Java type, nullable) of a schema property."""
    if key in TYPE_OVERRIDES:
        return TYPE_OVERRIDES[key], True
    t = schema.get("type")
    types = [t] if isinstance(t, str) else list(t or [])
    nonnull = [x for x in types if x != "null"]
    if len(nonnull) != 1:
        return "JsonNode", True
    kind = nonnull[0]
    if kind == "array":
        item = (schema.get("items") or {}).get("type")
        return ("java.util.Collection<String>" if item == "string" else "java.util.Collection<JsonNode>"), True
    return {"string": "String", "boolean": "boolean", "integer": "long", "number": "double", "object": "JsonNode"}[kind], "null" in types


def setter(method: str, key: str, jt: str, nullable: bool, scope: str) -> list[str]:
    target = 'payload.withObject("model")' if scope == "model" else "payload"
    L = [f"    /** Sets {'model.' if scope == 'model' else ''}{key}. */", f"    public AgentRequest {method}({jt} value) {{"]
    if jt not in ("boolean", "long", "double") and not (jt == "String" and nullable):
        L.append('      Objects.requireNonNull(value, "value");')
    if jt in ("String", "boolean", "long", "double"):
        L.append(f'      {target}.put("{key}", value);')
    elif jt == "JsonNode":
        L.append(f'      {target}.set("{key}", value.deepCopy());')
    else:
        L.append(f'      {target}.set("{key}", JSON.valueToTree(value));')
    return L + ["      return this;", "    }", ""]


def setters_text(spec) -> str:
    props = spec.schemas["agent.run"]["request_schema"]["properties"]
    top = {key: TOP_RENAMES.get(key, camel_key(key)) for key in props if key not in TOP_SKIP}
    L = []
    for key, method in top.items():
        jt, nullable = java_kind(key, props[key])
        L += setter(method, key, jt, nullable, "top")
        if jt == "java.util.Collection<JsonNode>":
            L += setter(method, key, "JsonNode", nullable, "top")  # an ArrayNode is a JsonNode, not a Collection
    taken = set(top.values())
    model = props["model"]
    if "$ref" in model:  # the shared $defs/ModelConfig
        model = spec.schemas["agent.run"]["request_schema"]["$defs"][model["$ref"].removeprefix("#/$defs/")]
    for key, schema in model["properties"].items():
        method = MODEL_RENAMES.get(key, camel_key(key))
        if method in taken:
            method = "model" + method[0].upper() + method[1:]
        jt, nullable = java_kind(key, schema)
        L += setter(method, key, jt, nullable, "model")
        if jt == "java.util.Collection<JsonNode>":
            L += setter(method, key, "JsonNode", nullable, "model")
    return "\n".join(L)


# ------------------------------------------------------------------------------------------------------------------
# NativeLocator (ffi/NativeLocator.java)
# ------------------------------------------------------------------------------------------------------------------

NATIVE_LOCATOR = native_library.java("@@BANNER@@", "@@PKG@@")

# ------------------------------------------------------------------------------------------------------------------
# WorkflowStepCancellationToken, DataPlanePolicyError, ModelCascade, Agent
# ------------------------------------------------------------------------------------------------------------------

STEP_TOKEN = """\
@@BANNER@@
package @@PKG@@;

import java.util.concurrent.CancellationException;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicBoolean;

/** Cooperative cancellation signal for a durable host-callback workflow step. {@link IshClient#runWorkflowStepAsync} ties it to
 * the Rust run, so cancelling it cancels the step in Rust as well as the host executor. */
public final class WorkflowStepCancellationToken {
  private final AtomicBoolean cancelled = new AtomicBoolean();
  private final CopyOnWriteArrayList<Runnable> listeners = new CopyOnWriteArrayList<>();

  /** True once cancel has been called. */
  public boolean isCancelled() {
    return cancelled.get();
  }

  /** Cancels once; every registered listener runs. */
  public void cancel() {
    if (!cancelled.compareAndSet(false, true)) return;
    for (Runnable listener : listeners) listener.run();
    listeners.clear();
  }

  /** Throws a CancellationException when cancelled; call it between units of work in a step. */
  public void throwIfCancelled() {
    if (isCancelled()) throw new CancellationException("Durable workflow step was cancelled");
  }

  /** Runs listener on cancellation (at once when already cancelled). Closing the result unregisters it. */
  public AutoCloseable onCancel(Runnable listener) {
    if (isCancelled()) {
      listener.run();
      return () -> {};
    }
    listeners.add(listener);
    if (isCancelled() && listeners.remove(listener)) listener.run();
    return () -> listeners.remove(listener);
  }
}
"""

POLICY_ERROR = """\
@@BANNER@@
package @@PKG@@;

/** A failure of the host policy engine (or its cancellation) during a policy callback. */
public final class DataPlanePolicyError extends IshException {
  private static final long serialVersionUID = 1L;

  public DataPlanePolicyError(String message) {
    super(message);
  }

  public DataPlanePolicyError(String message, Throwable cause) {
    super(message, null, cause);
  }
}
"""

MODEL_CASCADE = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/** Ordered provider fallback executed by the shared Rust model cascade. The provider list is normalised by Rust
 * (operation @@NORMALIZE_OP@@) when the cascade is built. */
public final class ModelCascade {
  private static final ObjectMapper JSON = new ObjectMapper();
  private final ArrayNode providers = JSON.createArrayNode();

  /** Normalises providers through the Rust library the client has loaded. */
  public ModelCascade(IshClient client, List<JsonNode> providers) {
    normalize(client, providers);
  }

  /** Normalises providers through a library found the way {@link IshClient#load()} finds it, then releases it. */
  public ModelCascade(List<JsonNode> providers) {
    try (IshClient client = IshClient.load()) {
      normalize(client, providers);
    }
  }

  public ModelCascade(JsonNode... providers) {
    this(List.of(providers));
  }

  private void normalize(IshClient client, List<JsonNode> list) {
    Objects.requireNonNull(client, "client");
    Objects.requireNonNull(list, "providers");
    for (JsonNode provider : list) Objects.requireNonNull(provider, "provider");
    JsonNode normalized = client.invoke(OpNames.@@NORMALIZE_CONST@@, JSON.valueToTree(Map.of("providers", list)));
    normalized.path("providers").forEach(item -> providers.add(item.deepCopy()));
  }

  /** Creates a cascade from typed provider settings. */
  public static ModelCascade fromOptions(IshClient client, List<@@PROVIDER_TYPE@@> providers) {
    Objects.requireNonNull(providers, "providers");
    return new ModelCascade(client, providers.stream().map(p -> (JsonNode) JSON.valueToTree(Objects.requireNonNull(p, "provider"))).toList());
  }

  /** Creates a cascade from typed provider settings, loading its own library. */
  public static ModelCascade fromOptions(List<@@PROVIDER_TYPE@@> providers) {
    Objects.requireNonNull(providers, "providers");
    return new ModelCascade(providers.stream().map(p -> (JsonNode) JSON.valueToTree(Objects.requireNonNull(p, "provider"))).toList());
  }

  /** The `model` object of an agent request. */
  public ObjectNode toJson() {
    ObjectNode model = JSON.createObjectNode();
    model.set("providers", providers.deepCopy());
    return model;
  }
}
"""

AGENT = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Collection;
import java.util.Objects;
import java.util.concurrent.CompletableFuture;
import java.util.function.Consumer;

/** A reusable agent: a client plus a request (its registered tools, workflows and subagents), run with or without a new prompt.
 * It exposes every call form {@link IshClient} does (generated from the same list, see AgentCalls). */
public final class Agent implements AutoCloseable {
  private final IshClient client;
  private final IshClient.AgentRequest request;

  public Agent(IshClient client, IshClient.AgentRequest request) {
    this.client = Objects.requireNonNull(client, "client");
    this.request = Objects.requireNonNull(request, "request");
  }

@@AGENT_FORMS@@
@@AGENT_REGISTRATION@@
  /** The resume claim Rust keeps for a snapshot of this agent's persistence store (persistence.snapshot.get_resume_claim on
   * the request's persistence_handle), or null when there is none. */
  public PersistenceSnapshotGetResumeClaimResponseClaim getResumeClaim(String snapshotId) {
    return client.ops().persistenceSnapshotGetResumeClaim(PersistenceSnapshotGetResumeClaimRequest.builder().handle(persistenceHandle())
        .snapshotId(Objects.requireNonNull(snapshotId, "snapshotId")).build()).claim();
  }

  /** Reconciles a resume claim left by a stopped process (persistence.snapshot.reconcile_resume on the request's
   * persistence_handle): resolution "retry" or "completed"; true when Rust reconciled it. */
  public boolean reconcileResume(String snapshotId, String resolution, boolean processStopped, Boolean safeToRetry) {
    // resolution goes to Rust as given: Rust validates it (invalid_argument), as in every SDK.
    var payload = IshJson.MAPPER.createObjectNode().put("handle", persistenceHandle()).put("snapshot_id", snapshotId)
        .put("resolution", resolution).put("process_stopped", processStopped);
    if (safeToRetry != null) payload.put("safe_to_retry", safeToRetry);
    return client.invoke(OpNames.PERSISTENCE_SNAPSHOT_RECONCILE_RESUME, payload).path("reconciled").asBoolean();
  }

  /** {@link #reconcileResume(String, String, boolean, Boolean)} without safe_to_retry (Rust's default). */
  public boolean reconcileResume(String snapshotId, String resolution, boolean processStopped) {
    return reconcileResume(snapshotId, resolution, processStopped, null);
  }

  // The request's Rust persistence handle, verbatim (null without one: Rust reports the missing handle).
  private String persistenceHandle() {
    JsonNode handle = request.toJson().get("persistence_handle");
    return handle == null || handle.isNull() ? null : handle.asText();
  }

  private IshClient.AgentRequest prompted(String prompt) {
    return request.withUserPrompt(Objects.requireNonNull(prompt, "prompt"));
  }

  /** The agent owns no native resource. */
  @Override
  public void close() {}
}
"""

# ------------------------------------------------------------------------------------------------------------------
# DataPlanePolicyEngine: the generated DataPlanePolicy handle plus a host policy engine for the policy_decision callback
# ------------------------------------------------------------------------------------------------------------------

POLICY_ENGINE = """\
@@BANNER@@
package @@PKG@@;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.Objects;

/** A Rust data-plane policy handle bound to an optional host policy engine. The handle carries the rules, masking and sanitizing
 * Rust applies; the engine answers the `policy_decision` callback Rust makes during a run (see
 * {@link IshClient#runWithPolicy(IshClient.AgentRequest, DataPlanePolicyEngine)}). Any engine failure fails the run. */
public final class DataPlanePolicyEngine implements AutoCloseable {
  private final DataPlanePolicy policy;
  private final IshClient.PolicyEvaluator engine;

  /** Creates the Rust policy from req (null: an empty policy) and binds engine (may be null: rules only). The engine is the one
   * policy callback shape: a Boolean, a decision object, or a CompletionStage of either. */
  public DataPlanePolicyEngine(IshClient client, DataPolicyCreateRequest req, IshClient.PolicyEvaluator engine) {
    this.policy = new DataPlanePolicy(Objects.requireNonNull(client, "client").ops(), req);
    this.engine = engine;
  }

  /** An empty policy bound to engine. */
  public DataPlanePolicyEngine(IshClient client, IshClient.PolicyEvaluator engine) {
    this(client, null, engine);
  }

  /** A rules-only policy without a host engine. */
  public DataPlanePolicyEngine(IshClient client) {
    this(client, null, null);
  }

  /** The Rust policy handle, to attach to an agent request. */
  public String handle() {
    return policy.handle();
  }

  /** The generated Rust-handle facade (check, sanitize, ...). */
  public DataPlanePolicy policy() {
    return policy;
  }

  /** Asks Rust whether a source tool's data may reach a target tool. */
  public boolean check(String agentName, String sourceTool, String targetTool) {
    return Boolean.TRUE.equals(policy.check(DataPolicyCheckRequest.builder().agentName(agentName).sourceTool(sourceTool).targetTool(targetTool).build()));
  }

  /** Rust's sanitized form of payload. */
  public String sanitize(String payload) {
    return policy.sanitize(DataPolicySanitizeRequest.builder().payload(payload).build());
  }

  /** The raw host decision, for Rust to normalise. */
  public JsonNode evaluateHostCallback(JsonNode request) {
    return evaluateHostCallback(request, null);
  }

  /** The raw host decision; an asynchronous engine is cancelled with the run's token. */
  public JsonNode evaluateHostCallback(JsonNode request, IshClient.CancellationToken token) {
    if (engine == null) throw new DataPlanePolicyError("No custom policy engine is configured");
    try {
      return IshClient.JSON.valueToTree(IshClient.settle(engine.evaluate(request), token));
    } catch (RuntimeException error) {
      throw error;
    } catch (Exception error) {
      throw new DataPlanePolicyError(String.valueOf(error.getMessage()), error);
    }
  }

  /** Releases the Rust handle. */
  @Override
  public void close() {
    policy.close();
  }
}
"""

RUST_HANDLE = """\
@@BANNER@@
package @@PKG@@;

/** A host object that owns a Rust handle (every generated facade with a handle). Agent requests accept one wherever Rust
 * takes a handle id, for example {@link IshClient.AgentRequest#context(RustHandle)}. */
public interface RustHandle {
  /** The handle id Rust issued. */
  String handle();
}
"""

# ------------------------------------------------------------------------------------------------------------------
# render
# ------------------------------------------------------------------------------------------------------------------

TEMPLATES = Path(__file__).resolve().parent / "java_templates"


def render_agent(spec, T, typed, pkg: str, src: str, banner: str, const_name) -> dict[str, str]:
    """Files of the host-side layer. typed maps operation to (request type, response type); T is the Types registry."""
    family = spec.host["entry_point_families"]["agent_run"]["dispatch"]
    reserved = [n for n, r in family["reserved_names"].items() if r.get("selected_by") == "subagent_name"]
    if len(reserved) != 1:
        raise SystemExit(f"agent_run dispatch reserves {reserved} for subagents; the Java adapter handles exactly one host-subagent callback")
    host_subagent = family["reserved_names"][reserved[0]]
    persistence = [n for n, r in family["reserved_names"].items() if r.get("selected_by") == "hook"]
    if len(persistence) != 1:
        raise SystemExit(f"agent_run dispatch reserves {persistence} for host persistence; the Java adapter handles exactly one")
    rq, _ = typed["agent.run"]
    run_entry = "ish_ffi_agent_run_completion_v2"
    if run_entry not in spec.header_text or "stream_handle" not in T.fields[rq]:
        raise SystemExit(f"ish.h has no {run_entry} or agent.run has no stream_handle")
    stream_ops = {k: (camel(f"agent.stream.{k}"), typed[f"agent.stream.{k}"][0]) for k in ("open", "next", "close")}
    model_type = T.fields[rq]["model"][1]
    provider_type = T.fields[model_type]["providers"][1].removeprefix("List<").removesuffix(">")
    tokens = {
        "@@BANNER@@": banner, "@@PKG@@": pkg, "@@HOST_SUBAGENT@@": reserved[0], "@@HOST_PERSISTENCE@@": persistence[0],
        "@@PERSISTENCE_FIELD@@": family["reserved_names"][persistence[0]]["declared_in"], "@@REGISTERED_FIELD@@": family["registered_field"],
        "@@DECLARED_FIELD@@": host_subagent["declared_in"], "@@SELECTED_BY@@": host_subagent["selected_by"],
        "@@SCHEMA_CONST@@": const_name("abi.schema"), "@@VALIDATE_CONST@@": const_name("abi.validate"),
        "@@NORMALIZE_CONST@@": const_name("model.cascade.normalize"), "@@NORMALIZE_OP@@": "model.cascade.normalize",
        "@@MODEL_TYPE@@": model_type, "@@PROVIDER_TYPE@@": provider_type, "@@SETTERS@@": setters_text(spec),
        "@@RUN_ENTRY@@": run_entry, "@@STREAM_FIELD@@": "stream_handle",
        "@@STREAM_OPEN@@": stream_ops["open"][0], "@@STREAM_OPEN_REQ@@": stream_ops["open"][1],
        "@@STREAM_NEXT@@": stream_ops["next"][0], "@@STREAM_NEXT_REQ@@": stream_ops["next"][1],
        "@@STREAM_CLOSE@@": stream_ops["close"][0], "@@STREAM_CLOSE_REQ@@": stream_ops["close"][1],
        "@@STREAM_FAILURE@@": T.fields[stream_ops["close"][1]]["failure"][1],
        "@@ABI_MAJOR@@": str(spec.ops_doc["abi_version"]["major"]), "@@ABI_MINOR@@": str(spec.ops_doc["abi_version"]["minor"]),
    }
    for needed in ("abi.schema", "abi.validate", "model.cascade.normalize"):
        if needed not in spec.ops:
            raise SystemExit(f"operation {needed} is gone from the manifest")

    def fill(text: str) -> str:
        for key in sorted(tokens, key=len, reverse=True):
            text = text.replace(key, tokens[key])
        return text

    return {
        f"{src}/IshClient.java": fill((TEMPLATES / "IshClient.java.tmpl").read_text(encoding="utf-8")),
        f"{src}/Agent.java": fill(AGENT.replace("@@AGENT_FORMS@@", java_forms.agent_forms())
                                   .replace("@@AGENT_REGISTRATION@@", java_forms.agent_registration())),
        **java_forms.files(fill, src), f"{src}/ModelCascade.java": fill(MODEL_CASCADE),
        f"{src}/DataPlanePolicyEngine.java": fill(POLICY_ENGINE), f"{src}/DataPlanePolicyError.java": fill(POLICY_ERROR),
        f"{src}/WorkflowStepCancellationToken.java": fill(STEP_TOKEN),
        f"{src}/ffi/NativeLocator.java": fill(NATIVE_LOCATOR), f"{src}/RustHandle.java": fill(RUST_HANDLE),
        "README.md": fill((TEMPLATES / "README.md.tmpl").read_text(encoding="utf-8")),
    }
