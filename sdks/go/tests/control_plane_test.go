package tests

// The ish-server control plane started through the generated ControlPlaneServer facade (control_plane.* operations).

import (
	"errors"
	"net/http"
	"os"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

const controlPlaneKey = "go-sdk-control-plane-admin-key-000000001"

func TestControlPlaneServerStartsOnAFreePortAndStops(t *testing.T) {
	c := open(t)
	port, workspace, key := int64(0), t.TempDir(), controlPlaneKey
	server, err := ish.NewControlPlaneServer(c, ish.ControlPlaneStartRequest{Port: &port, Workspace: &workspace, AdminApiKey: &key})
	if err != nil {
		t.Fatal(err)
	}
	status, err := server.Status()
	if err != nil {
		t.Fatal(err)
	}
	if !status.Running || status.Port == 0 || status.Url != server.Url || status.Address != server.Address || status.Handle != server.Handle {
		t.Fatalf("status %+v does not describe %s (%s)", status, server.Url, server.Address)
	}
	if status.UptimeDuration() < 0 {
		t.Fatalf("uptime %v", status.UptimeDuration())
	}
	req, _ := http.NewRequest(http.MethodGet, server.Url+"/", nil)
	req.Header.Set("Accept", "application/json")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("health status %d", resp.StatusCode)
	}
	if err := server.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := server.Status(); err == nil {
		t.Fatal("status of a stopped control plane succeeded")
	}
	again, err := c.ControlPlaneStop(ish.ControlPlaneStopRequest{Handle: server.Handle})
	if err != nil || again.Stopped || again.Drained {
		t.Fatalf("second stop: %+v %v", again, err)
	}
}

func TestControlPlaneServerRejectsAnInvalidPort(t *testing.T) {
	c := open(t)
	port, key := int64(70000), controlPlaneKey
	_, err := ish.NewControlPlaneServer(c, ish.ControlPlaneStartRequest{Port: &port, AdminApiKey: &key})
	var rustErr *ish.Error
	if !errors.As(err, &rustErr) || rustErr.Code != "invalid_argument" {
		t.Fatalf("expected invalid_argument, got %v", err)
	}
}

func TestControlPlaneServerWithoutAKeyGetsAGeneratedOne(t *testing.T) {
	if _, set := os.LookupEnv("ISH_ADMIN_API_KEY"); set {
		t.Skip("ISH_ADMIN_API_KEY is set, so Rust uses it")
	}
	c := open(t)
	port, workspace := int64(0), t.TempDir()
	server, err := ish.NewControlPlaneServer(c, ish.ControlPlaneStartRequest{Port: &port, Workspace: &workspace})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()
	if len(server.AdminApiKey) != 64 {
		t.Fatalf("generated key %q", server.AdminApiKey)
	}
	req, _ := http.NewRequest(http.MethodGet, server.Url+"/api/status", nil)
	req.Header.Set("Authorization", "Bearer "+server.AdminApiKey)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("status with the generated key: %d", resp.StatusCode)
	}
	db, key := "b.sqlite3", controlPlaneKey
	explicit, err := ish.NewControlPlaneServer(c, ish.ControlPlaneStartRequest{Port: &port, Workspace: &workspace, DatabasePath: &db, AdminApiKey: &key})
	if err != nil {
		t.Fatal(err)
	}
	defer explicit.Close()
	if explicit.AdminApiKey != "" {
		t.Fatal("an explicit key was echoed back")
	}
}
