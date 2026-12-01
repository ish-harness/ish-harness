#ifndef ISH_GO_BRIDGE_H
#define ISH_GO_BRIDGE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct IshGoLibrary IshGoLibrary;
typedef struct IshCancellationToken IshCancellationToken;

typedef void (*ish_stream_callback)(const char *event_json, void *user_data);
typedef int32_t (*ish_policy_check_callback)(const char *request_json, void *user_data);
typedef int32_t (*ish_policy_decision_callback)(const char *request_json,
                                                const char **result_json,
                                                void *user_data);
typedef void (*ish_policy_decision_free_callback)(const char *result_json,
                                                  void *user_data);
typedef int32_t (*ish_tool_callback)(const char *tool_name,
                                     const char *arguments_json,
                                     const char **result_utf8,
                                     void *user_data);
typedef void (*ish_tool_result_free_callback)(const char *result_utf8,
                                                void *user_data);
typedef int32_t (*ish_lifecycle_callback)(const char *request_json,
                                          const char **result_context_json,
                                          void *user_data);
typedef void (*ish_lifecycle_result_free_callback)(const char *context_json,
                                                     void *user_data);
typedef int32_t (*ish_model_callback)(const char *request_json,
                                      const char **response_json,
                                      void *user_data);
typedef void (*ish_model_result_free_callback)(const char *response_json,
                                                 void *user_data);

/* Exported Go callback trampolines. */
extern void goIshStreamCallback(char *event_json, void *user_data);
extern int32_t goIshPolicyCheckCallback(char *request_json, void *user_data);
extern int32_t goIshPolicyDecisionCallback(char *request_json,
                                           char **result_json,
                                           void *user_data);
extern int32_t goIshToolCallback(char *tool_name,
                                 char *arguments_json,
                                 char **result_utf8,
                                 void *user_data);
extern int32_t goIshWorkflowStepCallback(char *step_name,
                                         char *input_json,
                                         char **result_json,
                                         void *user_data);
extern int32_t goIshLifecycleCallback(char *request_json,
                                      char **result_context_json,
                                      void *user_data);
extern int32_t goIshModelCallback(char *request_json,
                                  char **response_json,
                                  void *user_data);
extern int32_t goIshStorageCallback(char *request_json, char **response_json, void *user_data);
extern void goIshStorageCloseCallback(void *user_data);

IshGoLibrary *ish_go_open(const char *path, char **error_out);
void ish_go_close(IshGoLibrary *lib);
uint32_t ish_go_abi_version(IshGoLibrary *lib);
char *ish_go_call(IshGoLibrary *lib, const char *operation, const char *payload_json);
void ish_go_free_string(IshGoLibrary *lib, char *ptr);
void ish_go_free_error(char *ptr);
char *ish_go_storage_open_connector(IshGoLibrary *lib, const char *options_json,
                                    uintptr_t user_data);
char *ish_go_workflow_graph_run(IshGoLibrary *lib, const char *request_json,
                                uintptr_t user_data);
char *ish_go_workflow_callback_step_run(IshGoLibrary *lib,
                                        const char *request_json,
                                        uintptr_t user_data,
                                        const IshCancellationToken *token);
char *ish_go_transactional_side_effect_run(IshGoLibrary *lib,
                                           const char *request_json,
                                           uintptr_t user_data);

IshCancellationToken *ish_go_cancellation_token_new(IshGoLibrary *lib);
void ish_go_cancellation_token_cancel(IshGoLibrary *lib, const IshCancellationToken *token);
void ish_go_cancellation_token_free(IshGoLibrary *lib, IshCancellationToken *token);

char *ish_go_agent_run_callbacks_v3(IshGoLibrary *lib,
                                    const char *payload_json,
                                    int use_policy_check,
                                    int use_policy_decision,
                                    int use_tool,
                                    int use_lifecycle,
                                    int use_model,
                                    uintptr_t handle,
                                    const IshCancellationToken *token);

char *ish_go_agent_stream_callbacks_v3(IshGoLibrary *lib,
                                       const char *payload_json,
                                       int use_policy_check,
                                       int use_policy_decision,
                                       int use_tool,
                                       int use_lifecycle,
                                       int use_model,
                                       uintptr_t handle,
                                       const IshCancellationToken *token);

#ifdef __cplusplus
}
#endif

#endif
