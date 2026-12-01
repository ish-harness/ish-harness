#include "bridge.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
typedef HMODULE ish_dl_handle;
#else
#include <dlfcn.h>
typedef void *ish_dl_handle;
#endif

typedef uint32_t (*fn_abi_version)(void);
typedef char *(*fn_call)(const char *, const char *);
typedef void (*fn_free)(char *);
typedef char *(*fn_open_storage_connector)(const char *,
                                          int32_t (*)(const char *, const char **, void *),
                                          void (*)(const char *, void *),
                                          void (*)(void *), void *);
typedef char *(*fn_workflow_graph_run)(const char *, ish_tool_callback,
                                       ish_tool_result_free_callback, void *);
typedef char *(*fn_workflow_callback_step_run)(const char *, ish_tool_callback,
                                               ish_tool_result_free_callback, void *,
                                               const IshCancellationToken *);
typedef char *(*fn_transactional_side_effect_run)(const char *, ish_tool_callback,
                                                  ish_tool_result_free_callback, void *);
typedef IshCancellationToken *(*fn_cancel_new)(void);
typedef void (*fn_cancel_cancel)(const IshCancellationToken *);
typedef void (*fn_cancel_free)(IshCancellationToken *);
typedef char *(*fn_run_v3)(const char *,
                           ish_policy_check_callback,
                           ish_policy_decision_callback,
                           ish_policy_decision_free_callback,
                           ish_tool_callback,
                           ish_tool_result_free_callback,
                           ish_lifecycle_callback,
                           ish_lifecycle_result_free_callback,
                           ish_model_callback,
                           ish_model_result_free_callback,
                           void *);
typedef char *(*fn_run_v3_cancelable)(const char *,
                                      ish_policy_check_callback,
                                      ish_policy_decision_callback,
                                      ish_policy_decision_free_callback,
                                      ish_tool_callback,
                                      ish_tool_result_free_callback,
                                      ish_lifecycle_callback,
                                      ish_lifecycle_result_free_callback,
                                      ish_model_callback,
                                      ish_model_result_free_callback,
                                      void *,
                                      const IshCancellationToken *);
typedef char *(*fn_stream_v3)(const char *,
                              ish_stream_callback,
                              ish_policy_check_callback,
                              ish_policy_decision_callback,
                              ish_policy_decision_free_callback,
                              ish_tool_callback,
                              ish_tool_result_free_callback,
                              ish_lifecycle_callback,
                              ish_lifecycle_result_free_callback,
                              ish_model_callback,
                              ish_model_result_free_callback,
                              void *);
typedef char *(*fn_stream_v3_cancelable)(const char *,
                                         ish_stream_callback,
                                         ish_policy_check_callback,
                                         ish_policy_decision_callback,
                                         ish_policy_decision_free_callback,
                                         ish_tool_callback,
                                         ish_tool_result_free_callback,
                                         ish_lifecycle_callback,
                                         ish_lifecycle_result_free_callback,
                                         ish_model_callback,
                                         ish_model_result_free_callback,
                                         void *,
                                         const IshCancellationToken *);

struct IshGoLibrary {
    ish_dl_handle handle;
    fn_abi_version abi_version;
    fn_call call;
    fn_free free_str;
    fn_open_storage_connector open_storage_connector;
    fn_workflow_graph_run workflow_graph_run;
    fn_workflow_callback_step_run workflow_callback_step_run;
    fn_transactional_side_effect_run transactional_side_effect_run;
    fn_cancel_new cancel_new;
    fn_cancel_cancel cancel_cancel;
    fn_cancel_free cancel_free;
    fn_run_v3 run_v3;
    fn_run_v3_cancelable run_v3_cancelable;
    fn_stream_v3 stream_v3;
    fn_stream_v3_cancelable stream_v3_cancelable;
};

static char *dup_cstr(const char *src) {
    if (!src) {
        return NULL;
    }
    size_t len = strlen(src);
    char *dst = (char *)malloc(len + 1);
    if (dst) {
        memcpy(dst, src, len + 1);
    }
    return dst;
}

