#ifndef SIDECARKIT_H
#define SIDECARKIT_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct SidecarRuntimeHandle SidecarRuntimeHandle;

#define SIDECARKIT_OK              0
#define SIDECARKIT_ADOPTED         1
#define SIDECARKIT_YIELD_TO_NEWER  2
#define SIDECARKIT_ERR_INVALID_ARG (-1)
#define SIDECARKIT_ERR_RUNTIME     (-2)

#define SIDECARKIT_EXIT_EVICTED    42

void sidecarkit_free_string(char* ptr);

char* sidecarkit_evaluate_suppression_json(const char* env_prefix);

char* sidecarkit_resolve_layout_json(
    const char* service,
    const char* version,
    uint32_t protocol_major,
    const char* runtime_dir);

char* sidecarkit_resolve_layout_with_endpoint_json(
    const char* service,
    const char* version,
    uint32_t protocol_major,
    const char* runtime_dir,
    const char* endpoint_override);

int32_t sidecarkit_runtime_start(
    const char* service,
    const char* version,
    uint32_t protocol_major,
    const char* runtime_dir,
    const char* endpoint_override,
    SidecarRuntimeHandle** out_handle,
    char** out_status_json);

int32_t sidecarkit_runtime_is_shutdown_triggered(const SidecarRuntimeHandle* handle);

int32_t sidecarkit_runtime_recommended_exit_code(const SidecarRuntimeHandle* handle);

void sidecarkit_runtime_destroy(SidecarRuntimeHandle* handle);

char* sidecarkit_ensure_running_json(
    const char* service,
    const char* version,
    uint32_t protocol_major,
    const char* executable,
    const char* args_json,
    int32_t respect_test_guard);

char* sidecarkit_apply_staged_update_json(
    const char* active_path,
    const char* staged_path,
    const char* expected_sha256);

int32_t sidecarkit_rollback_update(
    const char* active_path,
    const char* backup_path);

char* sidecarkit_sha256_file_json(const char* path);

#ifdef __cplusplus
}
#endif

#endif /* SIDECARKIT_H */
