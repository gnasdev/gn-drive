#!/usr/bin/env python3
"""User journeys through the built window on the real engine, by keyboard.

`task uat:window` runs them (macOS with a logged-in desktop; needs ns-gpui).
Screenshots land in --shots for a person to look at: a journey checks what the
window reports and what is on disk, not how it looks.
"""

import argparse
import json
import os
import shutil
import sys
import time
import traceback

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from client import World  # noqa: E402
from journeys import check, put, tree  # noqa: E402,F401
from window import Window  # noqa: E402

SIZES = {"1280": (1280, 800), "768": (768, 900), "360": (360, 740)}
PASSWORD = "drive pass 123"


class Run:
    def __init__(self, args, world):
        self.args, self.world, self.windows = args, world, []
        self.expected = None  # an error a journey brings about on purpose

    def open(self, language="en", light=True):
        window = Window(self.world, self.args.window, language=language, light=light)
        self.windows.append(window)
        window.cmd("resize", width=1280, height=800)
        return window

    def shots(self, window, name, sizes=("1280", "768", "360")):
        for size in sizes:
            window.shot(os.path.join(self.args.shots, f"{name}-{size}.png"), *SIZES[size])
        window.cmd("resize", width=1280, height=800)

    def close(self):
        for window in self.windows:
            problems = [line for line in window.output().splitlines()
                        if "panicked" in line
                        or (" ERROR " in line and not (self.expected and self.expected in line))]
            window.close()
            check(not problems, f"the window logged: {problems[:5]}")


def seed(world, password=None):
    """A flow made beforehand: a mirror with a file that only the right side has."""
    app = world.start()
    source, target = world.path("Ảnh gia đình"), world.path("Bản sao lưu")
    put(f"{source}/Đà Lạt/hồ Xuân Hương.txt")
    put(f"{source}/a.txt")
    put(f"{target}/chỉ có ở bên phải.txt")
    store = world.path("store")
    os.makedirs(store)
    app.call("remotes.add", {"name": "kho-luu-tru", "type": "alias", "config": {"remote": store}})
    app.make_flow("Sao lưu ảnh gia đình", source, target,
                  scheduleEnabled=True, scheduleCron="0 3 * * *")
    if password:
        app.call("auth.setup", {"password": password})
    app.quit()
    return source, target


def first_flow_by_keyboard(run):
    """Empty window, Cmd-N, a Vietnamese name, Return; it is still there after quit and reopen."""
    window = run.open()
    check(window.state()["flows"] == [], "a first start has flows")
    run.shots(window, "first-run-en-light")
    window.key("cmd-n")
    window.until(lambda s: s["overlay"])
    run.shots(window, "new-flow-en-light", ("1280", "360"))
    window.type("Ảnh Đà Lạt")
    window.key("enter")
    window.until(lambda s: [f["name"] for f in s["flows"]] == ["Ảnh Đà Lạt"] and not s["busy"])
    run.shots(window, "empty-flow-en-light", ("1280", "768"))
    window.close()
    again = run.open()
    check([f["name"] for f in again.state()["flows"]] == ["Ảnh Đà Lạt"], "the flow is gone")


def run_a_mirror_and_see_what_it_removed(run):
    """Cmd-R mirrors the folder; the file list says which file was removed."""
    source, target = seed(run.world)
    window = run.open("vi", light=False)
    window.cmd("flow", index=0)
    window.until(lambda s: s["nodes"] and not s["busy"])
    run.shots(window, "flow-vi-dark")
    window.key("cmd-r")
    window.until(lambda s: s["runtime"] and s["runtime"][0]["status"] == "completed")
    check(tree(target) == tree(source), f"target differs: {tree(target)}")
    window.cmd("select", edge=0)
    time.sleep(1)
    run.shots(window, "after-run-vi-dark", ("1280", "768"))


def an_empty_source_asks_first(run):
    """Cmd-R with nothing in the source asks; Escape keeps the copy, confirming empties it."""
    source, target = seed(run.world)
    run.expected = "The source folder is empty"
    for name in tree(source):
        os.remove(f"{source}/{name}")
    kept = tree(target)
    for language, light, tag in (("en", True, "en-light"), ("vi", False, "vi-dark")):
        window = run.open(language, light)
        window.cmd("flow", index=0)
        window.until(lambda s: s["nodes"] and not s["busy"])
        window.key("cmd-r")
        window.until(lambda s: s["ask"])
        check(tree(target) == kept, f"deleted before asking: {tree(target)}")
        run.shots(window, f"empty-source-{tag}", ("1280", "360"))
        window.key("escape")
        window.until(lambda s: not s["ask"])
        time.sleep(1)
        check(tree(target) == kept, f"Escape deleted: {tree(target)}")
        if language == "vi":
            window.key("cmd-r")
            window.until(lambda s: s["ask"])
            # Cancel has the focus, so Return alone deletes nothing.
            window.key("tab", "enter")
            window.until(lambda s: s["runtime"] and s["runtime"][0]["status"] == "completed")
            check(tree(target) == [], f"confirmed, but {tree(target)} is left")
        window.close()


