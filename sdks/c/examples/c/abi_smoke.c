#include "ish.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#if defined(_WIN32)
#include <windows.h>
typedef HMODULE ish_library;
#define ISH_OPEN(path) LoadLibraryA(path)
#define ISH_SYMBOL(library, name) GetProcAddress(library, name)
#define ISH_CLOSE(library) FreeLibrary(library)
#define LOAD_FUNCTION(target, type, library, symbol)                            \
    do {                                                                        \
        (target) = (type)ISH_SYMBOL((library), (symbol));                       \
        if ((target) == NULL) {                                                 \
            fprintf(stderr, "missing ISH ABI symbol: %s\n", (symbol));         \
            ISH_CLOSE(library);                                                 \
            return 1;                                                           \
        }                                                                       \
    } while (0)
#else
#include <dlfcn.h>
typedef void *ish_library;
#define ISH_OPEN(path) dlopen(path, RTLD_NOW | RTLD_LOCAL)
#define ISH_SYMBOL(library, name) dlsym(library, name)
#define ISH_CLOSE(library) dlclose(library)
#define LOAD_FUNCTION(target, type, library, symbol)                            \
    do {                                                                        \
        void *address = ISH_SYMBOL((library), (symbol));                        \
        if (address == NULL) {                                                  \
            fprintf(stderr, "missing ISH ABI symbol: %s\n", (symbol));         \
            ISH_CLOSE(library);                                                 \
            return 1;                                                           \
        }                                                                       \
        memcpy(&(target), &address, sizeof(target));                            \
    } while (0)
#endif

typedef uint32_t (*ish_version_fn)(void);
typedef char *(*ish_call_fn)(const char *, const char *);
typedef void (*ish_free_fn)(char *);
typedef char *(*ish_policy_run_fn)(const char *, ish_policy_check_callback, void *);
typedef char *(*ish_stream_policy_fn)(const char *, ish_stream_callback,
                                      ish_policy_check_callback, void *);
typedef IshCancellationToken *(*ish_cancel_new_fn)(void);
typedef void (*ish_cancel_fn)(const IshCancellationToken *);
typedef void (*ish_cancel_free_fn)(IshCancellationToken *);
typedef char *(*ish_cancelable_stream_fn)(const char *, ish_stream_callback,
                                          void *, const IshCancellationToken *);
typedef char *(*ish_policy_cancelable_stream_fn)(
    const char *, ish_stream_callback, ish_policy_check_callback, void *,
    const IshCancellationToken *);
typedef char *(*ish_run_with_tools_fn)(const char *, ish_tool_callback,
                                       ish_tool_result_free_callback, void *);
typedef char *(*ish_stream_with_tools_cancelable_fn)(
    const char *, ish_stream_callback, ish_tool_callback,
    ish_tool_result_free_callback, void *, const IshCancellationToken *);

static void ignore_event(const char *event_json, void *user_data) {
    (void)event_json;
    (void)user_data;
}

static int32_t allow_policy(const char *request_json, void *user_data) {
    int *calls = (int *)user_data;
    if (request_json != NULL && calls != NULL) {
        *calls += 1;
    }
    return 1;
}

static int32_t unused_tool_callback(const char *tool_name,
                                    const char *arguments_json,
                                    const char **result_utf8,
                                    void *user_data) {
    (void)tool_name;
    (void)arguments_json;
    (void)user_data;
    char *result = (char *)malloc(1);
    if (result == NULL) return 1;
    result[0] = '\0';
    *result_utf8 = result;
    return 0;
}

