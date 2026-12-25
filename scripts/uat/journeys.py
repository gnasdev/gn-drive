#!/usr/bin/env python3
"""User journeys through the built engine, with a real rclone on local folders.

`task uat` runs them. Each journey gets its own temporary home and config.

A journey never names "/" as a side that could be written to: should the guard
it checks ever break, rclone would still refuse the run as overlapping.
"""

import argparse
import os
import socket
import subprocess
import sys
import time
import traceback

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from client import RpcFailed, World  # noqa: E402

PASSWORD = "mật khẩu thử 123"
JOURNEYS = []


def journey(fn):
    JOURNEYS.append(fn)
    return fn


def put(path, text="x", age=0):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as file:
        file.write(text)
    if age:
        then = time.time() - age
        os.utime(path, (then, then))


def read(path):
    with open(path, encoding="utf-8") as file:
        return file.read()


def tree(root):
    return sorted(
        os.path.relpath(os.path.join(folder, name), root)
        for folder, _, names in os.walk(root)
        for name in names
    )


def check(condition, what):
    if not condition:
        raise AssertionError(what)


def refused(code, call):
    try:
        call()
    except RpcFailed as error:
        check(error.code == code, f"expected {code}, got {error.code}: {error.message}")
        return error
    raise AssertionError(f"expected {code}, but the call went through")


def done(app, flow, timeout=60):
    status, error = app.run(flow["flow"]["id"], timeout)
    check(status == "completed", f"run ended {status}: {error}")


def failed(app, flow, words, timeout=60):
    status, error = app.run(flow["flow"]["id"], timeout)
    check(status == "failed", f"run ended {status}, expected a failure")
    check(words.lower() in error.lower(), f"the reason does not say {words!r}: {error}")
    return error


def file_rows(app, flow):
    for state in app.call("runtime.snapshot")["flows"]:
        if state["id"] == flow["flow"]["id"]:
            sync = state.get("sync") or {}
            return {row["name"]: row["status"] for row in sync.get("transfers") or []}
    return {}


@journey
def first_use_to_a_mirrored_folder(world):
    """First start, one flow, Run: the files arrive, history says so, and all of it is there after a restart."""
    app = world.start()
    status = app.call("auth.status")
    check(not status["setup"] and status["unlocked"], f"a first start is not open: {status}")
    check(app.call("flows.list")["flows"] == [], "a first start already has flows")
    check(app.call("history.list")["entries"] == [], "a first start already has history")

    source, target, beside = world.path("Ảnh gốc"), world.path("Bản sao"), world.path("beside.txt")
    put(f"{source}/Đà Lạt/hồ Xuân Hương.txt", "nội dung")
    put(f"{source}/with space & (paren).txt")
    put(f"{target}/only in target.txt")
    put(beside, "not part of the flow")
    flow = app.make_flow("Sao lưu ảnh", source, target)
    done(app, flow)
    check(tree(target) == tree(source), f"target differs: {tree(target)}")
    check(read(f"{target}/Đà Lạt/hồ Xuân Hương.txt") == "nội dung", "content differs")
    check(os.path.exists(beside), "a file outside the two folders is gone")
    # What the window shows after a reload: the file list, with the removed file named as removed.
    rows = file_rows(app, flow)
    check(rows.get("only in target.txt") == "deleted", f"the removal is not told: {rows}")
    check(rows.get("with space & (paren).txt") == "completed", f"the copies are not told: {rows}")

    done(app, flow)
    check("pending" not in file_rows(app, flow).values(), "a finished run still shows files waiting")
    entries = app.call("history.list")["entries"]
    check([e["state"] for e in entries] == ["completed", "completed"], f"history: {entries}")

    app.quit()
    again = world.start()
    saved = again.call("flows.list")["flows"]
    check([f["name"] for f in saved] == ["Sao lưu ảnh"], f"after a restart: {saved}")
    check(len(again.call("history.list")["entries"]) == 2, "history was lost by the restart")
    again.call("history.clear")
    check(again.call("history.list")["entries"] == [], "Clear history left entries")


