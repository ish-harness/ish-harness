#ifndef ISH_CORE_H
#define ISH_CORE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Pass operation and payload as UTF-8, NUL-terminated strings. The return
 * value is a JSON envelope: {"ok":true,"data":...} or {"ok":false,"error":"..."}.
 * Release every non-null response with ish_ffi_free. */
char *ish_ffi_call(const char *operation, const char *payload_json);
void ish_ffi_free(char *response);
/* Context document retrieval is implemented once in Rust and is available to
 * every binding through ish_ffi_call:
 *   context.document.inspect {handle,key}
 *   context.document.search {handle,key,query,limit?}
 *   context.document.compare {handle,key,queries:[{label,query}],limit_each?}
 *   context.document.read {handle,key,start_line?,end_line?,path?,full?}
 *   context.document.stats {handle,key}
 *   context.read_formatted {handle,key,start_line?,end_line?}
 *   context.search_formatted {handle,key,query,use_regex?,max_matches?}
 *   context.list_formatted {handle}
 *   context.storage.create {storage_dir}
 *   context.file.write {storage_dir,filename,content}
 *   context.file.read {storage_dir,filename}
 *   context.offload_output {output,max_bytes?,directory?,entity_name?,span_id?,preview_chars?}
 *   model.cacheable_text {content}
 *   context.agent_tools {handle,agent_name?,default_key?,storage_dir?}
 *   context.blackboard.action {handle,agent_name?,action,...}
 *   context.tool_action {handle,tool,agent_name?,...}
 * These operations detect JSON, YAML, code, Markdown, and text; paths and line
 * ranges in results refer to the original stored value. Large reads are
 * bounded unless full=true is explicitly requested. */
/* Returns ABI version 1.100 as 0x00010064. */
uint32_t ish_ffi_abi_version(void);
typedef void (*ish_stream_callback)(const char *event_json, void *user_data);
/* Host tool callback receives an invocation JSON object containing `name` and
 * `arguments`. It returns status 0 for success or nonzero for tool failure,
 * and sets result_utf8 to a NUL-terminated UTF-8 result owned by the host.
 * Rust copies the result before calling release_result exactly once. Both
 * callbacks and user_data must remain valid and thread-safe for the run. */
typedef int32_t (*ish_tool_callback)(const char *tool_name,
                                     const char *arguments_json,
                                     const char **result_utf8,
                                     void *user_data);
typedef void (*ish_tool_result_free_callback)(const char *result_utf8,
                                               void *user_data);
/* Storage callback responses are raw JSON values: get returns a record or
 * null, put any JSON value, put_if/delete booleans, and query an array.
 * The host callback and result-free callback must be thread-safe. */
typedef int32_t (*ish_storage_callback)(const char *request_json,
                                       const char **response_json,
                                       void *user_data);
typedef void (*ish_storage_result_free_callback)(const char *response_json,
                                                  void *user_data);
typedef void (*ish_storage_close_callback)(void *user_data);
/* Opens a Rust persistence handle backed by host storage callbacks. The
 * close callback runs once when the handle is closed and its last reference
 * is released. Free the returned envelope with ish_ffi_free. */
char *ish_ffi_persistence_open_connector(
    const char *options_json,
    ish_storage_callback on_storage,
    ish_storage_result_free_callback release_result,
    ish_storage_close_callback on_close,
    void *user_data);
/* Lifecycle request JSON contains {event, context, chunk}. Return 0 and set
 * result_context_json to a host-owned, NUL-terminated LifecycleContext JSON
 * value to apply mutations; return 1 for no change; any other status fails
 * the run. Rust calls release_context exactly once for each non-null result. */
typedef int32_t (*ish_lifecycle_callback)(const char *request_json,
                                         const char **result_context_json,
                                         void *user_data);
typedef void (*ish_lifecycle_result_free_callback)(const char *context_json,
                                                    void *user_data);
/* Host model callback receives HostModelRequest JSON (messages, tool schemas,
 * output_schema, and model options) and returns ModelResponse JSON. Return 0
 * on success; Rust calls release_model exactly once for each non-null result. */
