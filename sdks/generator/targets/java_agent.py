"""Java target, part 2: the agent-run adapter and the other host-side bindings (IshClient, Agent, ModelCascade,
NativeLocator).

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

# Setters are generated from the `agent.run` request schema: one per property, named by camelCase of the wire key.
TOP_SKIP = {"tools", "workflows", "subagents", "model", "host_persistence"}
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
        L.append('      IshClient.AgentRules.required("value", value);')
    if jt in ("String", "boolean", "long", "double"):
        L.append(f'      {target}.put("{key}", value);')
    elif jt == "JsonNode":
        L.append(f'      {target}.set("{key}", value.deepCopy());')
    else:
        L.append(f'      {target}.set("{key}", JSON.valueToTree(value));')
    return L + ["      return this;", "    }", ""]


def tool_class(spec) -> str:
    """`IshClient.Tool`: Rust's agent.run tool descriptor (one fluent setter and one getter per schema property) plus the host
    executor and the Rust-backed methods (tool.openai_tool, tool.accepts_secret_path)."""
    props = spec.schemas["agent.run"]["request_schema"]["properties"]["tools"]["items"]["properties"]
    props = {**props, "output_schema": {"type": "object"}}
    known = ", ".join(f'"{key}"' for key in props)
    L = ["  /** One tool or workflow of an agent.run request: Rust's tool descriptor (a fluent setter and a getter per field) plus an",
         "   * optional host executor. With an executor ({@link #execute} or {@link #executeAsync}) the host serves the tool and Rust ignores",
         "   * its operation; without one Rust runs the operation. Register it with {@link AgentRequest#addTool(Tool)} or",
         "   * {@link AgentRequest#addWorkflow(Tool)}. */",
         "  public static final class Tool {",
         f"    private static final Set<String> FIELDS = Set.of({known});",
         "    private final ObjectNode value = JSON.createObjectNode();",
         "    private CancellableToolHandler handler;", "",
         "    public Tool(String name) {", '      value.put("name", IshClient.AgentRules.required("name", name));', "    }", ""]
    for key in props:
        method = camel_key(key)
        jt, _ = java_kind(key, props[key])
        if jt == "java.util.Collection<String>":
            jt = "List<String>"
        if key == "name":
            L += ["    public String name() {", '      return value.get("name").asText();', "    }", ""]
            continue
        boxed = {"boolean": "Boolean", "long": "Long", "double": "Double"}.get(jt, jt)
        L.append(f"    /** Sets {key}. */")
        L.append(f"    public Tool {method}({jt} item) {{")
        if jt == "String":
            L.append(f'      value.put("{key}", IshClient.AgentRules.required("{key}", item));')
        elif jt in ("boolean", "long", "double"):
            L.append(f'      value.put("{key}", item);')
        elif jt == "JsonNode":
            L.append(f'      value.set("{key}", IshClient.AgentRules.required("{key}", item).deepCopy());')
        else:
            L.append(f'      value.set("{key}", JSON.valueToTree(IshClient.AgentRules.required("{key}", item)));')
        L += ["      return this;", "    }", ""]
        L.append(f"    /** The {key}, or null when unset. */")
        L.append(f"    public {boxed} {method}() {{")
        L.append(f'      JsonNode node = value.get("{key}");')
        conv = {"String": "node.asText()", "boolean": "node.asBoolean()", "long": "node.asLong()", "double": "node.asDouble()",
                "JsonNode": "node.deepCopy()"}.get(jt, "JSON.convertValue(node, new com.fasterxml.jackson.core.type.TypeReference<List<String>>() {})")
        L += [f"      return node == null ? null : {conv};", "    }", ""]
    L.append((TEMPLATES / "ToolTail.java.tmpl").read_text(encoding="utf-8").rstrip("\n"))
    return "\n".join(L)


def setters_text(spec) -> str:
    props = spec.schemas["agent.run"]["request_schema"]["properties"]
    top = {key: camel_key(key) for key in props if key not in TOP_SKIP}
    L = ["    // schema-derived:begin"]
    defs = spec.schemas["agent.run"]["request_schema"].get("$defs", {})
    for key, method in top.items():
        ref = props[key].get("$ref", "").removeprefix("#/$defs/")
        if defs.get(ref, {}).get("x-ish-string-shorthand"):
            # a value type with a string shorthand: the type, a JSON node, or the bare string Rust resolves (agent.run)
            member = defs[ref]["x-ish-string-shorthand"]
            L += setter(method, key, ref, False, "top") + setter(method, key, "JsonNode", False, "top")
            L += [f"    /** Sets {key} by {member}: the shorthand of {{\"{member}\": &lt;string&gt;}}, which Rust resolves (agent.run). */",
                  f"    public AgentRequest {method}(String {member}) {{",
                  f'      return {method}(JSON.getNodeFactory().textNode(IshClient.AgentRules.required("{member}", {member})));', "    }", ""]
            continue
        jt, nullable = java_kind(key, props[key])
        L += setter(method, key, jt, nullable, "top")
        if jt == "java.util.Collection<JsonNode>":
            L += setter(method, key, "JsonNode", nullable, "top")  # an ArrayNode is a JsonNode, not a Collection
    L.append("    // schema-derived:end")
    return "\n".join(L)


# ------------------------------------------------------------------------------------------------------------------
# NativeLocator (NativeLocator.java, package-private)
# ------------------------------------------------------------------------------------------------------------------

NATIVE_LOCATOR = native_library.java("@@BANNER@@", "@@PKG@@")

# ------------------------------------------------------------------------------------------------------------------
# DataPlanePolicyError, ModelCascade, Agent
# ------------------------------------------------------------------------------------------------------------------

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

  /** Normalises providers (Rust @@NORMALIZE_OP@@) on the process-wide native library. */
  public ModelCascade(List<JsonNode> providers) {
    IshClient.AgentRules.required("providers", providers);
    for (JsonNode provider : providers) IshClient.AgentRules.required("provider", provider);
    JsonNode normalized = Functions.abiInvoke(OpNames.@@NORMALIZE_CONST@@, JSON.valueToTree(Map.of("providers", providers)));
    normalized.path("providers").forEach(item -> this.providers.add(item.deepCopy()));
  }

  public ModelCascade(JsonNode... providers) {
    this(List.of(providers));
  }

  /** Rust's normalized provider objects (the `providers` of the model configuration). */
  public List<JsonNode> providers() {
    List<JsonNode> copy = new java.util.ArrayList<>();
    providers.forEach(item -> copy.add(item.deepCopy()));
    return copy;
  }

  /** The `model` object of an agent request. */
  public ObjectNode toModelConfig() {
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
public final class Agent {
  private final IshClient client;
  private final IshClient.AgentRequest request;

  public Agent(IshClient client, IshClient.AgentRequest request) {
    this.client = Functions.requireClient(client);
    this.request = IshClient.AgentRules.required("request", request);
  }

  /** The agent's name (its request's agent_name), or null when it has none. */
  String agentName() {
    return request.toJson().path("agent_name").isTextual() ? request.toJson().get("agent_name").asText() : null;
  }

@@AGENT_FORMS@@
@@AGENT_REGISTRATION@@
  /** The resume claim Rust keeps for a snapshot of this agent's persistence store (persistence.snapshot.get_resume_claim on
   * the request's persistence_handle), or null when there is none. */
  public PersistenceSnapshotGetResumeClaimResponseClaim getResumeClaim(String snapshotId) {
    return client.persistenceSnapshotGetResumeClaim(PersistenceSnapshotGetResumeClaimRequest.builder().handle(persistenceHandle())
        .snapshotId(IshClient.AgentRules.required("snapshotId", snapshotId)).build()).claim();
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
    return request.withUserPrompt(IshClient.AgentRules.required("prompt", prompt));
  }
}
"""