@journey
def a_cloud_account_added_and_browsed(world):
    """Add an account that needs no sign-in, test it, browse it, sync into it, remove it."""
    app = world.start()
    store = world.path("store")
    os.makedirs(store)
    app.call("remotes.add", {"name": "kho", "type": "alias", "config": {"remote": store}})
    check([r["name"] for r in app.call("remotes.list")["remotes"]] == ["kho"], "not listed")
    app.call("remotes.test", {"name": "kho"})
    refused("remote_exists", lambda: app.call(
        "remotes.add", {"name": "kho", "type": "alias", "config": {"remote": store}}))

    source = world.path("src")
    put(f"{source}/a.txt")
    done(app, app.make_flow("to account", source, "docs", target_remote="kho"))
    check(tree(store) == ["docs/a.txt"], f"account holds {tree(store)}")
    listed = app.call("fs.list", {"path": "kho:docs"})["entries"]
    check([e["name"] for e in listed] == ["a.txt"], f"browse shows {listed}")

    app.call("remotes.delete", {"name": "kho"})
    check(app.call("remotes.list")["remotes"] == [], "the account is still listed")
    check(tree(store) == ["docs/a.txt"], "removing an account deleted its files")


@journey
def wrong_input_is_refused_and_says_why(world):
    """Bad paths, unknown accounts, bad schedules: nothing is written, the reason is readable."""
    app = world.start()
    source, keep = world.path("src"), world.path("keep")
    put(f"{source}/a.txt")
    put(f"{keep}/precious.txt")

    failed(app, app.make_flow("missing", world.path("nowhere"), keep), "not found")
    failed(app, app.make_flow("unknown", "x", keep, source_remote="nope"), "nope")
    failed(app, app.make_flow("same", source, source), "inside the other")
    failed(app, app.make_flow("parent", f"{source}", world.root), "inside the other")
    # A folder that was never chosen is stored as "/". It must not run.
    failed(app, app.make_flow("unset source", "", keep), "whole disk")
    failed(app, app.make_flow("root source", "/", keep), "whole disk")
    check(tree(keep) == ["precious.txt"], f"a refused run changed the target: {tree(keep)}")
    check(tree(source) == ["a.txt"], "a refused run changed the source")

    saved = app.make_flow("cron", source, keep, scheduleEnabled=True, scheduleCron="every day")
    check([w["code"] for w in saved["warnings"]] == ["invalid_cron"], f"{saved['warnings']}")
    refused("invalid_params", lambda: app.call("flows.save", {"flow": {"name": "no id"}}))
    empty = app.call("flows.create", {"name": "empty"})["flow"]
    refused("flow_empty", lambda: app.call("flows.execute", {"id": empty["id"]}))
    refused("remote_not_found", lambda: app.call("remotes.test", {"name": "nope"}))


@journey
def a_preview_and_a_delete_limit_protect_the_target(world):
    """Dry run changes nothing; a delete limit and excluded files survive a mirror."""
    app = world.start()
    source, target = world.path("src"), world.path("dst")
    put(f"{source}/new.txt")
    for name in ("one", "two", "three"):
        put(f"{target}/{name}.txt")
    before = tree(target)

    done(app, app.make_flow("preview", source, target, config={"dry_run": True}))
    check(tree(target) == before, f"a preview changed the target: {tree(target)}")

    status, _ = app.run(app.make_flow(
        "limited", source, target, config={"max_delete": 1})["flow"]["id"])
    check(status == "failed", "a run past its delete limit did not fail")
    check(len([n for n in tree(target) if n != "new.txt"]) >= 2, f"limit ignored: {tree(target)}")

    put(f"{target}/private/secret.txt")
    done(app, app.make_flow(
        "excluding", source, target, config={"excluded_paths": ["private/**"]}))
    check(tree(target) == ["new.txt", "private/secret.txt"], f"after excluding: {tree(target)}")


@journey
def two_way_sync_keeps_both_sides(world):
    """Join two folders, change each, delete on one; emptying a side is refused."""
    app = world.start()
    left, right = world.path("left"), world.path("right")
    for name in ("a", "b", "c", "d"):
        put(f"{left}/{name}.txt", name, age=3600)
    put(f"{right}/từ bên phải.txt", "r", age=3600)
    done(app, app.make_flow("join", left, right, action="bi-resync"))
    check(tree(left) == tree(right) and len(tree(left)) == 5, f"{tree(left)} != {tree(right)}")

    both = app.make_flow("both", left, right, action="bi")
    put(f"{left}/new left.txt", "l")
    put(f"{right}/b.txt", "changed on the right")
    os.remove(f"{right}/a.txt")
    done(app, both)
    check(tree(left) == tree(right), f"{tree(left)} != {tree(right)}")
    check("a.txt" not in tree(left), "a delete did not carry over")
    check(read(f"{left}/b.txt") == "changed on the right", "an edit did not carry over")

    kept = tree(left)
    for name in tree(right):
        os.remove(f"{right}/{name}")
    status, _ = app.run(both["flow"]["id"])
    check(status == "failed", "an emptied side was accepted")
    check(tree(left) == kept, f"the full side lost files: {tree(left)}")