def data_of_the_swift_app_stays_whole(run):
    """Open a copy of (made-up) Swift data, move a card, save: every flow keeps its settings."""
    fixtures = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                            "../../crates/gn-drive-core/tests/fixtures")
    shutil.copytree(os.path.join(fixtures, "plain"), run.world.config, dirs_exist_ok=True)
    with open(os.path.join(fixtures, "expected.json"), encoding="utf-8") as file:
        expected = json.load(file)

    def flows():
        app = run.world.start()
        try:
            return app.call("flows.list")["flows"]
        finally:
            app.quit()

    def kept(flow):
        """All a run and a person go by; not the save time and the layout."""
        skip = ("updatedAt", "canvasJSON", "canvas")
        flow = {k: v for k, v in flow.items() if k not in skip}
        flow["operations"] = [{k: v for k, v in op.items() if k != "sortOrder"}
                              for op in flow["operations"]]
        return flow

    before = flows()
    check([f["name"] for f in before] == [f["name"] for f in expected["flows"]], "flows are missing")
    window = run.open()
    for index in range(len(before)):
        window.cmd("flow", index=index)
        window.until(lambda s: not s["busy"])
        run.shots(window, f"swift-flow-{index}-en-light", ("1280",))
        # Save, as any edit in the window does.
        window.key("cmd-s")
        time.sleep(1)
        window.until(lambda s: not s["busy"])
    window.close()
    after = flows()
    check([kept(f) for f in after] == [kept(f) for f in before],
          f"the window changed a flow:\n{before}\n{after}")


def every_page_in_both_languages(run):
    """Cloud accounts, every Settings tab and the dialogs, by shortcut, then Escape back."""
    seed(run.world)
    for language, light, tag in (("en", True, "en-light"), ("vi", False, "vi-dark")):
        window = run.open(language, light)
        window.cmd("flow", index=0)
        window.key("cmd-shift-r")
        window.until(lambda s: s["screen"] == "remotes")
        run.shots(window, f"accounts-{tag}")
        window.cmd("dialog", name="add-remote")
        run.shots(window, f"add-account-{tag}", ("1280", "360"))
        window.key("escape")
        window.until(lambda s: not s["overlay"])
        window.key("cmd-,")
        window.until(lambda s: s["screen"] == "settings")
        for tab in ("general", "service", "history", "logs", "about"):
            window.cmd("settings", tab=tab)
            run.shots(window, f"settings-{tab}-{tag}", ("1280", "360"))
        window.cmd("panel")
        window.until(lambda s: s["screen"] == "workspace")
        window.cmd("dialog", name="confirm-delete-flow")
        window.until(lambda s: s["ask"])
        run.shots(window, f"delete-flow-{tag}", ("1280", "360"))
        window.key("escape")
        window.until(lambda s: not s["ask"])
        check(len(window.state()["flows"]) == 1, "Escape deleted the flow")
        window.close()


def the_password_screen(run):
    """With a password the window starts locked; a wrong one keeps it so, the right one opens it."""
    seed(run.world, password=PASSWORD)
    window = run.open()
    window.until(lambda s: s["screen"] == "unlock")
    check(window.state()["flows"] == [], "flows are listed while locked")
    run.shots(window, "locked-en-light")
    window.type("wrong password")
    window.key("enter")
    time.sleep(3)
    check(window.state()["locked"], "a wrong password opened the window")
    run.shots(window, "wrong-password-en-light", ("1280", "360"))
    window.key(*["backspace"] * len("wrong password"))
    window.type(PASSWORD)
    window.key("enter")
    window.until(lambda s: not s["locked"] and s["flows"], timeout=40)


JOURNEYS = [first_flow_by_keyboard, run_a_mirror_and_see_what_it_removed,
            an_empty_source_asks_first, data_of_the_swift_app_stays_whole,
            every_page_in_both_languages, the_password_screen]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", required=True, help="the built gn-drive (makes the data)")
    parser.add_argument("--window", required=True, help="gn-drive-gpui built with devtools")
    parser.add_argument("--rclone", required=True)
    parser.add_argument("--shots", required=True)
    parser.add_argument("--only")
    args = parser.parse_args()
    args.window = os.path.abspath(args.window)
    os.makedirs(args.shots, exist_ok=True)
    failures = 0
    for case in JOURNEYS:
        if args.only and args.only not in case.__name__:
            continue
        world = World(os.path.abspath(args.bin), os.path.abspath(args.rclone))
        run = Run(args, world)
        try:
            case(run)
            run.close()
            print(f"ok    {case.__name__}", flush=True)
        except Exception:
            failures += 1
            print(f"FAIL  {case.__name__}: {case.__doc__}", flush=True)
            traceback.print_exc()
            for window in run.windows:
                window.close()
        finally:
            world.close()
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