typedef int32_t (*ish_model_callback)(const char *request_json,
                                      const char **response_json,
                                      void *user_data);
typedef void (*ish_model_result_free_callback)(const char *response_json,
                                                void *user_data);
typedef struct IshCancellationToken IshCancellationToken;
IshCancellationToken *ish_ffi_cancellation_token_new(void);
void ish_ffi_cancellation_token_cancel(const IshCancellationToken *token);
void ish_ffi_cancellation_token_free(IshCancellationToken *token);
/* Event JSON is valid only for the duration of the callback. */
char *ish_ffi_agent_stream(const char *payload_json, ish_stream_callback on_event, void *user_data);
/* Keep token alive until the call returns; it may be cancelled concurrently. */
char *ish_ffi_agent_stream_cancelable(const char *payload_json,
                                     ish_stream_callback on_event,
                                     void *user_data,
                                     const IshCancellationToken *token);
/* Cancellable non-stream run; model requests retain non-stream semantics. */
char *ish_ffi_agent_run_cancelable(const char *payload_json,
                                   const IshCancellationToken *token);
typedef int32_t (*ish_policy_check_callback)(const char *request_json, void *user_data);
/* The borrowed request contains calling_agent, source_tool, target_tool, and
 * payload_length. Return 1 to allow, 0 to deny, and any other value to fail
 * closed. The callback and user_data remain valid for this call and must be
 * safe for concurrent invocation. Do not unwind or re-enter ISH. */
char *ish_ffi_agent_run_with_policy(const char *payload_json,
                                    ish_policy_check_callback on_policy,
                                    void *user_data);
char *ish_ffi_agent_run_with_policy_cancelable(
    const char *payload_json,
    ish_policy_check_callback on_policy,
    void *user_data,
    const IshCancellationToken *token);
char *ish_ffi_agent_stream_with_policy(const char *payload_json,
                                       ish_stream_callback on_event,
                                       ish_policy_check_callback on_policy,
                                       void *user_data);
char *ish_ffi_agent_stream_with_policy_cancelable(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_check_callback on_policy,
    void *user_data,
    const IshCancellationToken *token);
typedef int32_t (*ish_policy_decision_callback)(const char *request_json,
                                               const char **result_json,
                                               void *user_data);
typedef void (*ish_policy_decision_free_callback)(const char *result_json,
                                                 void *user_data);
/* Decision callback returns a JSON bool or {"allowed":bool,"reason":string,
 * "sanitized_payload":string|null}. Rust validates the result and applies
 * sanitized replacements to resolved source references. The free callback
 * releases result_json after Rust copies it. Both callbacks and user_data must
 * remain valid and thread-safe for the duration of the run. */
/* Full callback entry points permit policy, host tools, and lifecycle hooks
 * together. Callback/release pairs are both non-null or both null. */
char *ish_ffi_agent_run_callbacks_v2(
    const char *payload_json,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    void *user_data);
char *ish_ffi_agent_run_callbacks_v2_cancelable(
    const char *payload_json,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    void *user_data,
    const IshCancellationToken *token);
char *ish_ffi_agent_stream_callbacks_v2(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    void *user_data);
char *ish_ffi_agent_stream_callbacks_v2_cancelable(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    void *user_data,
    const IshCancellationToken *token);
/* v3 adds a host model implementation callback to the complete run contract. */
char *ish_ffi_agent_run_callbacks_v3(
    const char *payload_json,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    ish_model_callback on_model,
    ish_model_result_free_callback release_model_result,
    void *user_data);
char *ish_ffi_agent_stream_callbacks_v3(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    ish_model_callback on_model,
    ish_model_result_free_callback release_model_result,
    void *user_data);
char *ish_ffi_agent_run_callbacks_v3_cancelable(
    const char *payload_json,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    ish_model_callback on_model,
    ish_model_result_free_callback release_model_result,
    void *user_data,
    const IshCancellationToken *token);
char *ish_ffi_agent_stream_callbacks_v3_cancelable(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_check_callback on_policy,
    ish_policy_decision_callback on_policy_decision,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    ish_lifecycle_callback on_lifecycle,
    ish_lifecycle_result_free_callback release_lifecycle_result,
    ish_model_callback on_model,
    ish_model_result_free_callback release_model_result,
    void *user_data,
    const IshCancellationToken *token);