static void *load_symbol(ish_dl_handle handle, const char *name, char **error_out) {
#ifdef _WIN32
    void *sym = (void *)GetProcAddress(handle, name);
    if (!sym && error_out && !*error_out) {
        char buf[256];
        snprintf(buf, sizeof(buf), "Missing ISH native symbol '%s' (error %lu)", name, GetLastError());
        *error_out = dup_cstr(buf);
    }
    return sym;
#else
    dlerror();
    void *sym = dlsym(handle, name);
    const char *err = dlerror();
    if ((!sym || err) && error_out && !*error_out) {
        char buf[512];
        snprintf(buf, sizeof(buf), "Missing ISH native symbol '%s': %s", name, err ? err : "unknown error");
        *error_out = dup_cstr(buf);
    }
    return sym;
#endif
}

static void release_host_cstring(const char *ptr, void *user_data) {
    (void)user_data;
    if (ptr) {
        free((void *)ptr);
    }
}

static void trampoline_stream(const char *event_json, void *user_data) {
    goIshStreamCallback((char *)event_json, user_data);
}

static int32_t trampoline_policy_check(const char *request_json, void *user_data) {
    return goIshPolicyCheckCallback((char *)request_json, user_data);
}

static int32_t trampoline_policy_decision(const char *request_json,
                                          const char **result_json,
                                          void *user_data) {
    return goIshPolicyDecisionCallback((char *)request_json, (char **)result_json, user_data);
}

static int32_t trampoline_tool(const char *tool_name,
                               const char *arguments_json,
                               const char **result_utf8,
                               void *user_data) {
    return goIshToolCallback((char *)tool_name, (char *)arguments_json, (char **)result_utf8, user_data);
}

static int32_t trampoline_workflow_step(const char *step_name,
                                        const char *input_json,
                                        const char **result_json,
                                        void *user_data) {
    return goIshWorkflowStepCallback((char *)step_name, (char *)input_json,
                                     (char **)result_json, user_data);
}

static int32_t trampoline_lifecycle(const char *request_json,
                                    const char **result_context_json,
                                    void *user_data) {
    return goIshLifecycleCallback((char *)request_json, (char **)result_context_json, user_data);
}

static int32_t trampoline_model(const char *request_json,
                                const char **response_json,
                                void *user_data) {
    return goIshModelCallback((char *)request_json, (char **)response_json, user_data);
}

IshGoLibrary *ish_go_open(const char *path, char **error_out) {
    if (error_out) {
        *error_out = NULL;
    }
#ifdef _WIN32
    ish_dl_handle handle = LoadLibraryA(path);
    if (!handle) {
        if (error_out) {
            char buf[512];
            snprintf(buf, sizeof(buf), "LoadLibraryA('%s') failed (error %lu)", path, GetLastError());
            *error_out = dup_cstr(buf);
        }
        return NULL;
    }
#else
    ish_dl_handle handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    if (!handle) {
        if (error_out) {
            const char *err = dlerror();
            *error_out = dup_cstr(err ? err : "dlopen failed");
        }
        return NULL;
    }
#endif
    IshGoLibrary *lib = (IshGoLibrary *)calloc(1, sizeof(IshGoLibrary));
    if (!lib) {
#ifdef _WIN32
        FreeLibrary(handle);
#else
        dlclose(handle);
#endif
        if (error_out) {
            *error_out = dup_cstr("out of memory allocating IshGoLibrary");
        }
        return NULL;
    }
    lib->handle = handle;
    lib->abi_version = (fn_abi_version)load_symbol(handle, "ish_ffi_abi_version", error_out);
    lib->call = (fn_call)load_symbol(handle, "ish_ffi_call", error_out);
    lib->free_str = (fn_free)load_symbol(handle, "ish_ffi_free", error_out);
    lib->open_storage_connector = (fn_open_storage_connector)load_symbol(handle, "ish_ffi_persistence_open_connector", error_out);
    lib->workflow_graph_run = (fn_workflow_graph_run)load_symbol(handle, "ish_ffi_workflow_graph_run", error_out);
    lib->workflow_callback_step_run = (fn_workflow_callback_step_run)load_symbol(handle, "ish_ffi_workflow_callback_step_run", error_out);
    lib->transactional_side_effect_run = (fn_transactional_side_effect_run)load_symbol(handle, "ish_ffi_transactional_side_effect_run", error_out);
    lib->cancel_new = (fn_cancel_new)load_symbol(handle, "ish_ffi_cancellation_token_new", error_out);
    lib->cancel_cancel = (fn_cancel_cancel)load_symbol(handle, "ish_ffi_cancellation_token_cancel", error_out);
    lib->cancel_free = (fn_cancel_free)load_symbol(handle, "ish_ffi_cancellation_token_free", error_out);
    lib->run_v3 = (fn_run_v3)load_symbol(handle, "ish_ffi_agent_run_callbacks_v3", error_out);
    lib->run_v3_cancelable = (fn_run_v3_cancelable)load_symbol(handle, "ish_ffi_agent_run_callbacks_v3_cancelable", error_out);
    lib->stream_v3 = (fn_stream_v3)load_symbol(handle, "ish_ffi_agent_stream_callbacks_v3", error_out);
    lib->stream_v3_cancelable = (fn_stream_v3_cancelable)load_symbol(handle, "ish_ffi_agent_stream_callbacks_v3_cancelable", error_out);
    if (error_out && *error_out) {
        ish_go_close(lib);
        return NULL;
    }
    return lib;
}

