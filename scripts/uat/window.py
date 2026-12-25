"""Start the built window (devtools build) on a temporary machine and drive it.

The window draws its own screenshots, so nothing is raised and no OS input is sent.
"""

import json
import os
import socket
import subprocess
import time


class Window:
    def __init__(self, world, binary, language="en", light=True, mock=False):
        self.world = world
        prefs = os.path.join(world.home, "Library/Application Support/gn-drive-gpui")
        os.makedirs(prefs, exist_ok=True)
        path = os.path.join(prefs, "window.json")
        if language is not None:
            with open(path, "w") as file:
                json.dump({"language": language, "light": light, "canvasHintDismissed": False}, file)
        # A socket path has a short limit, so the directory sits right under /tmp.
        self.tmp = f"/tmp/gnd-w{os.getpid()}-{time.monotonic_ns() % 100000}"
        os.makedirs(self.tmp)
        env = world.env()
        env.update({"TMPDIR": self.tmp, "NS_DEVTOOLS": "1", "NS_DEV_QUIET": "1",
                    "GN_DRIVE_RCLONE": world.rclone, "USER": os.environ.get("USER", "uat")})
        if mock:
            env["GN_DRIVE_MOCK"] = "1"
        self.log_path = os.path.join(self.tmp, "window.log")
        self.log = open(self.log_path, "w")
        self.proc = subprocess.Popen([binary], env=env, stdout=self.log, stderr=self.log)
        self.socket = f"{self.tmp}/ns-dev-{os.getuid()}/gn drive.sock"
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if os.path.exists(self.socket):
                try:
                    self.cmd("ping")
                    break
                except OSError:
                    pass
            if self.proc.poll() is not None:
                raise RuntimeError("the window exited: " + self.output()[-2000:])
            time.sleep(0.2)
        else:
            raise TimeoutError("no control socket: " + self.output()[-2000:])
        self.until(lambda s: s["screen"] != "starting" and not s["busy"])

    def cmd(self, command, **args):
        with socket.socket(socket.AF_UNIX) as link:
            link.settimeout(70)
            link.connect(self.socket)
            link.sendall((json.dumps({"cmd": command, **args}) + "\n").encode())
            data = b""
            while not data.endswith(b"\n"):
                chunk = link.recv(65536)
                if not chunk:
                    break
                data += chunk
        reply = json.loads(data)
        if not reply.get("ok"):
            raise RuntimeError(f"{command}: {reply.get('error')}")
        return reply.get("result")

    def state(self):
        return self.cmd("state")

    def until(self, test, timeout=20):
        deadline = time.monotonic() + timeout
        while True:
            state = self.state()
            if test(state):
                return state
            if time.monotonic() > deadline:
                raise TimeoutError(f"the window did not get there: {json.dumps(state)[:600]}")
            time.sleep(0.1)

    def key(self, *keys):
        for key in keys:
            self.cmd("key", key=key)
            # One queued keystroke is taken per frame.
            time.sleep(0.12)

    def type(self, text):
        self.key(*["space" if c == " " else c for c in text])

    def shot(self, path, width=None, height=None):
        if width:
            self.cmd("resize", width=width, height=height)
        self.cmd("screenshot", path=os.path.abspath(path))

    def output(self):
        with open(self.log_path, errors="replace") as file:
            return file.read()

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=15)
        self.log.close()
