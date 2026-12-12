"""The ish-server control plane started through ish.ControlPlaneServer (control_plane.* operations)."""

import json
import urllib.request

import pytest

import ish

ADMIN_KEY = "python-sdk-control-plane-admin-key-00001"


def test_control_plane_server_starts_on_a_free_port_and_stops(tmp_path):
    server = ish.ControlPlaneServer(port=0, workspace=str(tmp_path), database_path="control.sqlite3", admin_api_key=ADMIN_KEY)
    status = server.status()
    assert status["running"] is True
    assert status["port"] > 0
    assert (status["url"], status["address"], status["handle"]) == (server.url, server.address, server.handle)
    assert server.port == status["port"] and server.host == "127.0.0.1"
    assert server.workspace == str(tmp_path) and server.database_path.endswith("control.sqlite3")
    request = urllib.request.Request(server.url + "/", headers={"Accept": "application/json"})
    with urllib.request.urlopen(request, timeout=5) as response:
        assert json.loads(response.read())["status"] == "ok"
    assert server.stop(timeout_ms=2000) == {"stopped": True, "drained": True}
    assert server.stop() == {"stopped": False, "drained": False}
    with pytest.raises(RuntimeError) as error:
        server.status()
    assert error.value.code == "invalid_argument"


def test_control_plane_server_is_a_context_manager_and_rejects_bad_options(tmp_path):
    with ish.ControlPlaneServer(workspace=str(tmp_path), admin_api_key=ADMIN_KEY) as server:
        assert server.status()["running"] is True
    with pytest.raises(RuntimeError) as error:
        server.status()
    assert error.value.code == "invalid_argument"
    with pytest.raises(RuntimeError) as error:
        ish.ControlPlaneServer(port=70000, admin_api_key=ADMIN_KEY)
    assert error.value.code == "invalid_argument"


def test_control_plane_server_without_a_key_gets_a_generated_one(tmp_path, monkeypatch):
    monkeypatch.delenv("ISH_ADMIN_API_KEY", raising=False)
    with ish.ControlPlaneServer(port=0, workspace=str(tmp_path)) as server:
        key = server.admin_api_key
        assert key is not None and len(key) == 64
        request = urllib.request.Request(server.url + "/api/status", headers={"Authorization": f"Bearer {key}"})
        with urllib.request.urlopen(request, timeout=5) as response:
            assert response.status == 200
    with ish.ControlPlaneServer(port=0, workspace=str(tmp_path), database_path="b.sqlite3", admin_api_key=ADMIN_KEY) as server:
        assert server.admin_api_key is None
