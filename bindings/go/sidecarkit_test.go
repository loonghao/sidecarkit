package sidecarkit

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestProtocolMajorIsolation(t *testing.T) {
	tmp := t.TempDir()
	v1, err := ResolveLayout("dcc-buddy", 1, tmp)
	if err != nil {
		t.Fatal(err)
	}
	v2, err := ResolveLayout("dcc-buddy", 2, tmp)
	if err != nil {
		t.Fatal(err)
	}
	if v1.Endpoint == v2.Endpoint || v1.LockPath == v2.LockPath {
		t.Fatalf("expected isolated endpoints and locks, got v1=%+v v2=%+v", v1, v2)
	}
	if !strings.Contains(v2.Endpoint, "dcc-buddy-v2") {
		t.Fatalf("unexpected endpoint: %s", v2.Endpoint)
	}
}

func TestComparePeers(t *testing.T) {
	v02 := PeerIdentity{Service: "rft", Version: "0.2.0", ProtocolMajor: 1}
	v03 := PeerIdentity{Service: "rft", Version: "0.3.0", ProtocolMajor: 1}
	v2m := PeerIdentity{Service: "rft", Version: "1.0.0", ProtocolMajor: 2}

	if got, err := ComparePeers(v02, v03); err != nil || got != YieldToNewer {
		t.Fatalf("expected YieldToNewer, got %v %v", got, err)
	}
	if got, err := ComparePeers(v03, v02); err != nil || got != EvictOlder {
		t.Fatalf("expected EvictOlder, got %v %v", got, err)
	}
	if _, err := ComparePeers(v03, v2m); err == nil {
		t.Fatal("expected error for mismatched protocol major")
	}
}

func TestEvaluateSuppression(t *testing.T) {
	mapLookup := func(m map[string]string) func(string) (string, bool) {
		return func(k string) (string, bool) {
			v, ok := m[k]
			return v, ok
		}
	}

	rep := EvaluateSuppression("RFT", mapLookup(map[string]string{"CI": "true"}))
	if !rep.IsSuppressed {
		t.Fatalf("expected CI to suppress, got %+v", rep)
	}

	forced := EvaluateSuppression("RFT", mapLookup(map[string]string{"CI": "true", "RFT_MODE": "force"}))
	if forced.IsSuppressed || !forced.AllowAutoSpawn {
		t.Fatalf("expected force override, got %+v", forced)
	}
}

func TestApplyStagedUpdateAndRollback(t *testing.T) {
	tmp := t.TempDir()
	active := filepath.Join(tmp, "sidecar.exe")
	staged := filepath.Join(tmp, "sidecar.new.exe")
	if err := os.WriteFile(active, []byte("old-v1"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(staged, []byte("new-v2"), 0o644); err != nil {
		t.Fatal(err)
	}
	digest, err := SHA256File(staged)
	if err != nil {
		t.Fatal(err)
	}
	receipt, err := ApplyStagedUpdate(active, staged, digest)
	if err != nil {
		t.Fatal(err)
	}
	got, _ := os.ReadFile(active)
	if string(got) != "new-v2" {
		t.Fatalf("expected new-v2, got %q", string(got))
	}
	if err := RollbackUpdate(receipt); err != nil {
		t.Fatal(err)
	}
	restored, _ := os.ReadFile(active)
	if string(restored) != "old-v1" {
		t.Fatalf("expected old-v1 after rollback, got %q", string(restored))
	}
}