RUST_HANDLE = """\
@@BANNER@@
package @@PKG@@;

/** Marks a generated facade that owns a Rust handle (package-private: the public API names each facade's own type). */
interface RustHandle {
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
    stream_ops = {k: (camel(f"agent.stream.{k}"), typed[f"agent.stream.{k}"][0]) for k in ("open", "advance", "event", "result", "close")}
    model_type = T.fields[rq]["model"][1]
    provider_type = T.fields[model_type]["providers"][1].removeprefix("List<").removesuffix(">")
    tokens = {
        "@@SUBAGENT_CLASSES@@": (TEMPLATES / "Subagents.java.txt").read_text(encoding="utf-8").rstrip("\n"),
        "@@BANNER@@": banner, "@@PKG@@": pkg, "@@HOST_SUBAGENT@@": reserved[0], "@@HOST_PERSISTENCE@@": persistence[0],
        "@@PERSISTENCE_FIELD@@": family["reserved_names"][persistence[0]]["declared_in"], "@@REGISTERED_FIELD@@": family["registered_field"],
        "@@DECLARED_FIELD@@": host_subagent["declared_in"], "@@SELECTED_BY@@": host_subagent["selected_by"],
        "@@SCHEMA_CONST@@": const_name("abi.schema"), "@@VALIDATE_CONST@@": const_name("abi.validate"),
        "@@NORMALIZE_CONST@@": const_name("model.cascade.normalize"), "@@NORMALIZE_OP@@": "model.cascade.normalize",
        "@@MODEL_TYPE@@": model_type, "@@PROVIDER_TYPE@@": provider_type, "@@SETTERS@@": setters_text(spec), "@@TOOL_CLASS@@": tool_class(spec),
        "@@RUN_ENTRY@@": run_entry, "@@STREAM_FIELD@@": "stream_handle",
        "@@STREAM_OPEN@@": stream_ops["open"][0], "@@STREAM_OPEN_REQ@@": stream_ops["open"][1],
        "@@STREAM_ADVANCE@@": stream_ops["advance"][0], "@@STREAM_ADVANCE_REQ@@": stream_ops["advance"][1],
        "@@STREAM_EVENT@@": stream_ops["event"][0], "@@STREAM_EVENT_REQ@@": stream_ops["event"][1],
        "@@STREAM_RESULT@@": stream_ops["result"][0], "@@STREAM_RESULT_REQ@@": stream_ops["result"][1],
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
        f"{src}/Agent.java": fill(AGENT.replace("@@AGENT_FORMS@@", java_forms.agent_forms(spec))
                                   .replace("@@AGENT_REGISTRATION@@", java_forms.agent_registration(spec))),
        **java_forms.files(fill, src, spec), f"{src}/ModelCascade.java": fill(MODEL_CASCADE),
        f"{src}/DataPlanePolicyError.java": fill(POLICY_ERROR),
        f"{src}/NativeLocator.java": fill(NATIVE_LOCATOR), f"{src}/RustHandle.java": fill(RUST_HANDLE),
        "README.md": fill((TEMPLATES / "README.md.tmpl").read_text(encoding="utf-8")),
    }
