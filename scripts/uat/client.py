"""Talk to `gn-drive serve --stdio` as the window does: one NDJSON request per line.

Every run uses a temporary HOME and config directory, so the login keychain, the
user's rclone.conf, launchd agents and remotes are out of reach.
"""

import json
import os
import queue
import shutil
import subprocess
import tempfile
import threading
import time


class RpcFailed(Exception):
    def __init__(self, error):
        super().__init__(f"{error.get('code')}: {error.get('message')}")
        self.code = error.get("code")
        self.message = error.get("message") or ""


class World:
    """One temporary machine: home, config, and folders to sync."""

    def __init__(self, binary, rclone):
        self.binary = binary
        self.rclone = rclone
        self.root = os.path.realpath(tempfile.mkdtemp(prefix="gnd-uat."))
        self.home = os.path.join(self.root, "home")
        self.config = os.path.join(self.root, "config")
        os.makedirs(self.home)
        os.makedirs(self.config)
        self.apps = []
        self.extra_env = {}

    def env(self):
        # Nothing is inherited, so no password, rclone setting or token leaks in.
        return {
            "HOME": self.home,
            "PATH": "/usr/bin:/bin",
            "TMPDIR": self.root,
            "GN_DRIVE_CONFIG_DIR": self.config,
            **self.extra_env,
        }

    def path(self, *parts):
        return os.path.join(self.root, *parts)

    def start(self):
        app = App(self)
        self.apps.append(app)
        return app

    def close(self):
        for app in self.apps:
            app.kill()
        shutil.rmtree(self.root, ignore_errors=True)


class App:
    def __init__(self, world):
        self.log = open(os.path.join(world.root, f"stderr-{time.monotonic_ns()}.log"), "w+")
        self.proc = subprocess.Popen(
            [world.binary, "serve", "--stdio", "--config-dir", world.config,
             "--rclone", world.rclone],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log,
            env=world.env(),
            text=True,
            encoding="utf-8",
        )
        self.frames = queue.Queue()
        self.events = []
        self.next_id = 0
        threading.Thread(target=self._read, daemon=True).start()
        self.hello = self._frame(30)

    def _read(self):
        for line in self.proc.stdout:
            self.frames.put(json.loads(line))
        self.frames.put(None)

    def _frame(self, timeout):
        frame = self.frames.get(timeout=timeout)
        if frame is None:
            raise RuntimeError("the engine closed its output: " + self.stderr()[-800:])
        return frame

    def call(self, method, params=None, timeout=60):
        self.next_id += 1
        wanted = self.next_id
        self.proc.stdin.write(json.dumps(
            {"id": wanted, "method": method, "params": params or {}}, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()
        deadline = time.monotonic() + timeout
        while True:
            frame = self._frame(max(0.1, deadline - time.monotonic()))
            if frame.get("id") != wanted:
                self.events.append(frame)
                continue
            if frame.get("error"):
                raise RpcFailed(frame["error"])
            return frame.get("result")

    def stderr(self):
        self.log.flush()
        self.log.seek(0)
        return self.log.read()

    def quit(self):
        """End of input is how the window goes away."""
        if self.proc.poll() is None:
            self.proc.stdin.close()
            self.proc.wait(timeout=30)

    def kill(self):
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=30)
        self.log.close()

    # --- What a user does ---

    def make_flow(self, name, source, target, action="push", config=None,
                  source_remote="", target_remote="", **flow):
        operation = {
            "sourceRemote": source_remote, "sourcePath": source,
            "targetRemote": target_remote, "targetPath": target,
            "action": action, "syncConfig": config or {},
        }
        created = self.call("flows.create", {"name": name})["flow"]
        created.update(flow)
        created["operations"] = [operation]
        return self.call("flows.save", {"flow": created})

    def run(self, flow_id, timeout=60, confirmed=()):
        """Press Run and wait for the flow to end. Returns (status, last error)."""
        self.events.clear()
        self.call("flows.execute", {"id": flow_id, "allowEmptySource": list(confirmed)})
        return self.wait(flow_id, timeout)

    def wait(self, flow_id, timeout=60):
        """Wait for the event that ends this run; a snapshot may still show the last one."""
        deadline = time.monotonic() + timeout
        while True:
            for frame in self.events:
                data = frame.get("data") or {}
                if (frame.get("event") == "flow:execution" and data.get("flowID") == flow_id
                        and not data.get("opID")
                        and data.get("status") in ("completed", "failed", "cancelled")):
                    self.events.clear()
                    return data["status"], data.get("error") or self.last_error(flow_id)
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError(f"flow {flow_id} did not end")
            try:
                self.events.append(self._frame(min(left, 1)))
            except queue.Empty:
                pass

    def last_error(self, flow_id):
        for flow in self.call("runtime.snapshot")["flows"]:
            if flow["id"] == flow_id:
                return flow.get("lastError") or ""
        return ""