static void unused_tool_result_free(const char *result_utf8, void *user_data) {
    (void)user_data;
    free((void *)result_utf8);
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s PATH_TO_ISH_SHARED_LIBRARY\n", argv[0]);
        return 2;
    }

    ish_library library = ISH_OPEN(argv[1]);
    if (library == NULL) {
        fprintf(stderr, "could not load ISH library: %s\n", argv[1]);
        return 1;
    }

    ish_version_fn abi_version = NULL;
    ish_call_fn call = NULL;
    ish_free_fn free_response = NULL;
    ish_policy_run_fn run_with_policy = NULL;
    ish_stream_policy_fn stream_with_policy = NULL;
    ish_cancel_new_fn cancellation_new = NULL;
    ish_cancel_fn cancellation_cancel = NULL;
    ish_cancel_free_fn cancellation_free = NULL;
    ish_cancelable_stream_fn stream_cancelable = NULL;
    ish_policy_cancelable_stream_fn stream_policy_cancelable = NULL;
    ish_run_with_tools_fn run_with_tools = NULL;
    ish_stream_with_tools_cancelable_fn stream_tools_cancelable = NULL;
    LOAD_FUNCTION(abi_version, ish_version_fn, library, "ish_ffi_abi_version");
    LOAD_FUNCTION(call, ish_call_fn, library, "ish_ffi_call");
    LOAD_FUNCTION(free_response, ish_free_fn, library, "ish_ffi_free");
    LOAD_FUNCTION(run_with_policy, ish_policy_run_fn, library,
                  "ish_ffi_agent_run_with_policy");
    LOAD_FUNCTION(stream_with_policy, ish_stream_policy_fn, library,
                  "ish_ffi_agent_stream_with_policy");
    LOAD_FUNCTION(cancellation_new, ish_cancel_new_fn, library,
                  "ish_ffi_cancellation_token_new");
    LOAD_FUNCTION(cancellation_cancel, ish_cancel_fn, library,
                  "ish_ffi_cancellation_token_cancel");
    LOAD_FUNCTION(cancellation_free, ish_cancel_free_fn, library,
                  "ish_ffi_cancellation_token_free");
    LOAD_FUNCTION(stream_cancelable, ish_cancelable_stream_fn, library,
                  "ish_ffi_agent_stream_cancelable");
    LOAD_FUNCTION(stream_policy_cancelable, ish_policy_cancelable_stream_fn,
                  library, "ish_ffi_agent_stream_with_policy_cancelable");
    LOAD_FUNCTION(run_with_tools, ish_run_with_tools_fn, library,
                  "ish_ffi_agent_run_with_tools");
    LOAD_FUNCTION(stream_tools_cancelable, ish_stream_with_tools_cancelable_fn,
                  library, "ish_ffi_agent_stream_with_tools_cancelable");
    (void)stream_tools_cancelable;

    uint32_t version = abi_version();
    if ((version >> 16) != ISH_ABI_VERSION_MAJOR ||
        version < ((uint32_t)ISH_ABI_VERSION_MAJOR << 16 | ISH_ABI_VERSION_MINOR)) {
        fprintf(stderr, "unsupported ISH ABI version: 0x%08x\n", version);
        ISH_CLOSE(library);
        return 1;
    }
    char expected_abi_version[32];
    (void)snprintf(expected_abi_version, sizeof(expected_abi_version),
                   "\"abi_version\":\"%u.%u\"",
                   (unsigned)(version >> 16), (unsigned)(version & 0xffffu));

    IshCancellationToken *token = NULL;
    int policy_calls = 0;
    char *response = call("abi.schema", "{}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, expected_abi_version) == NULL ||
        strstr(response, "\"operations\"") == NULL ||
        strstr(response, "\"agent.run\"") == NULL ||
        strstr(response, "\"agent.resume.plan\"") == NULL ||
        strstr(response, "\"runner.checkpoint.get\"") == NULL ||
        strstr(response, "\"runner.checkpoint.reconcile\"") == NULL ||
        strstr(response, "\"abi.schema\"") == NULL ||
        strstr(response, "\"eval.diff\"") == NULL ||
        strstr(response, "\"eval.quality_gate\"") == NULL ||
        strstr(response, "\"eval.aggregate_by_tag\"") == NULL ||
        strstr(response, "\"eval.suite\"") == NULL ||
        strstr(response, "\"eval.run.save\"") == NULL ||
        strstr(response, "\"eval.run.get\"") == NULL ||
        strstr(response, "\"eval.run.list\"") == NULL ||
        strstr(response, "\"trace.context.parse\"") == NULL ||
        strstr(response, "\"trace.context.child\"") == NULL ||
        strstr(response, "\"sandbox.wasm.execute\"") == NULL) {
        fprintf(stderr, "unexpected ISH schema catalog: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = run_with_tools("{", unused_tool_callback,
                              unused_tool_result_free, NULL);
    if (response == NULL || strstr(response, "\"ok\":false") == NULL ||
        strstr(response, "Invalid JSON payload") == NULL) {
        fprintf(stderr, "unexpected host-tool callback ABI response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call(
        "sandbox.wasm.execute",
        "{\"profile\":{\"required_isolation\":\"runtime\",\"limits\":{\"wall_time_ms\":1000,\"memory_bytes\":131072,\"output_bytes\":64}},"
        "\"module\":\"AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL\",\"fuel_limit\":100000}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"exit_code\":0") == NULL ||
        strstr(response, "\"timed_out\":false") == NULL) {
        fprintf(stderr, "WASI execution failed through the C ABI: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("eval.aggregate_by_tag", "{\"artifact\":{}} ");
    if (response == NULL || strstr(response, "\"ok\":false") == NULL ||
        strstr(response, "version 2") == NULL) {
        fprintf(stderr, "eval.aggregate_by_tag was not dispatched through the C ABI: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("trace.context.parse",
                    "{\"traceparent\":\"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\",\"tracestate\":\"vendor=value\"}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"trace_id\":\"4bf92f3577b34da6a3ce929d0e0e4736\"") == NULL ||
        strstr(response, "\"parent_id\":\"00f067aa0ba902b7\"") == NULL ||
        strstr(response, "\"tracestate\":\"vendor=value\"") == NULL) {
        fprintf(stderr, "trace context parse failed through the C ABI: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("trace.context.child",
                    "{\"parent\":{\"traceparent\":\"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\",\"tracestate\":\"vendor=value\"},\"child_span_id\":\"b7ad6b7169203331\"}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"trace_id\":\"4bf92f3577b34da6a3ce929d0e0e4736\"") == NULL ||
        strstr(response, "\"parent_id\":\"b7ad6b7169203331\"") == NULL ||
        strstr(response, "\"parent_id\":\"00f067aa0ba902b7\"") != NULL) {
        fprintf(stderr, "trace context child derivation failed through the C ABI: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("sandbox.assess",
                    "{\"profile\":{},\"capabilities\":{\"write_roots\":true,"
                    "\"deny_network\":true}} ");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"accepted\":true") == NULL) {
        fprintf(stderr, "sandbox profile assessment failed through the C ABI: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("eval.quality_gate", "{\"artifact\":{},\"policy\":{}}");
    if (response == NULL || strstr(response, "\"ok\":false") == NULL ||
        strstr(response, "version 2") == NULL) {
        fprintf(stderr, "eval.quality_gate was not dispatched through the C ABI: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("eval.diff",
                    "{\"before_artifact\":{\"artifact_version\":1},\"after_artifact\":{\"artifact_version\":1}}");
    if (response == NULL || strstr(response, "\"ok\":false") == NULL ||
        strstr(response, "must be version 2") == NULL) {
        fprintf(stderr, "eval.diff was not dispatched through the C ABI: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call(
        "workflow.step_decision",
        "{\"status\":\"running\",\"input\":{\"step\":1},"
        "\"stored_input\":{\"step\":1}}"
    );
    if (response == NULL || strstr(response, "\"decision\":\"unresolved\"") == NULL ||
        strstr(response, "\"status\":\"running\"") == NULL) {
        fprintf(stderr, "workflow recovery decision did not fail closed: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    /* Exercise the generic C operation surface for persistent mailboxes. */
    char mailbox_path[256];
    char mailbox_handle[64];
    snprintf(mailbox_path, sizeof(mailbox_path), "ish_abi_smoke_mailbox_%u.sqlite",
             (unsigned)version);
    remove(mailbox_path);
    char mailbox_open_payload[512];
    snprintf(mailbox_open_payload, sizeof(mailbox_open_payload),
             "{\"path\":\"%s\",\"max_queue_messages\":2}", mailbox_path);
    response = call("events.mailbox.create", mailbox_open_payload);
    char *handle_field = response == NULL ? NULL : strstr(response, "\"handle\":\"");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        handle_field == NULL) {
        fprintf(stderr, "could not open C ABI durable mailbox: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    handle_field += strlen("\"handle\":\"");
    char *handle_end = strchr(handle_field, '"');
    size_t handle_length = handle_end == NULL ? 0 : (size_t)(handle_end - handle_field);
    if (handle_length == 0 || handle_length >= sizeof(mailbox_handle)) {
        fprintf(stderr, "invalid durable mailbox handle response: %s\n", response);
        free_response(response);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    memcpy(mailbox_handle, handle_field, handle_length);
    mailbox_handle[handle_length] = '\0';
    free_response(response);

    char mailbox_request[512];
    snprintf(mailbox_request, sizeof(mailbox_request),
             "{\"handle\":\"%s\",\"topic\":\"c.smoke\",\"payload\":\"durable\"}",
             mailbox_handle);
    char mailbox_close_request[256];
    snprintf(mailbox_close_request, sizeof(mailbox_close_request), "{\"handle\":\"%s\"}", mailbox_handle);
    response = call("events.mailbox.send", mailbox_request);
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"sequence\":1") == NULL) {
        fprintf(stderr, "unexpected durable mailbox send response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);
    response = call("events.durable_mailbox.claim",
                    "{\"handle\":\"invalid\",\"lease_seconds\":30}");
    if (response == NULL || strstr(response, "\"ok\":false") == NULL) {
        fprintf(stderr, "durable mailbox claim accepted an invalid handle: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);
    snprintf(mailbox_request, sizeof(mailbox_request), "{\"handle\":\"%s\"}",
             mailbox_handle);
    response = call("events.durable_mailbox.claim", mailbox_request);
    char *token_field = response == NULL ? NULL : strstr(response, "\"lease_token\":\"");
    if (response == NULL || strstr(response, "\"seq\":1") == NULL ||
        token_field == NULL) {
        fprintf(stderr, "unexpected durable mailbox claim response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    token_field += strlen("\"lease_token\":\"");
    char *token_end = strchr(token_field, '"');
    size_t token_length = token_end == NULL ? 0 : (size_t)(token_end - token_field);
    if (token_length == 0 || token_length >= 64) {
        fprintf(stderr, "invalid durable mailbox lease token: %s\n", response);
        free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    char lease_token[64];
    memcpy(lease_token, token_field, token_length);
    lease_token[token_length] = '\0';
    free_response(response);
    snprintf(mailbox_request, sizeof(mailbox_request),
             "{\"handle\":\"%s\",\"seq\":1,\"lease_token\":\"%s\"}",
             mailbox_handle, lease_token);
    response = call("events.durable_mailbox.ack", mailbox_request);
    if (response == NULL || strstr(response, "\"acknowledged\":true") == NULL) {
        fprintf(stderr, "unexpected durable mailbox ack response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);
    snprintf(mailbox_request, sizeof(mailbox_request),
             "{\"handle\":\"%s\",\"topic\":\"c.smoke\",\"payload\":\"legacy-pop\"}",
             mailbox_handle);
    response = call("events.mailbox.send", mailbox_request);
    if (response == NULL || strstr(response, "\"sequence\":2") == NULL) {
        fprintf(stderr, "unexpected durable mailbox second send response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);
    snprintf(mailbox_request, sizeof(mailbox_request), "{\"handle\":\"%s\"}",
             mailbox_handle);
    response = call("events.mailbox.stats", mailbox_request);
    if (response == NULL || strstr(response, "\"len\":1") == NULL) {
        fprintf(stderr, "unexpected durable mailbox stats response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);
    response = call("events.mailbox.pop", mailbox_request);
    if (response == NULL || strstr(response, "\"seq\":2") == NULL ||
        strstr(response, "\"topic\":\"c.smoke\"") == NULL) {
        fprintf(stderr, "unexpected durable mailbox pop response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        call("handle.close", mailbox_close_request);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);
    response = call("handle.close", mailbox_close_request);
    if (response == NULL || strstr(response, "\"closed\":true") == NULL) {
        fprintf(stderr, "unexpected durable mailbox close response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) free_response(response);
        remove(mailbox_path);
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);
    remove(mailbox_path);
    char mailbox_wal[280];
    char mailbox_shm[280];
    snprintf(mailbox_wal, sizeof(mailbox_wal), "%s-wal", mailbox_path);
    snprintf(mailbox_shm, sizeof(mailbox_shm), "%s-shm", mailbox_path);
    remove(mailbox_wal);
    remove(mailbox_shm);

    token = cancellation_new();
    if (token == NULL) {
        fprintf(stderr, "could not allocate policy cancellation token\n");
        ISH_CLOSE(library);
        return 1;
    }
    cancellation_cancel(token);
    policy_calls = 0;
    response = stream_policy_cancelable("{}", ignore_event, allow_policy,
                                        &policy_calls, token);
    cancellation_free(token);
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"stop_reason\":\"cancelled\"") == NULL ||
        policy_calls != 0) {
        fprintf(stderr, "expected pre-cancelled policy stream response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    token = cancellation_new();
    if (token == NULL) {
        fprintf(stderr, "could not allocate cancellation token\n");
        ISH_CLOSE(library);
        return 1;
    }
    cancellation_cancel(token);
    response = stream_cancelable("{}", ignore_event, NULL, token);
    cancellation_free(token);
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"stop_reason\":\"cancelled\"") == NULL) {
        fprintf(stderr, "expected pre-cancelled stream response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = stream_with_policy("{", NULL, allow_policy, NULL);
    if (response == NULL || strstr(response, "\"ok\":false") == NULL ||
        strstr(response, "on_event and on_policy callbacks are required") == NULL) {
        fprintf(stderr, "unexpected combined callback validation response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    policy_calls = 0;
    response = run_with_policy("{", allow_policy, &policy_calls);
    if (response == NULL || strstr(response, "\"ok\":false") == NULL ||
        strstr(response, "Invalid JSON payload") == NULL || policy_calls != 0) {
        fprintf(stderr, "unexpected policy callback error response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("abi.schema", "{\"operation\":\"agent.run\"}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, expected_abi_version) == NULL ||
        strstr(response, "\"request_schema\"") == NULL ||
        strstr(response, "\"response_schema\"") == NULL) {
        fprintf(stderr, "unexpected ISH schema response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("abi.schema", "{\"operation\":\"agent.resume.plan\"}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"request_schema\"") == NULL ||
        strstr(response, "\"response_schema\"") == NULL) {
        fprintf(stderr, "unexpected resume-plan schema response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("agent.resume.plan",
                    "{\"snapshot\":{\"snapshot_id\":\"s\",\"status\":\"pending_approval\",\"history_json\":\"[]\",\"pending_actions_json\":\"[{\\\"id\\\":\\\"c1\\\",\\\"name\\\":\\\"write\\\",\\\"arguments\\\":{}}]\"},\"approved\":true}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"status\":\"resumed\"") == NULL ||
        strstr(response, "\"snapshot_id\":\"s\"") == NULL) {
        fprintf(stderr, "unexpected resume-plan response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("abi.validate",
                    "{\"operation\":\"crypto.sha256\",\"payload\":{\"text\":\"abc\"}}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"schema_available\":true") == NULL ||
        strstr(response, "\"valid\":true") == NULL) {
        fprintf(stderr, "unexpected valid-payload response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("abi.validate",
                    "{\"operation\":\"crypto.sha256\",\"payload\":{\"text\":7}}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"schema_available\":true") == NULL ||
        strstr(response, "\"valid\":false") == NULL ||
        strstr(response, "$.text") == NULL) {
        fprintf(stderr, "unexpected invalid-payload response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("abi.validate", "{\"operation\":\"agent.run\",\"payload\":{}}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"schema_available\":true") == NULL ||
        strstr(response, "\"valid\":true") == NULL) {
        fprintf(stderr, "unexpected valid agent payload response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("abi.validate",
                    "{\"operation\":\"agent.run\",\"payload\":{\"tools\":[{\"name\":\"lookup\",\"description\":\"Look up\",\"parameters\":\"\"}]}}");
    if (response == NULL || strstr(response, "\"schema_available\":true") == NULL ||
        strstr(response, "\"valid\":true") == NULL) {
        fprintf(stderr, "unexpected nested validation response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("crypto.sha256", "{\"text\":\"abc\"}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response,
               "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad") ==
            NULL) {
        fprintf(stderr, "unexpected ISH success response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("mcp.client.catalog_page",
                    "{\"result\":{\"tools\":[{\"name\":\"lookup\",\"description\":\"Look up\",\"parameters\":\"\"}],\"nextCursor\":\"opaque\"},\"kind\":\"tools\"}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"name\":\"lookup\"") == NULL ||
        strstr(response, "\"next_cursor\":\"opaque\"") == NULL) {
        fprintf(stderr, "unexpected MCP catalog-page response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("mcp.client.catalog_continue",
                    "{\"next_cursor\":\"opaque\",\"seen_cursors\":[],\"pages_returned\":1}");
    if (response == NULL || strstr(response, "\"ok\":true") == NULL ||
        strstr(response, "\"continue\":true") == NULL) {
        fprintf(stderr, "unexpected MCP catalog-continuation response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    response = call("operation.does_not_exist", "{}");
    if (response == NULL || strstr(response, "\"ok\":false") == NULL ||
        strstr(response, "Unknown operation") == NULL) {
        fprintf(stderr, "unexpected ISH error response: %s\n",
                response == NULL ? "(null)" : response);
        if (response != NULL) {
            free_response(response);
        }
        ISH_CLOSE(library);
        return 1;
    }
    free_response(response);

    ISH_CLOSE(library);
    puts("ISH C ABI smoke check passed");
    return 0;
}