void ish_go_close(IshGoLibrary *lib) {
    if (!lib) {
        return;
    }
    if (lib->handle) {
#ifdef _WIN32
        FreeLibrary(lib->handle);
#else
        dlclose(lib->handle);
#endif
    }
    free(lib);
}

uint32_t ish_go_abi_version(IshGoLibrary *lib) {
    return lib && lib->abi_version ? lib->abi_version() : 0;
}

char *ish_go_call(IshGoLibrary *lib, const char *operation, const char *payload_json) {
    if (!lib || !lib->call) {
        return NULL;
    }
    return lib->call(operation, payload_json);
}

static int32_t go_storage_callback_trampoline(const char *request_json,
                                               const char **response_json,
                                               void *user_data) {
    return goIshStorageCallback((char *)request_json, (char **)response_json, user_data);
}
static void go_storage_result_free_trampoline(const char *response_json, void *user_data) {
    (void)user_data;
    free((void *)response_json);
}
static void go_storage_close_trampoline(void *user_data) {
    goIshStorageCloseCallback(user_data);
}

char *ish_go_storage_open_connector(IshGoLibrary *lib, const char *options_json,
                                    uintptr_t user_data) {
    if (!lib || !lib->open_storage_connector) return NULL;
    return lib->open_storage_connector(options_json, go_storage_callback_trampoline,
                                       go_storage_result_free_trampoline,
                                       go_storage_close_trampoline,
                                       (void *)user_data);
}

char *ish_go_workflow_graph_run(IshGoLibrary *lib, const char *request_json,
                                uintptr_t user_data) {
    if (!lib || !lib->workflow_graph_run) return NULL;
    return lib->workflow_graph_run(request_json, trampoline_tool,
                                   release_host_cstring, (void *)user_data);
}

char *ish_go_workflow_callback_step_run(IshGoLibrary *lib,
                                        const char *request_json,
                                        uintptr_t user_data,
                                        const IshCancellationToken *token) {
    if (!lib || !lib->workflow_callback_step_run) return NULL;
    return lib->workflow_callback_step_run(request_json, trampoline_workflow_step,
                                          release_host_cstring, (void *)user_data, token);
}

char *ish_go_transactional_side_effect_run(IshGoLibrary *lib,
                                           const char *request_json,
                                           uintptr_t user_data) {
    if (!lib || !lib->transactional_side_effect_run) return NULL;
    return lib->transactional_side_effect_run(request_json, trampoline_tool,
                                              release_host_cstring, (void *)user_data);
}

void ish_go_free_string(IshGoLibrary *lib, char *ptr) {
    if (lib && lib->free_str && ptr) {
        lib->free_str(ptr);
    }
}

void ish_go_free_error(char *ptr) {
    if (ptr) {
        free(ptr);
    }
}

IshCancellationToken *ish_go_cancellation_token_new(IshGoLibrary *lib) {
    return lib && lib->cancel_new ? lib->cancel_new() : NULL;
}

