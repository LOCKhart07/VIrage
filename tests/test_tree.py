"""The game's process tree and the injector that follows it, on real processes."""

import subprocess
import sys
import time
from pathlib import Path

import pytest

from virage import record
from virage import tree as tree_module
from virage.tree import ProcessTree, processes

# A parent that starts a child and ends at once: the child outlives it, as an engine that
# starts itself again does.
ORPHAN = (
    "import subprocess, sys; "
    "c = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); "
    "print(c.pid, flush=True)"
)


def test_a_child_that_outlives_its_parent_stays_in_the_tree():
    parent = subprocess.Popen([sys.executable, "-c", ORPHAN], stdout=subprocess.PIPE, text=True)
    other = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
    tree = ProcessTree(parent.pid)
    try:
        child = int(parent.stdout.readline())
        tree.refresh()
        parent.wait(timeout=10)
        tree.refresh()
        pids = tree.pids()
        assert parent.pid in pids and child in pids
        # A process the tree did not start is not the game's.
        assert other.pid not in pids
        assert child in {m["pid"] for m in tree.live()}
        ended, left = tree.terminate_rest()
        assert child in ended and left == []
        assert child not in {pid for pid, _ in processes()}
        assert all(member["ended"] for member in tree.describe())
    finally:
        tree.close()
        other.kill()
        other.wait()


def wait_until(condition, seconds=10):
    deadline = time.monotonic() + seconds
    while not condition():
        assert time.monotonic() < deadline, "timed out"
        time.sleep(0.01)


def test_the_exit_code_of_a_process_the_runner_did_not_start():
    code = ORPHAN.replace("time.sleep(30)", "time.sleep(1); raise SystemExit(7)")
    parent = subprocess.Popen([sys.executable, "-c", code], stdout=subprocess.PIPE, text=True)
    tree = ProcessTree(parent.pid)
    try:
        child = int(parent.stdout.readline())
        tree.refresh()
        [member] = [m for m in tree.live() if m["pid"] == child]
        assert not tree.ended(member)
        wait_until(lambda: tree.ended(member))
        assert parent.wait(timeout=10) == 0
        # Read after it ended: the runner's handle kept its code, and its id.
        assert tree.exit_code(member) == 7
        tree.refresh()
        assert tree.live() == [] and tree.last_exit_code() == 7
    finally:
        tree.close()


def test_what_started_before_the_job_is_in_the_tree(monkeypatch):
    """The started process was faster than the runner: its child is not in the job by
    itself, and what that child starts later has to be in the tree too."""
    late = "import time; time.sleep(1); " + ORPHAN + "; time.sleep(30)"
    first = f"import subprocess, sys; subprocess.run([sys.executable, '-c', {late!r}])"
    real = tree_module.job_for

    def slow_job(pid):
        wait_until(lambda: pid in {parent for _, parent in processes()})
        time.sleep(0.3)
        return real(pid)

    monkeypatch.setattr(tree_module, "job_for", slow_job)
    root = subprocess.Popen([sys.executable, "-c", first], stdout=subprocess.PIPE, text=True)
    tree = ProcessTree(root.pid)
    try:
        assert len(tree.live()) > 1
        grandchild = int(root.stdout.readline())
        tree.refresh()
        assert grandchild in tree.pids()
    finally:
        root.kill()
        root.wait()
        tree.terminate_rest()
        tree.close()
        root.stdout.close()


def test_other_programs_have_a_window_and_lie_outside_the_port_s_folder(monkeypatch, tmp_path):
    code = ORPHAN + "; import time; time.sleep(30)"
    root = subprocess.Popen([sys.executable, "-c", code], stdout=subprocess.PIPE, text=True)
    tree = ProcessTree(root.pid, tmp_path)
    try:
        child = int(root.stdout.readline())
        tree.refresh()
        [member] = [m for m in tree.live() if m["pid"] == child]
        monkeypatch.setattr(tree_module, "windowed_pids", set)
        assert tree.other_programs() == set()
        monkeypatch.setattr(tree_module, "windowed_pids", lambda: {root.pid, child})
        # The started process never is one, whatever its window.
        others = tree.other_programs()
        assert child in others and root.pid not in others
        assert tree.other_programs([member]) == set()
        # With what it started, if anything (a venv's python.exe has a child).
        ended, left = tree.terminate_rest()
        assert child in left and child not in ended
        assert not tree.ended(member)
        monkeypatch.setattr(tree_module, "in_folder", lambda process, folder: True)
        assert tree.other_programs() == set()
    finally:
        root.kill()
        root.wait()
        tree.terminate_rest()
        tree.close()
        root.stdout.close()


def test_the_folder_of_a_program(tmp_path):
    process = tree_module._kernel32().GetCurrentProcess()
    folder = Path(sys._base_executable).resolve().parent
    assert tree_module.in_folder(process, folder)
    assert tree_module.in_folder(process, Path(str(folder.parent).upper()))
    assert not tree_module.in_folder(process, tmp_path)


# A window of one pixel outside the screen, which never takes the focus.
WINDOW = """
import ctypes, time
user32 = ctypes.WinDLL("user32")
# WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, WS_POPUP | WS_VISIBLE
user32.CreateWindowExW.restype = ctypes.c_void_p
window = user32.CreateWindowExW(
    0x08000080, "Static", None, 0x90000000, -32000, -32000, 1, 1, None, None, None, None
)
print("visible" if user32.IsWindowVisible(ctypes.c_void_p(window)) else "hidden", flush=True)
time.sleep(30)
"""


