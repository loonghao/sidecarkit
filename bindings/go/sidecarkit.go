// Package sidecarkit provides a zero-cgo, wire-compatible Go SDK for the
// sidecarkit local daemon lifecycle protocol:
//   - Protocol-major endpoint & lock isolation (`v{major}`)
//   - JSONL AdminCommand / AdminReply wire frames compatible with Rust/Python/C++/Node
//   - SemVer peer comparison & EXIT_EVICTED (42) exit-code semantics
//   - Zero-config CI / test runner auto-suppression (`EvaluateSuppression`)
//   - SHA-256 verified cross-platform atomic binary swap & rollback
package sidecarkit

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
)

const (
	// ExitEvicted indicates the daemon exited cleanly because a newer version evicted it.
	// Guardians MUST NOT restart a child exiting with this code.
	ExitEvicted = 42

	// ExitConfigError indicates a fatal configuration error.
	ExitConfigError = 78
)

// EndpointLayout holds deterministic paths scoped to one (service, protocol_major) generation.
type EndpointLayout struct {
	RuntimeDir      string `json:"runtime_dir"`
	Endpoint        string `json:"endpoint"`
	ControlEndpoint string `json:"control_endpoint"`
	LockPath        string `json:"lock_path"`
	SpawnLockPath   string `json:"spawn_lock_path"`
	MetaPath        string `json:"meta_path"`
}

// ResolveLayout computes protocol-major-isolated paths matching the Rust `sidecarkit` crate.
func ResolveLayout(service string, protocolMajor uint32, runtimeDir string) (EndpointLayout, error) {
	svc := strings.ToLower(strings.TrimSpace(service))
	if svc == "" || protocolMajor == 0 {
		return EndpointLayout{}, errors.New("service must be non-empty and protocolMajor >= 1")
	}
	if runtimeDir == "" {
		if envDir := strings.TrimSpace(os.Getenv("SIDECARKIT_RUNTIME_DIR")); envDir != "" {
			runtimeDir = envDir
		} else if home, err := os.UserHomeDir(); err == nil && home != "" {
			runtimeDir = filepath.Join(home, ".sidecarkit")
		} else {
			runtimeDir = filepath.Join(os.TempDir(), "sidecarkit")
		}
	}

	stem := fmt.Sprintf("%s-v%d", svc, protocolMajor)
	var ep string
	if runtime.GOOS == "windows" {
		ep = fmt.Sprintf(`\\.\pipe\%s`, stem)
	} else {
		ep = filepath.Join(runtimeDir, stem+".sock")
	}

	ctl := ep + "-ctl"
	if strings.HasSuffix(ep, ".sock") {
		ctl = strings.TrimSuffix(ep, ".sock") + ".ctl.sock"
	}

	return EndpointLayout{
		RuntimeDir:      runtimeDir,
		Endpoint:        ep,
		ControlEndpoint: ctl,
		LockPath:        filepath.Join(runtimeDir, stem+".lock"),
		SpawnLockPath:   filepath.Join(runtimeDir, stem+".spawn.lock"),
		MetaPath:        filepath.Join(runtimeDir, stem+".meta.json"),
	}, nil
}

// PeerIdentity matches the JSON schema emitted by Rust `sidecarkit::PeerIdentity`.
type PeerIdentity struct {
	Service         string            `json:"service"`
	Version         string            `json:"version"`
	ProtocolMajor   uint32            `json:"protocol_major"`
	ProtocolMinor   uint32            `json:"protocol_minor,omitempty"`
	PID             uint32            `json:"pid"`
	ExePath         string            `json:"exe_path,omitempty"`
	ExeHash         string            `json:"exe_hash,omitempty"`
	StartedAtUnixMs uint64            `json:"started_at_unix_ms,omitempty"`
	Capabilities    []string          `json:"capabilities,omitempty"`
	Extra           map[string]string `json:"extra,omitempty"`
}

// AdminCommand is the JSONL control-plane request frame shared across languages.
type AdminCommand struct {
	Cmd            string          `json:"cmd"`
	Token          uint64          `json:"token"`
	Reason         json.RawMessage `json:"reason,omitempty"`
	DrainTimeoutMs uint64          `json:"drain_timeout_ms,omitempty"`
	Payload        string          `json:"payload,omitempty"`
}

// AdminReply is the JSONL control-plane response frame shared across languages.
type AdminReply struct {
	Reply    string        `json:"reply"`
	Token    uint64        `json:"token"`
	Identity *PeerIdentity `json:"identity,omitempty"`
	Accepted bool          `json:"accepted,omitempty"`
	Message  string        `json:"message,omitempty"`
}

// PeerComparison represents the version arbitration outcome within a protocol major.
type PeerComparison string

const (
	YieldToNewer PeerComparison = "yield_to_newer"
	Adopt        PeerComparison = "adopt"
	EvictOlder   PeerComparison = "evict_older"
)

// ComparePeers compares local and remote SemVer identities, enforcing protocol-major isolation.
func ComparePeers(local, remote PeerIdentity) (PeerComparison, error) {
	if local.ProtocolMajor != remote.ProtocolMajor {
		return "", fmt.Errorf("incompatible protocol major: local v%d, remote v%d", local.ProtocolMajor, remote.ProtocolMajor)
	}
	cmp, err := compareSemVer(local.Version, remote.Version)
	if err != nil {
		return "", err
	}
	switch {
	case cmp < 0:
		return YieldToNewer, nil
	case cmp > 0:
		return EvictOlder, nil
	default:
		return Adopt, nil
	}
}

func compareSemVer(a, b string) (int, error) {
	pa, err := parseSemVerCore(a)
	if err != nil {
		return 0, err
	}
	pb, err := parseSemVerCore(b)
	if err != nil {
		return 0, err
	}
	for i := 0; i < 3; i++ {
		if pa[i] < pb[i] {
			return -1, nil
		}
		if pa[i] > pb[i] {
			return 1, nil
		}
	}
	return 0, nil
}