@journey
def a_source_without_files_never_empties_the_target(world):
    """An emptied folder, a disk that is not there, a schedule: the copy stays until a person confirms that one run."""
    app = world.start()
    source, target = world.path("src"), world.path("dst")
    put(f"{source}/a.txt")
    os.makedirs(f"{source}/empty folder")
    flow = app.make_flow("backup", source, target)
    done(app, flow)
    os.remove(f"{source}/a.txt")
    failed(app, flow, "source folder is empty")
    os.rename(source, f"{source} renamed")
    failed(app, flow, "not found")
    os.rename(f"{source} renamed", source)
    check(tree(target) == ["a.txt"], f"a refused run deleted: {tree(target)}")

    timed = app.make_flow("backup every minute", source, target,
                          scheduleEnabled=True, scheduleCron="* * * * *")
    app.events.clear()
    status, error = app.wait(timed["flow"]["id"], 90)
    check(status == "failed" and "source folder is empty" in error, f"schedule: {status} {error}")
    check(tree(target) == ["a.txt"], f"a schedule deleted: {tree(target)}")
    timed["flow"]["scheduleEnabled"] = False
    app.call("flows.save", {"flow": timed["flow"]})

    # Confirmed, but the delete limit still counts; then confirmed without one.
    put(f"{target}/b.txt")
    put(f"{target}/c.txt")
    limited = app.make_flow("limited", source, target, config={"max_delete": 1})["flow"]
    status, _ = app.run(limited["id"], confirmed=[limited["operations"][0]["id"]])
    check(status == "failed" and len(tree(target)) >= 2, f"limit ignored: {tree(target)}")
    operation = flow["flow"]["operations"][0]["id"]
    status, error = app.run(flow["flow"]["id"], confirmed=[operation])
    check(status == "completed" and tree(target) == [], f"confirmed: {status} {error} {tree(target)}")
    put(f"{target}/later.txt")
    failed(app, flow, "source folder is empty")
    check(tree(target) == ["later.txt"], "the confirmation outlived its run")


