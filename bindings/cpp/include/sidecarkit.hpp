#pragma once

#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <utility>

#include "sidecarkit.h"

namespace sidecarkit {

namespace detail {
inline std::string take_string(char* raw) {
    if (!raw) return {};
    std::string out(raw);
    sidecarkit_free_string(raw);
    return out;
}

struct RuntimeDeleter {
    void operator()(SidecarRuntimeHandle* h) const noexcept {
        sidecarkit_runtime_destroy(h);
    }
};
}  // namespace detail

/// Evaluate CI / unit-test / headless suppression rules (returns JSON report).
inline std::string evaluate_suppression_json(const std::string& env_prefix = {}) {
    return detail::take_string(
        sidecarkit_evaluate_suppression_json(env_prefix.empty() ? nullptr : env_prefix.c_str()));
}

/// Resolve protocol-major-isolated endpoint and lock layout (returns JSON).
inline std::string resolve_layout_json(
    const std::string& service,
    const std::string& version,
    uint32_t protocol_major,
    const std::string& runtime_dir = {}) {
    return detail::take_string(sidecarkit_resolve_layout_json(
        service.c_str(),
        version.c_str(),
        protocol_major,
        runtime_dir.empty() ? nullptr : runtime_dir.c_str()));
}

/// RAII wrapper around `SidecarRuntimeHandle`.
class Runtime {
public:
    Runtime() = default;
    explicit Runtime(SidecarRuntimeHandle* raw) : handle_(raw) {}

    bool is_running() const noexcept { return handle_ != nullptr; }

    bool is_shutdown_triggered() const noexcept {
        return handle_ && sidecarkit_runtime_is_shutdown_triggered(handle_.get()) != 0;
    }

    int32_t recommended_exit_code() const noexcept {
        return handle_ ? sidecarkit_runtime_recommended_exit_code(handle_.get()) : 0;
    }

private:
    std::unique_ptr<SidecarRuntimeHandle, detail::RuntimeDeleter> handle_;
};

struct StartResult {
    int32_t code = SIDECARKIT_ERR_RUNTIME;
    Runtime runtime;
    std::string status_json;

    bool is_running() const noexcept { return code == SIDECARKIT_OK && runtime.is_running(); }
    bool is_adopted() const noexcept { return code == SIDECARKIT_ADOPTED; }
    bool is_yield_to_newer() const noexcept { return code == SIDECARKIT_YIELD_TO_NEWER; }
};

/// Start single-instance election + control plane for a C++ sidecar / DCC plugin.
inline StartResult start_runtime(
    const std::string& service,
    const std::string& version,
    uint32_t protocol_major,
    const std::string& runtime_dir = {},
    const std::string& endpoint_override = {}) {
    SidecarRuntimeHandle* raw_handle = nullptr;
    char* raw_status = nullptr;
    int32_t code = sidecarkit_runtime_start(
        service.c_str(),
        version.c_str(),
        protocol_major,
        runtime_dir.empty() ? nullptr : runtime_dir.c_str(),
        endpoint_override.empty() ? nullptr : endpoint_override.c_str(),
        &raw_handle,
        &raw_status);
    return StartResult{code, Runtime(raw_handle), detail::take_string(raw_status)};
}

/// Verify SHA-256 and atomically swap a staged binary into `active_path` (returns JSON).
inline std::string apply_staged_update_json(
    const std::string& active_path,
    const std::string& staged_path,
    const std::string& expected_sha256) {
    return detail::take_string(sidecarkit_apply_staged_update_json(
        active_path.c_str(), staged_path.c_str(), expected_sha256.c_str()));
}

inline bool rollback_update(const std::string& active_path, const std::string& backup_path) {
    return sidecarkit_rollback_update(active_path.c_str(), backup_path.c_str()) == SIDECARKIT_OK;
}

}  // namespace sidecarkit