func parseSemVerCore(v string) ([3]int, error) {
	core := strings.TrimPrefix(strings.TrimSpace(v), "v")
	if idx := strings.IndexAny(core, "-+"); idx >= 0 {
		core = core[:idx]
	}
	parts := strings.Split(core, ".")
	if len(parts) != 3 {
		return [3]int{}, fmt.Errorf("invalid semver %q", v)
	}
	var out [3]int
	for i := 0; i < 3; i++ {
		n, err := strconv.Atoi(parts[i])
		if err != nil || n < 0 {
			return [3]int{}, fmt.Errorf("invalid semver %q", v)
		}
		out[i] = n
	}
	return out, nil
}

// SuppressionReport summarizes whether a sidecar should run or suppress in the current environment.
type SuppressionReport struct {
	Mode           string `json:"mode"`
	IsSuppressed   bool   `json:"is_suppressed"`
	AllowUI        bool   `json:"allow_ui"`
	AllowAutoSpawn bool   `json:"allow_auto_spawn"`
	AllowConnect   bool   `json:"allow_connect"`
	Reason         string `json:"reason"`
}

var ciEnvVars = []string{
	"CI", "GITHUB_ACTIONS", "GITLAB_CI", "JENKINS_URL", "BUILDKITE", "TF_BUILD", "CIRCLECI",
}

var testRunnerEnvVars = []string{
	"PYTEST_CURRENT_TEST", "PYTEST_VERSION", "NEXTEST", "CARGO_TEST",
	"PLAYWRIGHT_TEST", "PW_TEST", "CYPRESS", "VITEST", "JEST_WORKER_ID",
}

// EvaluateSuppression evaluates test/CI/headless auto-suppression using `lookupEnv`.
// Pass `os.LookupEnv` in production or a map lookup in unit tests.
func EvaluateSuppression(envPrefix string, lookupEnv func(string) (string, bool)) SuppressionReport {
	modeKeys := []string{"SIDECARKIT_MODE"}
	if envPrefix != "" {
		modeKeys = append([]string{envPrefix + "_MODE"}, modeKeys...)
	}
	for _, k := range modeKeys {
		if raw, ok := lookupEnv(k); ok {
			switch strings.ToLower(strings.TrimSpace(raw)) {
			case "force", "show", "on", "1", "true":
				return SuppressionReport{Mode: "Force", AllowUI: true, AllowAutoSpawn: true, AllowConnect: true, Reason: k + "=" + raw}
			case "off", "disable", "disabled", "0", "false":
				return SuppressionReport{Mode: "Off", IsSuppressed: true, Reason: k + "=" + raw}
			case "headless", "silent":
				return SuppressionReport{Mode: "Headless", AllowConnect: true, Reason: k + "=" + raw}
			}
		}
	}

	for _, k := range testRunnerEnvVars {
		if v, ok := lookupEnv(k); ok && isActiveEnv(v) {
			return SuppressionReport{Mode: "Auto", IsSuppressed: true, Reason: "TestRunner:" + k}
		}
	}
	for _, k := range ciEnvVars {
		if v, ok := lookupEnv(k); ok && isActiveEnv(v) {
			return SuppressionReport{Mode: "Auto", IsSuppressed: true, Reason: "CI:" + k}
		}
	}
	return SuppressionReport{
		Mode:           "Auto",
		AllowUI:        true,
		AllowAutoSpawn: true,
		AllowConnect:   true,
		Reason:         "InteractiveDesktop",
	}
}

func isActiveEnv(v string) bool {
	t := strings.ToLower(strings.TrimSpace(v))
	return t != "" && t != "0" && t != "false" && t != "no"
}

// SwapReceipt enables rollback after ApplyStagedUpdate.
type SwapReceipt struct {
	ActivePath     string
	BackupPath     string
	VerifiedSHA256 string
}

// SHA256File computes lowercase hex SHA-256 of a file.
func SHA256File(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// ApplyStagedUpdate verifies SHA-256 and atomically swaps stagedPath into activePath
// using the `.old` backup strategy (safe for running executables on Windows).
func ApplyStagedUpdate(activePath, stagedPath, expectedSHA256 string) (SwapReceipt, error) {
	actual, err := SHA256File(stagedPath)
	if err != nil {
		return SwapReceipt{}, err
	}
	expected := strings.ToLower(strings.TrimSpace(expectedSHA256))
	if actual != expected {
		return SwapReceipt{}, fmt.Errorf("sha256 mismatch: expected %s, actual %s", expected, actual)
	}
	backupPath := activePath + ".old"
	_ = os.Remove(backupPath)
	if _, err := os.Stat(activePath); err == nil {
		if err := os.Rename(activePath, backupPath); err != nil {
			return SwapReceipt{}, err
		}
	}
	if err := os.Rename(stagedPath, activePath); err != nil {
		_ = os.Rename(backupPath, activePath)
		return SwapReceipt{}, err
	}
	return SwapReceipt{
		ActivePath:     activePath,
		BackupPath:     backupPath,
		VerifiedSHA256: actual,
	}, nil
}

// RollbackUpdate restores a previously swapped binary from BackupPath.
func RollbackUpdate(r SwapReceipt) error {
	failed := r.ActivePath + ".failed"
	_ = os.Remove(failed)
	if _, err := os.Stat(r.ActivePath); err == nil {
		if err := os.Rename(r.ActivePath, failed); err != nil {
			return err
		}
	}
	if err := os.Rename(r.BackupPath, r.ActivePath); err != nil {
		return err
	}
	_ = os.Remove(failed)
	return nil
}