char *ish_ffi_agent_run_with_policy_decision(const char *payload_json,
                                            ish_policy_decision_callback on_policy,
                                            ish_policy_decision_free_callback release_result,
                                            void *user_data);
char *ish_ffi_agent_run_with_policy_decision_cancelable(
    const char *payload_json,
    ish_policy_decision_callback on_policy,
    ish_policy_decision_free_callback release_result,
    void *user_data,
    const IshCancellationToken *token);
char *ish_ffi_agent_stream_with_policy_decision(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_decision_callback on_policy,
    ish_policy_decision_free_callback release_result,
    void *user_data);
char *ish_ffi_agent_stream_with_policy_decision_cancelable(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_decision_callback on_policy,
    ish_policy_decision_free_callback release_result,
    void *user_data,
    const IshCancellationToken *token);
/* Combined policy-decision and host-tool execution. Both callback families
 * share user_data and must remain valid and thread-safe until return. */
char *ish_ffi_agent_run_with_policy_decision_and_tools(
    const char *payload_json,
    ish_policy_decision_callback on_policy,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    void *user_data);
char *ish_ffi_agent_run_with_policy_decision_and_tools_cancelable(
    const char *payload_json,
    ish_policy_decision_callback on_policy,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    void *user_data,
    const IshCancellationToken *token);
char *ish_ffi_agent_stream_with_policy_decision_and_tools(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_decision_callback on_policy,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    void *user_data);
char *ish_ffi_agent_stream_with_policy_decision_and_tools_cancelable(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_policy_decision_callback on_policy,
    ish_policy_decision_free_callback release_policy_result,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_tool_result,
    void *user_data,
    const IshCancellationToken *token);
/* Host-language tools are tool objects without an `operation` field in the
 * agent.run JSON request. Rust owns the loop and dispatches those tools to the
 * callbacks below. */
char *ish_ffi_agent_run_with_tools(const char *payload_json,
                                   ish_tool_callback on_tool,
                                   ish_tool_result_free_callback release_result,
                                   void *user_data);
char *ish_ffi_agent_run_with_tools_cancelable(
    const char *payload_json,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_result,
    void *user_data,
    const IshCancellationToken *token);
char *ish_ffi_agent_stream_with_tools(const char *payload_json,
                                      ish_stream_callback on_event,
                                      ish_tool_callback on_tool,
                                      ish_tool_result_free_callback release_result,
                                      void *user_data);
char *ish_ffi_agent_stream_with_tools_cancelable(
    const char *payload_json,
    ish_stream_callback on_event,
    ish_tool_callback on_tool,
    ish_tool_result_free_callback release_result,
    void *user_data,
    const IshCancellationToken *token);

/* Run a Rust-owned declarative graph. Step callbacks receive the named
 * handler and JSON input and return a JSON result. They may run concurrently
 * on Tokio workers and must be thread-safe. */
char *ish_ffi_workflow_graph_run(
    const char *request_json,
    ish_tool_callback on_step,
    ish_tool_result_free_callback release_result,
    void *user_data);
/* Run one durable callback step. Rust owns prepare/replay/approval, retry and
 * backoff, elapsed timing, and terminal persistence. The callback receives
 * (step_name, input_json); request_json includes handle, workflow_id,
 * step_name, step_key, input, and optional retry/approval settings. */
char *ish_ffi_workflow_callback_step_run(
    const char *request_json,
    ish_tool_callback on_step,
    ish_tool_result_free_callback release_result,
    void *user_data,
    const IshCancellationToken *token);
/* Rust owns intent timestamps, idempotency, replay, status reconciliation,
 * and final transitions. The callback receives tool_name and JSON input.
 * Status lookup uses tool_name "__ish_status_lookup" with
 * {"idempotency_key": ...}; return JSON null for a confirmed miss. */
char *ish_ffi_transactional_side_effect_run(
    const char *request_json,
    ish_tool_callback on_callback,
    ish_tool_result_free_callback release_result,
    void *user_data);

#ifdef __cplusplus
}
#endif
#endif