class Server:
    """A WebDAV server on this machine, standing in for a cloud account."""

    def __init__(self, world):
        self.folder = world.path("server")
        os.makedirs(self.folder)
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            self.port = probe.getsockname()[1]
        self.url = f"http://127.0.0.1:{self.port}"
        self.proc = subprocess.Popen(
            [world.rclone, "serve", "webdav", self.folder, "--addr", f"127.0.0.1:{self.port}",
             "--config", "/dev/null"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=world.env())
        for _ in range(100):
            with socket.socket() as probe:
                if probe.connect_ex(("127.0.0.1", self.port)) == 0:
                    return
            time.sleep(0.05)
        self.stop()
        raise RuntimeError("the test server did not start")

    def stop(self):
        self.proc.kill()
        self.proc.wait(timeout=10)


def slow_upload(world, app, server):
    app.call("remotes.add", {"name": "cloud", "type": "webdav", "config": {"url": server.url}})
    source = world.path("src")
    os.makedirs(source)
    with open(f"{source}/big.bin", "wb") as file:
        file.write(os.urandom(5 * 1024 * 1024))
    flow = app.make_flow("slow", source, "docs", target_remote="cloud", config={"bandwidth": 1})
    app.call("flows.execute", {"id": flow["flow"]["id"]})
    time.sleep(1.5)
    return source, flow


def whole(world, server, source):
    with open(f"{source}/big.bin", "rb") as a, open(f"{server.folder}/docs/big.bin", "rb") as b:
        return a.read() == b.read()


@journey
def stop_on_a_slow_link_then_run_again(world):
    """A slow upload refuses a second Run, can be stopped, and finishes whole the next time."""
    app = world.start()
    server = Server(world)
    try:
        source, flow = slow_upload(world, app, server)
        flow_id = flow["flow"]["id"]
        refused("already_running", lambda: app.call("flows.execute", {"id": flow_id}))
        refused("flow_busy", lambda: app.call("flows.delete", {"id": flow_id}))
        app.call("flows.stop", {"id": flow_id})
        status, _ = app.wait(flow_id)
        check(status == "cancelled", f"a stopped run is {status}")
        flow["flow"]["operations"][0]["syncConfig"] = {}
        done(app, app.call("flows.save", {"flow": flow["flow"]}))
        check(whole(world, server, source), "the rerun did not give a whole copy")
    finally:
        server.stop()


@journey
def the_network_drops_mid_upload(world):
    """The server goes away during a run: the run ends by itself and says to check the network."""
    # rclone waits and retries for minutes; the app's own watchdog is what ends it.
    world.extra_env["GN_DRIVE_STALL_SECS"] = "10"
    app = world.start()
    server = Server(world)
    source, flow = slow_upload(world, app, server)
    server.stop()
    status, error = app.wait(flow["flow"]["id"], timeout=120)
    check(status == "failed", f"the run ended {status} without a server")
    check("network" in error.lower() or "connect" in error.lower(), f"unclear reason: {error}")
    check(os.path.getsize(f"{source}/big.bin") == 5 * 1024 * 1024, "the source changed")


@journey
def no_network_fails_clearly_and_touches_nothing(world):
    """A server that cannot be reached is refused when added, and a pull from it changes nothing."""
    app = world.start()
    error = refused("auth_failed", lambda: app.call("remotes.add", {
        "name": "offline", "type": "webdav", "config": {"url": "http://127.0.0.1:1/dav"}}))
    check("connection refused" in error.message, error.message)
    server = Server(world)
    app.call("remotes.add", {"name": "cloud", "type": "webdav", "config": {"url": server.url}})
    server.stop()
    target = world.path("dst")
    put(f"{target}/precious.txt")
    failed(app, app.make_flow("pull offline", "docs", target, source_remote="cloud"),
           "connect", timeout=150)
    check(tree(target) == ["precious.txt"], f"the local side changed: {tree(target)}")


@journey
def a_second_window_is_turned_away(world):
    """Two copies on the same data: the second one says it cannot start, the first keeps working."""
    first = world.start()
    second = world.start()
    check(second.hello["event"] == "fatal", f"the second copy started: {second.hello}")
    check(second.hello["data"]["code"] == "instance_busy", f"{second.hello['data']}")
    first.call("flows.create", {"name": "still here"})


@journey
def a_password_from_setup_to_removal(world):
    """Set a password, lock, restart, wrong and right password, change it, remove it."""
    app = world.start()
    app.make_flow("Sổ tay", world.path("a"), world.path("b"))
    refused("password_too_short", lambda: app.call("auth.setup", {"password": "ab"}))
    app.call("auth.setup", {"password": PASSWORD})
    app.call("auth.lock")
    refused("locked", lambda: app.call("flows.list"))
    plain = [n for n in os.listdir(world.config) if n in ("gn-drive.db", "rclone.conf")]
    check(plain == [], f"readable after locking: {plain}")

    app.quit()
    app = world.start()
    check(app.hello["data"]["passwordRequired"], "a restart does not ask for the password")
    refused("invalid_password", lambda: app.call("auth.unlock", {"password": "sai rồi nhé"}))
    refused("locked", lambda: app.call("flows.list"))
    app.call("auth.unlock", {"password": PASSWORD})
    check([f["name"] for f in app.call("flows.list")["flows"]] == ["Sổ tay"], "data lost")

    app.call("auth.changePassword",
             {"oldPassword": PASSWORD, "newPassword": "another password"})
    app.call("auth.lock")
    refused("invalid_password", lambda: app.call("auth.unlock", {"password": PASSWORD}))
    app.call("auth.unlock", {"password": "another password"})
    app.call("auth.removePassword", {"password": "another password"})
    app.quit()
    app = world.start()
    check([f["name"] for f in app.call("flows.list")["flows"]] == ["Sổ tay"],
          "data lost after removing the password")


@journey
def a_schedule_runs_by_itself(world):
    """A flow set to every minute runs without a click (waits for the next minute)."""
    app = world.start()
    source, target = world.path("src"), world.path("dst")
    put(f"{source}/a.txt")
    flow = app.make_flow("every minute", source, target,
                         scheduleEnabled=True, scheduleCron="* * * * *")
    check(flow["warnings"] == [], f"{flow['warnings']}")
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline and tree(target) != ["a.txt"]:
        time.sleep(0.5)
    check(tree(target) == ["a.txt"], "the schedule did not run within 90 s")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", required=True, help="the built gn-drive")
    parser.add_argument("--rclone", required=True)
    parser.add_argument("--only", help="run journeys whose name contains this")
    args = parser.parse_args()
    failures = 0
    for case in JOURNEYS:
        if args.only and args.only not in case.__name__:
            continue
        world = World(os.path.abspath(args.bin), os.path.abspath(args.rclone))
        started = time.monotonic()
        try:
            case(world)
            print(f"ok    {case.__name__} ({time.monotonic() - started:.1f}s)", flush=True)
        except Exception:
            failures += 1
            print(f"FAIL  {case.__name__}: {case.__doc__}", flush=True)
            traceback.print_exc()
        finally:
            world.close()
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