def test_windowed_pids_names_the_owner_of_a_window():
    process = subprocess.Popen(
        [sys._base_executable, "-c", WINDOW], stdout=subprocess.PIPE, text=True
    )
    try:
        if process.stdout.readline() == "hidden\n":
            pytest.skip("no desktop here: a service or SSH session shows no window")
        assert process.pid in tree_module.windowed_pids()
    finally:
        process.kill()
        process.wait()
        process.stdout.close()
    assert process.pid not in tree_module.windowed_pids()


def test_without_a_job_the_tree_follows_parent_ids(monkeypatch):
    """Windows refused the job object. No real process is touched."""
    created = {10: 100, 11: 110, 12: 90, 13: 130}
    listed = [(10, 1), (11, 10), (12, 10), (20, 1)]
    monkeypatch.setattr(tree_module, "job_for", lambda pid: None)
    monkeypatch.setattr(tree_module, "creation_time", created.get)
    monkeypatch.setattr(tree_module, "processes", lambda: listed)
    monkeypatch.setattr(tree_module, "now_filetime", lambda: 120)
    tree = ProcessTree(10)
    tree.refresh()
    # 12 is older than 10: its parent was an earlier process with the same id.
    assert tree.pids() == {10, 11}
    # 11 is gone; 13 was created after that, by an unrelated process that got its id.
    listed[:] = [(10, 1)]
    tree.refresh()
    listed[:] = [(10, 1), (13, 11)]
    tree.refresh()
    assert tree.pids() == {10, 11}


class FakeTree:
    def __init__(self):
        self.members = [{"pid": 1, "created": 10}]

    def refresh(self):
        pass

    def live(self):
        return list(self.members)

    def ended(self, member):
        return member not in self.members


def watch(tree, folder):
    return record.Injector(tree, folder / "virage.dll", None, folder / "loaded.txt")


def test_the_injector_follows_a_restarted_engine(monkeypatch, tmp_path):
    tree = FakeTree()
    calls = []
    monkeypatch.setattr(record, "title_code_running", lambda pid, identity: pid != 1)
    monkeypatch.setattr(record, "module_loaded", lambda pid, name: False)
    monkeypatch.setattr(record, "inject", lambda pid, dll: calls.append(pid))
    injector = watch(tree, tmp_path)
    injector.start()
    try:
        tree.members.append({"pid": 2, "created": 11})
        deadline = time.monotonic() + 5
        while calls != [2] and time.monotonic() < deadline:
            time.sleep(0.01)
        # The engine starts again in a new process; the first one ends.
        tree.members[1:] = [{"pid": 3, "created": 12}]
        while calls != [2, 3] and time.monotonic() < deadline:
            time.sleep(0.01)
    finally:
        injector.stop()
    assert calls == [2, 3]
    assert [t["pid"] for t in injector.targets] == [2, 3]
    assert injector.outcome() == "injected"


def test_without_a_dll_the_injector_only_notes_who_loaded_it(monkeypatch, tmp_path):
    """--no-inject and --mods-dir: the end of the run still depends on that process."""
    tree = FakeTree()
    tree.members.append({"pid": 2, "created": 11})
    calls = []
    monkeypatch.setattr(record, "module_loaded", lambda pid, name: pid == 2)
    monkeypatch.setattr(record, "inject", lambda pid, dll: calls.append(pid))
    injector = record.Injector(tree, None, None, tmp_path / "loaded.txt")
    (tmp_path / "loaded.txt").touch()
    injector.start()
    try:
        wait_until(lambda: injector.titles)
    finally:
        injector.stop()
    assert injector.titles == [{"pid": 2, "created": 11}]
    assert [t["how"] for t in injector.targets] == ["port"] and calls == []


def test_the_injector_leaves_a_process_that_loaded_the_dll(monkeypatch, tmp_path):
    tree = FakeTree()
    calls = []
    monkeypatch.setattr(record, "title_code_running", lambda pid, identity: True)
    monkeypatch.setattr(record, "module_loaded", lambda pid, name: True)
    monkeypatch.setattr(record, "inject", lambda pid, dll: calls.append(pid))
    injector = watch(tree, tmp_path)
    injector.start()
    deadline = time.monotonic() + 5
    while not injector.targets and time.monotonic() < deadline:
        time.sleep(0.01)
    injector.stop()
    assert calls == [] and injector.outcome() == "port"


def test_the_injector_seldom_looks_beside_a_living_title(monkeypatch, tmp_path):
    """Looking for the title goes through every thread of the PC: it must not go on for a
    launcher or a helper of the engine while a pass is measured."""
    tree = FakeTree()
    looked = []
    monkeypatch.setattr(record.Injector, "SLOW_SECONDS", 0.01)
    monkeypatch.setattr(record.Injector, "SETTLE_SECONDS", 0.1)
    monkeypatch.setattr(record, "module_loaded", lambda pid, name: False)
    monkeypatch.setattr(record, "inject", lambda pid, dll: None)
    monkeypatch.setattr(
        record, "title_code_running", lambda pid, identity: looked.append(pid) or pid in engines
    )
    engines = {2, 4}
    injector = watch(tree, tmp_path)
    injector.start()
    try:
        tree.members.append({"pid": 2, "created": 11})
        wait_until(lambda: injector.titles)
        # A helper the engine starts later.
        tree.members.append({"pid": 3, "created": 12})
        wait_until(lambda: 3 in looked)
        time.sleep(0.3)
        looked.clear()
        time.sleep(0.2)
        assert looked == []
        # A new process is looked at right away: the engine may start again in it.
        tree.members.append({"pid": 4, "created": 13})
        wait_until(lambda: len(injector.titles) == 2)
        assert set(looked) == {4}
        # Once the title has ended, all are: it may start in one that was there already.
        engines.add(3)
        tree.members[:] = [m for m in tree.members if m["pid"] not in (2, 4)]
        wait_until(lambda: len(injector.titles) == 3)
    finally:
        injector.stop()
