#!/usr/bin/env python3
"""Run only a --features custom-protocol,session-test binary on an isolated bus.

Uses the existing display, but never controls another application's windows.
All config/cache/data and the fake helper journal live in a fresh temp directory.
"""
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time


def wait_for(predicate, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError("Timed out waiting for lifecycle state")


def memory(root):
    pending, rows, denied = [root], [], []
    while pending:
        pid = pending.pop()
        try:
            # Helpers are spawned by the hardware thread, not necessarily the GTK thread.
            children = set()
            for task in Path(f"/proc/{pid}/task").iterdir():
                children.update(int(item) for item in (task / "children").read_text().split())
            pending.extend(children)
            values = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines() if ":" in line)
            rows.append({"pid": pid, "name": Path(f"/proc/{pid}/comm").read_text().strip(),
                         "pss_kib": int(values["Pss"].split()[0]), "swap_pss_kib": int(values["SwapPss"].split()[0])})
        except (OSError, KeyError):
            denied.append(pid)
    return {"pss_kib": sum(row["pss_kib"] for row in rows), "swap_pss_kib": sum(row["swap_pss_kib"] for row in rows), "processes": rows, "unreadable": denied}


def run(binary, directory, tray):
    directory.mkdir()
    endpoint = directory / "control.sock"
    journal_path = directory / "journal.jsonl"
    env = dict(os.environ, **{f"XDG_{kind}_HOME": str(directory / kind.lower()) for kind in ("CONFIG", "CACHE", "DATA", "STATE")})
    env.update(REVO_PANEL_TEST_SOCKET=str(endpoint), REVO_PANEL_TEST_JOURNAL=str(journal_path),
               REVO_PANEL_TEST_TRAY=str(int(tray)), REVO_PANEL_TEST_SEED="1", GDK_BACKEND="x11",
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=/nonexistent-revo-test-system-bus", NO_AT_BRIDGE="1", GSETTINGS_BACKEND="memory")
    output = (directory / "application.log").open("w")
    process = subprocess.Popen([binary, "--background"], env=env, stdout=output, stderr=output, start_new_session=True)

    def command(action, **args):
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(5)
            client.connect(str(endpoint))
            client.sendall((json.dumps({"action": action, **args}) + "\n").encode())
            return json.loads(client.makefile().readline())

    def state():
        return command("status")["snapshot"]["state"]

    def journal():
        return [json.loads(line) for line in journal_path.read_text().splitlines()] if journal_path.exists() else []

    def starts():
        return [item for item in journal() if "start" in item["event"]]

    def samples():
        return len([item for item in journal() if "telemetry" in item["event"]])

    def requests(action):
        def matches(item):
            request = item["event"].get("request", {})
            return request.get("request", request).get("action") == action if request.get("request", request) is not None else False
        return [item for item in journal() if matches(item)]

    try:
        wait_for(endpoint.exists)
        if not tray:
            wait_for(lambda: command("status")["visible"])
            wait_for(lambda: state()["lighting"]["stage"] == "ready")
            command("minimize")
            wait_for(lambda: not command("status")["display"]["active"])
            count = samples()
            time.sleep(2.3)
            assert command("status")["window"] and not command("status")["display"]["active"]
            assert samples() == count
            command("show")
            command("close")
            process.wait(timeout=20)
            assert process.returncode == 0
            return {"no_tray_background_fallback_and_close": "passed", "journal": journal()}

        time.sleep(1)
        assert not command("status")["window"]
        assert all(item["event"]["start"] == "--cooler-session" for item in starts())
        assert samples() == 0, "unknown preferences must not trigger control discovery"
        command("show")
        wait_for(lambda: state()["lighting"]["stage"] == "ready" and state()["turbo"]["stage"] == "ready")
        assert state()["turbo"]["preferred"] is True
        assert state()["lighting"]["chassis"]["front"]["brightness"] == 42
        assert not requests("chassis"), "migration is display-only for chassis settings"
        command("intent", intent={"action": "set_chassis", "zone": "front", "changes": {"brightness": 61}})
        command("intent", intent={"action": "set_chassis", "zone": "front", "changes": {"brightness": 63}})
        wait_for(lambda: len(requests("chassis")) == 1 and not state()["lighting"]["busy"])
        assert state()["lighting"]["chassis"]["front"]["brightness"] == 63
        command("intent", intent={"action": "set_turbo_policy", "enabled": False})
        wait_for(lambda: state()["turbo"]["actual"]["enabled"] is False)
        wait_for(lambda: samples() >= 3)
        time.sleep(1)
        before = memory(process.pid)
        original_starts = starts()
        command("hide")
        time.sleep(0.5)
        hidden_count = samples()
        time.sleep(2.3)
        assert samples() == hidden_count
        command("show")
        wait_for(lambda: samples() > hidden_count)
        assert starts() == original_starts

        # Pending user settings and their receipts continue after the page is hidden.
        command("intent", intent={"action": "set_pump", "mode": "7v", "duty": 55})
        command("intent", intent={"action": "set_fan", "duty": 66})
        command("hide")
        wait_for(lambda: state()["cooler"]["pending"] is None and len(requests("pump")) == 1 and len(requests("fan")) == 1)
        assert state()["cooler"]["pumpDuty"] == 55
        assert state()["cooler"]["fanDuty"] == 66
        for _ in range(20):
            command("show")
            command("hide")
        assert starts() == original_starts

        # Drop an expired flow reading: no pump/fan requests may be queued afterward.
        command("inject", service="cooler", data={"event": "water_flow", "meter": None})
        wait_for(lambda: state()["cooler"]["meter"] is None)
        command("intent", intent={"action": "set_pump", "mode": "7v", "duty": 25})
        command("intent", intent={"action": "set_fan", "duty": 25})
        time.sleep(0.4)
        assert len(requests("pump")) == 1 and len(requests("fan")) == 1
        command("inject", service="cooler", data={"event": "water_flow", "meter": 1})
        wait_for(lambda: state()["cooler"]["meter"] == 1)
        command("intent", intent={"action": "set_pump", "mode": "7v", "duty": 77})
        wait_for(lambda: not command("status")["window"], timeout=35)
        assert state()["cooler"]["pending"] == "pump", "fixture receipt should still be in flight when the WebView is destroyed"
        wait_for(lambda: state()["cooler"]["pending"] is None)
        time.sleep(3)
        after = memory(process.pid)
        assert starts() == original_starts
        assert not any("WebKitWeb" in row["name"] for row in after["processes"]), "hidden WebView process was not released"
        command("inject", service="cooler", data={"event": "disconnected", "reason": "simulation link loss"})
        wait_for(lambda: len(requests("connect")) == 2 and state()["cooler"]["connected"])
        assert starts() == original_starts, "background reconnect restarted a helper"

        # A second normal launch must rebuild the UI in the original process.
        before_reopen_samples = samples()
        second = subprocess.run([binary], env=env, capture_output=True, timeout=10)
        assert second.returncode == 0
        wait_for(lambda: command("status")["visible"])
        wait_for(lambda: samples() > before_reopen_samples)
        assert state()["cooler"]["pumpDuty"] == 77
        assert state()["lighting"]["chassis"]["front"]["brightness"] == 63
        assert state()["turbo"]["preferred"] is False
        assert len(requests("chassis")) == 1 and len(requests("turbo_policy")) == 2
        assert starts() == original_starts, "recreated page restarted or reauthorized a helper"
        assert len(requests("pump")) == 2 and len(requests("fan")) == 1
        command("minimize")
        wait_for(lambda: not command("status")["display"]["active"])
        count = samples()
        time.sleep(2.3)
        assert samples() == count
        command("show")
        wait_for(lambda: command("status")["display"]["active"])
        command("close")
        wait_for(lambda: not command("status")["visible"])
        wait_for(lambda: not command("status")["window"], timeout=35)
        command("exit")
        process.wait(timeout=20)
        assert process.returncode == 0
        eof = [item for item in journal() if "eof" in item["event"]]
        assert {item["event"]["eof"] for item in eof} == {"--cooler-session", "--controls-session"}
        return {"tray_lifecycle": "passed", "rapid_cycles": 20, "destroy_rebuild_cycles": 2,
                "visible_memory": before, "released_memory": after, "journal": journal()}
    finally:
        if process.poll() is None:
            try:
                command("exit")
                process.wait(timeout=20)
            except (OSError, subprocess.TimeoutExpired):
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=5)
        output.close()


if __name__ == "__main__":
    if len(sys.argv) == 2:
        probe = subprocess.run([sys.argv[1], "--session-test-probe"], capture_output=True, text=True)
        assert probe.returncode == 0 and probe.stdout.strip() == "revo-panel-session-test-v1", "refusing to run a binary without session-test isolation"
        raise SystemExit(subprocess.call(["dbus-run-session", "--", sys.executable, __file__, "--inside", str(Path(sys.argv[1]).resolve())]))
    assert sys.argv[1] == "--inside"
    directory = Path(tempfile.mkdtemp(prefix="revo-lifecycle-"))
    print(f"Artifacts: {directory}", flush=True)
    results = {"tray": run(sys.argv[2], directory / "tray", True), "no_tray": run(sys.argv[2], directory / "no-tray", False)}
    (directory / "result.json").write_text(json.dumps(results, indent=2))
    print(json.dumps({key: {k: v for k, v in value.items() if k != "journal"} for key, value in results.items()}, indent=2), flush=True)