void ish_go_cancellation_token_cancel(IshGoLibrary *lib, const IshCancellationToken *token) {
    if (lib && lib->cancel_cancel && token) {
        lib->cancel_cancel(token);
    }
}

void ish_go_cancellation_token_free(IshGoLibrary *lib, IshCancellationToken *token) {
    if (lib && lib->cancel_free && token) {
        lib->cancel_free(token);
    }
}

char *ish_go_agent_run_callbacks_v3(IshGoLibrary *lib,
                                    const char *payload_json,
                                    int use_policy_check,
                                    int use_policy_decision,
                                    int use_tool,
                                    int use_lifecycle,
                                    int use_model,
                                    uintptr_t handle,
                                    const IshCancellationToken *token) {
    if (!lib) {
        return NULL;
    }
    ish_policy_check_callback on_policy = use_policy_check ? trampoline_policy_check : NULL;
    ish_policy_decision_callback on_policy_decision = use_policy_decision ? trampoline_policy_decision : NULL;
    ish_policy_decision_free_callback free_policy = use_policy_decision ? release_host_cstring : NULL;
    ish_tool_callback on_tool = use_tool ? trampoline_tool : NULL;
    ish_tool_result_free_callback free_tool = use_tool ? release_host_cstring : NULL;
    ish_lifecycle_callback on_lifecycle = use_lifecycle ? trampoline_lifecycle : NULL;
    ish_lifecycle_result_free_callback free_lifecycle = use_lifecycle ? release_host_cstring : NULL;
    ish_model_callback on_model = use_model ? trampoline_model : NULL;
    ish_model_result_free_callback free_model = use_model ? release_host_cstring : NULL;
    void *user_data = (void *)handle;
    if (token && lib->run_v3_cancelable) {
        return lib->run_v3_cancelable(
            payload_json,
            on_policy,
            on_policy_decision,
            free_policy,
            on_tool,
            free_tool,
            on_lifecycle,
            free_lifecycle,
            on_model,
            free_model,
            user_data,
            token);
    }
    return lib->run_v3(
        payload_json,
        on_policy,
        on_policy_decision,
        free_policy,
        on_tool,
        free_tool,
        on_lifecycle,
        free_lifecycle,
        on_model,
        free_model,
        user_data);
}

char *ish_go_agent_stream_callbacks_v3(IshGoLibrary *lib,
                                       const char *payload_json,
                                       int use_policy_check,
                                       int use_policy_decision,
                                       int use_tool,
                                       int use_lifecycle,
                                       int use_model,
                                       uintptr_t handle,
                                       const IshCancellationToken *token) {
    if (!lib) {
        return NULL;
    }
    ish_policy_check_callback on_policy = use_policy_check ? trampoline_policy_check : NULL;
    ish_policy_decision_callback on_policy_decision = use_policy_decision ? trampoline_policy_decision : NULL;
    ish_policy_decision_free_callback free_policy = use_policy_decision ? release_host_cstring : NULL;
    ish_tool_callback on_tool = use_tool ? trampoline_tool : NULL;
    ish_tool_result_free_callback free_tool = use_tool ? release_host_cstring : NULL;
    ish_lifecycle_callback on_lifecycle = use_lifecycle ? trampoline_lifecycle : NULL;
    ish_lifecycle_result_free_callback free_lifecycle = use_lifecycle ? release_host_cstring : NULL;
    ish_model_callback on_model = use_model ? trampoline_model : NULL;
    ish_model_result_free_callback free_model = use_model ? release_host_cstring : NULL;
    void *user_data = (void *)handle;
    if (token && lib->stream_v3_cancelable) {
        return lib->stream_v3_cancelable(
            payload_json,
            trampoline_stream,
            on_policy,
            on_policy_decision,
            free_policy,
            on_tool,
            free_tool,
            on_lifecycle,
            free_lifecycle,
            on_model,
            free_model,
            user_data,
            token);
    }
    return lib->stream_v3(
        payload_json,
        trampoline_stream,
        on_policy,
        on_policy_decision,
        free_policy,
        on_tool,
        free_tool,
        on_lifecycle,
        free_lifecycle,
        on_model,
        free_model,
        user_data);
}
